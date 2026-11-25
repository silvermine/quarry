# Architecture

Quarry follows the pattern modern cloud databases use, applied to search: durable truth
lives in a shared storage substrate, and compute is reduced to disposable workers that
hold only caches. Correctness never depends on any cache. A reader that knows the current
index version can reconstruct every answer from storage alone, and that one property
removes shard placement, replica management, warm-up orchestration, and failover copying
from the design.

The price is that storage latency sits on the query path. That is why the storage tiers,
the block layout, and read-minimizing structures such as precomputed impacts and
partitioned vectors are the heart of the design. This document describes the components,
the two storage tiers, the in-process caches, the block model, and how the code is
packaged. The [overview](overview.md) walks through the read and write paths end to end,
and the [principles](principles.md) explain the rules behind them.

## Components

```text
   ┌─────────────┐  transactions  ┌───────────────────────────────────────────────┐
   │  Producers  ├───────────────►│                 Durable tier                  │
   │  (outside)  │                │  changes/  log/  claims/  state/  segments/   │
   └─────────────┘                │  tombstones/  deletes/  quarantine/  gc/      │
                                  │  shared/  synonyms/  rebuilds/                │
                                  └─────▲─────────────────▲─────────────────▲─────┘
                                        │ read, write     │ list log,       │ list, delete,
   ┌─────────────┐                      │                 │ get manifests   │ write markers
   │Change source│                      │                 │                 │
   └──────┬──────┘                      │                 │                 │
          │ wake-ups                    │                 │                 │
          ▼                             │                 │                 │
   ┌─────────────┐                      │          ┌──────┴──────┐   ┌──────┴──────┐
   │  Builders   ├──────────────────────┘          │Query workers│   │   Garbage   │
   └──────┬──────┘                                 │  (caches)   │   │  collector  │
          │ mirror, verify                         └──────┬──────┘   └──────┬──────┘
          │                                               │ block reads     │ delete
          ▼                                               ▼                 ▼
   ┌────────────────────────────────────────────────────────────────────────────────┐
   │                                  Serving tier                                  │
   │                   segments/  tombstones/  shared/  synonyms/                   │
   └────────────────────────────────────────────────────────────────────────────────┘
```

*Every component talks only to storage; none talks to another directly.*

| Component | Role | Reads | Writes |
| --- | --- | --- | --- |
| Producers (outside Quarry) | Analyze text and embed, then write transactions through the producer library, which validates every operation against the live schema and writes the transaction's parts and, last, its commit record | The live manifest's `schemaHash` and settings under `indexes/{indexId}/log/`, and their quarantine reports under `indexes/{indexId}/quarantine/` | `changes/` on the durable tier |
| Change sources | Wake a builder for an index when new input may exist; only hints | Storage events, a directory watch, or listings | Nothing |
| Builders | Claim the next epoch, build segments and tombstones from committed transactions (a replace as a fresh base) or from existing segments, mirror them, and commit the next log entry | Both trees on the durable tier | `indexes/` on both tiers |
| Query workers | Pick an epoch, read the blocks a query needs, rank, and return a page of results | The commit log and manifests on the durable tier; blocks on the serving tier | Nothing |
| Garbage collector | Delete epochs outside the retention set, unreferenced objects, old claims and reports, expired commit records and their parts, and the parts of abandoned transactions | The durable tier, and once a day a complete listing of the serving tier | Deletes on both tiers; gc markers |

Producers write only `changes/`, builders read `changes/` and write `indexes/`, and query
workers read only `indexes/`, so permissions split cleanly by tree. Producers also need
read access to two folders of the index tree: `indexes/{indexId}/log/`, for the live
schema hash and settings, and `indexes/{indexId}/quarantine/`, for the reports on
transactions the builder rejected. The [builder](builder.md), [query execution](query.md),
[ranking](ranking.md), [producers](producers.md), and
[garbage collection](garbage-collection.md) documents specify each component's protocol.

## Storage tiers

Quarry stores every index in two tiers: a durable tier that holds everything, and a
serving tier that holds a mirror of what queries read. Remote mode uses S3 Standard and S3
Express One Zone; local mode uses two directories, `durable/` and `serving/`, so the same
ordering is exercised on a laptop. The [storage](storage.md) document specifies the object
layout and the `BlobStore` contract each tier implements.

### Serving tier

The serving tier is the fast shelf that query workers read blocks from. In remote mode it
is an S3 Express One Zone directory bucket in the same region as the query workers.
Express One Zone returns reads in single-digit milliseconds rather than the tens to
hundreds of milliseconds typical of S3 Standard, and its pricing suits Quarry's access
pattern: small ranged reads cost several times less per request than on S3 Standard, while
storage costs more per gigabyte. That is an easy trade, because search indexes are
compact.

Express One Zone keeps data in a single Availability Zone (AZ: one isolated data-center
cluster within a region), so it is less durable than S3 Standard. That is acceptable for
one reason: the serving tier holds only derived data. The durable tier holds the
authoritative copy of every block, and producers can regenerate everything from source
documents, so losing the zone means re-mirroring files, not losing data. Compute cannot
choose its zone, so some reads cross zones.

The serving tier holds only what queries read: `indexes/{indexId}/segments/` (without
their source rows), `tombstones/`, `shared/`, and `synonyms/`
([which tier holds what](storage.md#which-tier-holds-what)). No protocol lists it,
because S3 directory buckets do not return listings in key order. The serving tier needs
get, metadata lookup, create-if-absent, and delete, plus a complete listing in any order,
which only garbage collection's daily sweep for stray copies uses.

### Durable tier

The durable tier is the master copy. In remote mode it is an S3 general-purpose bucket in
S3 Standard, which stores every object redundantly across multiple Availability Zones. It
plays three roles:

   * **Durability.** It holds the authoritative copy of every block and manifest, which is
     what makes the serving tier's single-zone residency acceptable.
   * **Coordination.** The commit log, claims, transactions' parts and commit records,
     delete versions, the builders' state objects, quarantine reports, and gc markers live
     only here, where conditional writes, ordered listings, and change notifications are
     available. Every protocol listing (the commit log, claims, and commit records)
     happens on the durable tier.
   * **Degraded-mode serving.** The block reader takes a tier parameter. If a serving-tier
     read fails or times out, the same read goes to the durable tier: slower, not wrong.

The publication order ties the tiers together. A builder writes every new object to the
durable tier first, copies the objects queries read to the serving tier and verifies
each copy's checksum against the original, and only then creates the next
commit-log entry. A partially mirrored epoch is therefore never visible to readers. That
copy is the only orchestration difference between the tiers.

Keeping two full copies costs little: index storage is small next to request costs, and
in-region transfer between S3 and compute is free, so the second copy costs only the
serving tier's storage premium.

## Caches

Each query worker keeps two caches in its own memory, and may keep a third on local disk.
All are pure accelerators: if a worker restarts and loses them, every query still works,
and the first few are just slower.

   * **The raw-block cache** is a byte-budgeted least recently used (LRU) map from an
     object key and byte range to the bytes read. A block is downloaded once per worker,
     not once per query. Its budget is configurable; about half of the worker's memory is
     a reasonable starting point.
   * **The parsed-object cache** holds the decoded form of blocks that need decoding:
     decompressed document-store row groups, the permission string table, keyword string
     tables, manifests, and similar structures. A worker therefore never re-decompresses
     or re-parses the same data on every query. The rule generalizes: for immutable data,
     cache the most-processed form you will reuse.
   * **The disk cache**, when a host wraps its serving tier in one, keeps small reads (up
     to 4 MiB by default) that repeat as local files, such as on a function host's
     ephemeral storage, so an instance's later queries skip those reads even after memory
     has let them go. It keeps a read the second time it is seen, and copies it to disk
     after the read returns, so no request waits on it
     ([the disk cache](query.md#the-disk-cache)).

Because blocks are immutable and their names include the immutable segment they belong to,
no cache needs any invalidation: a cached block is correct forever. No cache is
consulted for correctness decisions. Which epoch to read always comes from the commit log,
re-checked once per the index's refresh interval (`refreshSeconds`, 60 seconds by
default), and a cached manifest is valid as long as its log entry exists.

```text
   block request
        │
        ▼
   parsed-object cache ── hit ────────────────────────────► use the parsed object
        │ miss                                              ▲
        ▼                                                   │
   raw-block LRU ── hit ────────────────────────► parse; cache the parsed form
        │ miss                                         ▲
        ▼                                              │
   ranged read, serving tier ── ok ───► insert bytes into the LRU
        │ error or timeout                             ▲
        ▼                                              │
   ranged read, durable tier ── ok ────────────────────┘
```

*The read path through the caches. When a host adds a disk cache or a local replica,
serving tier reads pass through them first. Every cache is keyed by immutable object
names, so none ever needs invalidating.*

A worker also keeps some structures resident once read, because every query on the index
needs them: the manifest, each segment's [metadata](formats/README.md#segment-metadata)
(one object holding the dictionary index, the vector partition directories, the child map,
the permission index and string table, and the row group offsets), and recently used
dictionary blocks. A worker never loads a whole vector matrix or row map into memory:
query workers are stateless and each one serves every index, so a worker can never count
on any index being cached, and every query reads only the vector ranges it needs. A host
with local disk may also keep a [local replica](query.md#the-local-replica): whole copies
of the vector matrices its queries read, made in the background and used once complete.
A worker serving several large indexes evicts by least-recent use, unless the host gives
it query counts per index (`IndexHeat`): then memory keeps only the objects of the most
queried indexes, the replica copies only indexes queried often enough, and a rarely
searched index never evicts a popular one's data ([sharing one
worker](query.md#sharing-one-worker-across-many-indexes)). The cost of thrashing is
latency, never correctness.

## The block model

All index data is cut into blocks: chunks of bytes, each stored as its own object or as a
byte range inside a larger object. Two rules give the design its simplicity:

   * **A block is immutable.** Once written it never changes; updates create new blocks.
   * **A block's name includes the immutable segment it belongs to**, so a name stays
     unambiguous forever (see the [object layout](storage.md)).

Together these mean any copy of a block, anywhere, is always valid: in a memory cache, on
the serving tier, or on the durable tier. Nothing ever needs to be invalidated, refreshed,
or checked for staleness.

Block size trades request count against wasted bytes. Object storage charges per request
and adds latency per round trip, so a query should touch few blocks; but oversized blocks
waste bandwidth when only part is needed. Randomly accessed structures are cut small: a
dictionary block holds 512 entries (20,496 bytes when full), a document store row group
holds 128 rows and is one range of its segment's row file, and a long posting list is
split into blocks of 128 postings behind a skip table so each block is one small read.
Larger files pack many such units together, such as posting files of about 8 MB, and
sequentially scanned structures, such as vector matrices, may be many megabytes. Both are
read by byte-range requests (an HTTP ranged GET: asking for bytes *a* through *b* of an
object), either whole or in the pieces a query needs. When many small ranges of one object
are needed, the reader coalesces them: nearby ranges are merged into one larger read even
if that fetches some unneeded bytes, because an extra request costs more than a few
hundred extra kilobytes. For the same reason, the small structures nearly every query
reads from a segment travel together in one object, its [segment
metadata](formats/README.md#segment-metadata), so a cold query reads them once per
segment. This request-versus-bytes discipline shapes the posting layout, the lazy vector
reads, and the cold-start path; the [sizing](formats/sizing.md) document gives the
arithmetic.

### Segments and epochs

Blocks are grouped into segments, and segments into epochs:

   * A **segment** is a self-contained miniature index over its own documents: its own
     term dictionary, postings, positions, fast-value columns, vectors,
     document store, permission index and groups, child map, and document ID map, over its
     own dense ordinal space starting at 0. The manifest gives each segment an `ordBase`,
     so a document's index-wide ordinal is `ordBase` plus its local ordinal. A **base**
     segment holds most of an index; **delta** segments hold documents changed since the
     base was built.
   * A **tombstone** file marks a segment's deleted local ordinals. An update is a
     tombstone on the old ordinal plus the new version in a delta segment; a delete is a
     tombstone alone.
   * An **epoch** is nothing but a manifest that lists segments and tombstones, plus the
     statistics, settings, and schema that go with them, and the key of a state object in
     which builders record the commit-record watermark. Segments are shared: an epoch that
     adds one delta references the existing base by identifier, so publishing an update
     never copies the base.

```text
   Commit log                 Segments (immutable, shared)
   ──────────                 ────────────────────────────
   entry 41 (epoch 41) ────►  base B1, delta D7
   entry 42 (epoch 42) ────►  base B1, delta D7, delta D8, tombstones for B1 and D7
   entry 43 (epoch 43) ────►  base B2                       (a merge)
```

*Epochs are log entries that reference immutable segments. A merge commits an epoch over a
single new base; old segments are deleted only when no retained epoch references them.*

This is the log-structured merge pattern (never modify in place; accumulate immutable
layers and compact them later), applied at the segment granularity search engines have
long used. Query structures are unified across segments, notably the ranking statistics,
so relevance does not depend on which segment a document landed in. The
[manifest](formats/manifest.md) document specifies the manifest, and the
[builder](builder.md) document how epochs are built and published.

## Two meanings of "merging"

Quarry uses the word "merge" for two unrelated operations, and these documents always make
clear which one is meant:

   * **Rank fusion** happens in a query. The lexical and vector retrievers each produce a
     ranked list of documents, and reciprocal rank fusion (RRF) merges them by rank, not
     by score, because their scores are not comparable. It lives in the query engine
     ([ranking](ranking.md)).
   * **Segment compaction** happens in a builder. A merge epoch combines the base and its
     accumulated deltas into one fresh base, with tombstoned documents removed, and
     recomputes the vector partitions. It is triggered by delta count, delta bytes
     relative to the base, or tombstone ratio, and it is claimed and committed like any
     other epoch ([builder](builder.md)).

When unqualified, "merge" in these documents means segment compaction, and "fusion" means
rank fusion.

## Crate layout

Quarry is a Rust library and the hosts built on it, crates of one Cargo workspace. A Cargo
feature keeps the cloud SDK out of every build that does not need it:

| Crate | Contents |
| --- | --- |
| `quarry` | The library. Its Cargo package is `silvermine-quarry`, and code imports it as `quarry`. Its core: formats, manifest and commit log, query, build, gc, cache, metrics, and the `BlobStore` and `Clock` interfaces. Its `producer` module, the producer API (`Producer` and `Transaction`): validation against the live schema, parts and commit records, replaces, synonym sets, and transaction status. Its `storage` module's file-system `BlobStore`. Its `testing` module: in-memory store, counting store, latency store, and fixed clock |
| `quarry` with feature `s3` | The S3 and S3 Express One Zone `BlobStore` adapters: everything in the library that needs the AWS SDK. The feature is on by default; a build without it, such as a local-only tool, compiles no cloud SDK at all |
| `quarry-cli` | The `quarry` command-line tool, including the file-system watcher, the poller, and the sweep behind `quarry build --watch` |
| `quarry-lambda` | [Lambda hosts](run-modes.md#lambda-hosts) for search, build, and stored rebuild tasks. **Planned, not built:** a gc host |
| `quarry-node` | The [Node.js binding](run-modes.md#the-nodejs-binding), not published as a crate: the npm package `@silvermine/quarry`, which also contains the Lambda hosts' `bootstrap` |
| `quarry-bench` | A development tool, not published: runs the requests in golden files over a local index, checks that each returns exactly the golden hits, and compares wall and processor time with the times the golden run recorded ([testing](testing.md#golden-tests)) |

The command-line tool is `quarry`: `quarry query` (one query), `quarry get` (documents by
ID), `quarry build` and `quarry build --watch`, `quarry gc`, `quarry rollback` (restore an
earlier epoch), and `quarry load` and `quarry write` (commit documents from JSON Lines
files). The [run modes](run-modes.md#the-command-line-tool) document describes its options
and the hosts. **Planned, not built:** `quarry serve`, a development HTTP server.

### The core's interfaces

The core depends on two interfaces, `BlobStore` and the clock, and nothing else, so it
never imports a cloud SDK. The table also lists the two planned ones:

| Interface | Contract | Specified in |
| --- | --- | --- |
| `BlobStore` | Five operations: get (whole or a byte range), metadata lookup (`head`), create-if-absent (`put_if_absent`), listing (ordered and paged after a key on the durable tier), and delete, with atomic creates, strong consistency, checksums, and storage-side timestamps | [Storage](storage.md) |
| Change source | **Planned, not built:** as an interface. Calls back with an index identifier when an index may have new input | [Storage](storage.md#changesource) and [run modes](run-modes.md#change-sources) |
| Metrics sink | **Planned, not built:** receives each query, build, and collection record | [Storage](storage.md#metricssink) and [observability](observability.md#sinks) |
| Clock | Returns the current time in milliseconds since the Unix epoch | [Testing](testing.md) |

The engine takes a durable store, a serving store, and a clock. Waking builders belongs to
the build host, not the core.

### The core's internal modules

| Module | What it owns | Specified in |
| --- | --- | --- |
| `formats` | Encoding and decoding of every binary and JSON object: the file header, varints, term keys, KSUIDs, checksums, the dictionaries, postings, positions, fast values, vector matrices, row map, partition directory, segment metadata, document store, document ID map, delete versions, permission index and groups, and tombstones | [Format conventions](formats/README.md) and the documents under [formats](formats/README.md) |
| `manifest` | The manifest model and its rules, the state object, the commit log, settings and their validation, and the reader protocol for finding and pinning an epoch | [Manifest](formats/manifest.md), [builder](builder.md), and [query](query.md) |
| `query` | The search and get entry points: request validation and defaults, planning, dependent rounds, lexical retrieval and skipping, vector retrieval, fusion, phrase rescore, recency, pins, final ordering, facets, field collapse, highlight positions, and the document-store page read | [Query execution](query.md) and [ranking](ranking.md) |
| `query/collector` | The document-keyed top-*k* collector: eligibility (tombstones, filters, and the permission predicate), child-to-parent collapse, the floor θ, and tie-breaks | [Ranking](ranking.md) and [permissions](formats/permissions.md) |
| `build` | The build entry point: the builder loop, rebuild, merge, delta, advance, and rollback epochs, the watermark and its window, settings order, claims and failed claims, back-pressure, the version rule, quarantine, segment writing, partition build, mirroring, and commit | [Builder](builder.md) and [producers](producers.md) |
| `gc` | The collection entry point: the retention set, gc markers, grace periods, the deletion of log entries, data objects, claims, reports, commit records and their parts, and orphaned parts folders, and the daily serving-tier sweep | [Garbage collection](garbage-collection.md) |
| `cache` | The raw-block LRU, the parsed-object cache, hot-index admission, resident structures, range coalescing, and tier fallback | This document |
| `storage` | The `BlobStore` interface, storage keys, the disk cache, and the local replica | [Storage](storage.md) and [query](query.md#the-disk-cache) |
| `metrics` | Counting a query's reads, for the response's `reads`. Build records live in `build`, and collection records in `gc`. **Planned, not built:** query records and their per-round accounting | [Observability](observability.md) |

The file-system adapter and, with the `s3` feature, the S3 adapters implement `BlobStore`,
and the `producer` module shares the core's `formats` for KSUIDs, parts, and commit
records, so a producer and a builder can never disagree about a name or a line.
