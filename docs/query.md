# Query execution

A query worker answers a search by reading a few small blocks of an immutable index from
storage, scoring and merging what it finds, and returning one page of ranked documents.
This document specifies everything a worker does between receiving a request and returning
hits: how it decides which index version to read (the reader protocol), what a request and
response look like, how documents are fetched by ID, the dependent rounds of reads a query
makes, how workers cache what they read, and how they guard against slow storage. Lexical
and vector retrieval, the collector, scoring, fusion, phrase rescoring, recency, pins, and
final ordering are specified in [Ranking](ranking.md).

Terms such as epoch, manifest, segment, ordinal, and impact are defined in the
[glossary](glossary.md). The formats a query reads are specified under
[formats](formats/README.md).

## How a query works

A query worker owns no data. Everything it needs lives in storage as immutable blocks, and
the worker's memory holds only caches of blocks it has already read. That one fact shapes
the whole query path.

Because storage sits on the query path, the cost that matters most is not bytes or
processor time but **dependent rounds**: points where the worker must wait for one read to
return before it knows what to read next. A read from the serving tier takes a few
milliseconds; ten reads issued at once also take a few milliseconds; ten reads issued one
after another take ten times as long. Quarry's formats are therefore laid out so that a
query needs only a small, fixed number of dependent rounds, and everything inside a round
is issued in parallel.

A query runs like this:

   1. **Pick the version.** The worker uses the newest epoch it knows about, checking the
      commit log for a newer one at most once per refresh interval. Every later read in
      the query comes from that one epoch, so a query never sees half of one version and
      half of another.
   2. **Plan, in memory.** The worker already holds the manifest, the term dictionary
      index and blocks, and the vector partition directory. It turns the query's tokens
      into term keys, looks up where each posting list lives and how much it could
      possibly contribute to a score, compiles the caller's permission claims, and ranks
      the vector partitions by how close they are to the query vector.
   3. **Round 1.** It fetches, all at once, the short posting lists in full, just the
      heads of long ones, the data it needs to decide which documents the caller may see,
      and the nearest vector partitions.
   4. **Round 2.** It fetches the parts of long posting lists that can still change the
      result, and the precise vectors of the best vector candidates.
   5. **Round 3**, only for queries of two or more tokens: it fetches position data for
      the top candidates to check for phrases and for query words that appear close
      together.
   6. **Score and merge.** It ranks the keyword candidates and the vector candidates
      separately, merges the two lists by rank, adds phrase and recency adjustments,
      sorts, and then places any pinned results at their ranks.
   7. **Round 4.** It fetches display data (title, address, and other stored fields) for
      the one page of results it returns.

On a warm worker, every one of those reads is a cache hit except the vector reads, which
are never cached, and a query without a vector is pure computation. On a cold worker (a
new instance with empty caches) the same pipeline runs, plus up to four rounds at the
start to fetch the commit log listing, the manifest, each segment's metadata (its vector
directories and other small structures), and the dictionary blocks the query's terms
need.
Nothing is ever downloaded wholesale on the query path: a cold worker reads
exactly the ranges the query needs, and nothing more.

```text
                     ┌─────────────────────────────────────────────────────┐
 cold only           │ C1 list log   C2 manifest   C3 segment metadata     │
                     │                             C4 dictionary blocks    │
                     └─────────────────────────────────────────────────────┘
 CPU                   plan terms, compile claims, rank partitions
                     ┌──────────────────────────┐ ┌────────────────────────┐
 round 1             │ short lists, list heads, │ │ probed binary ranges   │
                     │ visibility data          │ │ and their row map      │
                     └──────────────────────────┘ └────────────────────────┘
 CPU                   accumulate impacts, set θ,  Hamming scan
                     ┌──────────────────────────┐ ┌────────────────────────┐
 round 2             │ blocks that can matter   │ │ int8 rescore rows      │
                     └──────────────────────────┘ └────────────────────────┘
 CPU                   collect, check eligibility, rescore, fuse
                     ┌─────────────────────────────────────────────────────┐
 round 3 (phrases)   │ position groups for the rescore window              │
                     └─────────────────────────────────────────────────────┘
 CPU                   phrase bonus, recency, final order, pins
                     ┌─────────────────────────────────────────────────────┐
 round 4             │ document store rows for the returned page           │
                     └─────────────────────────────────────────────────────┘
```

*Figure 1. One query, round by round. Boxes side by side are fetched in parallel; on a
warm worker every box except the vector reads is a cache hit and costs nothing.*

## Serving model

Quarry's query side is two library entry points: `search(index_id, request)`, which
returns hits and read counts ([response](#response)), and `get(index, ids, epoch,
claims)`, which returns documents by ID ([get by ID](#get-by-id)).

Search and get are a **trusted internal library API**. The program that calls them
authenticates its own callers and derives each call's `claims` and `pins` itself; the
engine takes both as given. An HTTP or other network API for outside callers is a
separate layer, which does that authentication before it calls the library.

Hosts wrap the entry points: locally, `quarry query` (one query from the command line) and
`quarry get`; remotely, the [Lambda query host](run-modes.md#the-query-host) in the
`quarry-lambda` crate, which takes a query event rather than an HTTP request, so any HTTP
front end is the deployment's own. [Run modes](run-modes.md) describes the hosts.
**Planned, not built:** `quarry serve`, an HTTP development server.

Because no worker owns any data, there is nothing to balance, pin, or warm by hand:

   * **Any worker can answer any query for any index.** The platform routes requests
     however it likes. There is no shard placement, no routing table, and no replica to
     keep in sync.
   * **A new worker is useful immediately.** Its first query reads more blocks than a warm
     worker's would, and is slower, but it is never wrong. A burst of traffic that starts
     many workers at once causes no "cold storm", because none of them has to load or copy
     an index before answering.
   * **Losing a worker loses nothing.** Replacing workers mid-burst is just new workers
     making the same reads.
   * **Idle costs nothing.** When traffic stops, workers disappear. Only storage is
     billed.
   * **Caches change speed, never capability.** A warm worker is faster than a cold one,
     but both return the same results for the same request against the same epoch.
   * **Regional failover is traffic arriving elsewhere.** Each region runs its own
     complete copy of the pipeline and the block store; a region's workers never depend on
     another region.

The compute substrate is a deployment decision, not an architectural commitment. The
engine binds to the `BlobStore` interface ([Storage](storage.md)), not to a platform, so
the same library runs in pay-per-request functions, in containers, or on a laptop.
Pay-per-request functions fit spiky traffic that often falls to zero; container or
always-on platforms become cheaper per unit of compute when traffic is high and steady.

The one platform-shaped behavior in the query path is the cold path described below.
Query workers are stateless and each one serves every index, so a worker can never count
on any index being cached. A totally cold query therefore reads only what it needs from
object storage, by ranged reads, which bounds the slowest first-query experience without
reserving warm capacity anywhere.

## Caches, cold workers, and warm workers

### The caches

Each worker keeps two in-process caches, and may keep a third on local disk. All are pure
accelerators: correctness never depends on any of them, and a worker that loses them
answers every query correctly, only more slowly.

   * **The raw-block cache** is a byte-budgeted least-recently-used (LRU) map from a
     block's identity (object key and byte range) to its bytes, sized to roughly half the
     worker's memory.
   * **The parsed-object cache** holds the decoded form of blocks that need decoding, such
     as decompressed document store row groups and parsed string tables, so a worker does
     not re-decompress or re-parse the same data on every query. The rule is general: for
     immutable data, cache the most-processed form you will reuse.
   * **The disk cache**, when a host adds one, keeps small reads that repeat in local
     files, so a worker's later queries skip those reads even after they leave memory
     ([the disk cache](#the-disk-cache)).

No cache needs invalidation. Every block is immutable and lives in an immutable
segment whose identifier is part of its key ([Storage](storage.md)), so a cached copy of a
block is correct forever. The only thing that changes over time is which epoch is newest,
and that decision never comes from a cache of blocks: it comes from the commit log, under
the reader protocol below.

A worker that serves several large indexes evicts by least-recent use across all of them,
unless it keeps its memory for the indexes it serves most
([sharing one worker](#sharing-one-worker-across-many-indexes)). The cost of thrashing is
latency, never correctness.

```text
block request
   │
   ▼
parsed-object cache ──hit──────────────────────────────► use the parsed object
   │ miss
   ▼
raw-block cache ──hit──────────────────────► parse, cache the parsed form ──► use it
   │ miss                                          ▲
   ▼                                               │
ranged read from the serving tier ──ok──► insert bytes into the raw-block cache
   │ error or timeout                              ▲
   ▼                                               │
ranged read from the durable tier ──ok─────────────┘
```

*Figure 2. The block read path. When a host adds a disk cache or a local replica, serving
tier reads pass through them first. Every cache is keyed by immutable names, so none ever
needs invalidating.*

### The disk cache

Memory is the scarcest thing a worker has: one worker serves every index, and its memory
cannot hold them all. A function host usually also gives each instance some ephemeral
local storage, which outlives a single request and costs little. The disk cache puts it to
use. A host wraps its serving tier in a `DiskCache` with `directory`, a folder such as
the host's ephemeral storage, in which the cache keeps its files in a subfolder of its
own, `quarry-disk-cache`; `max_bytes`, the most bytes it keeps; and `max_object_bytes`,
the largest read it keeps (4 MiB by default).

   * **It keeps small reads that repeat.** A whole read, or a ranged read, of at most
     `max_object_bytes` is kept as a file named by the SHA-256 hash of its key and byte
     range the second time it is read, and later reads of the same key and range are
     served from that file. A read seen only once is never kept, so the one query a rarely
     searched index gets does not displace reads that popular indexes repeat. Larger reads
     pass through, so a vector matrix range or a large posting block never fills the disk.
   * **It never delays a request.** The copy to disk starts after the read returns, so a
     request never waits on it, and a failed copy only loses that entry.
   * **It passes the rest through.** Listings, existence checks, and writes always go to
     the store.
   * **It evicts by least-recent use.** When the files pass `max_bytes`, the least
     recently used are removed until they fit in 90% of it, so eviction is rare.
   * **It lasts as long as the instance.** It starts empty, removing anything a previous
     process left in its subfolder. It changes nothing else in `directory`.

Caching reads this way is safe because every object a query reads is immutable
([Storage](storage.md)): a kept read is correct forever. The commit log listing, the only
thing that changes, is a listing, which the cache never keeps.

### The local replica

A vector query reads scattered ranges of three large objects per segment: the probed
signature ranges, their row map entries, and the rescore rows. Most are too large for the
caches to keep, so every vector query pays for them in storage requests, and those
requests are most of what a hybrid query waits on and most of what it costs. A host whose
instances have local disk can wrap the serving tier in a local replica (`ReplicaStore`),
which keeps whole copies of those objects on that disk.

   * **It copies what queries read.** The first read of an object whose key ends with one
     of the replica's suffixes queues a copy of the whole object, and is itself answered
     by the store. Suffixes come most wanted first: the query host copies every segment's
     signature matrix and row map before any rescore matrix, since the probe scan makes
     most of a vector query's requests.
   * **It copies in the background, gently.** One task copies queued objects one at a
     time, in large ranged reads with only a few in flight, so the copy leaves the network
     to the queries running beside it.
   * **It answers from a copy only once the copy is whole.** Until then every read goes to
     the store, so a partial copy is never read. After that, every ranged read of the
     object comes from the local file.
   * **It keeps within a byte bound.** When a new copy does not fit, copies are removed to
     make room, and an object larger than the bound is never copied.
   * **It changes nothing a query returns.** Objects are immutable, so a copy holds the
     same bytes as the store. A failed copy only leaves that object's reads where they
     were, and a read may queue it again later.

Without query counts, the replica copies every chosen object on its first read and makes
room by least-recent read, which suits a worker that serves one index for a while. A
worker shared by many indexes gives it their counts
([sharing one worker](#sharing-one-worker-across-many-indexes)).

The replica lasts as long as the instance. It keeps its copies in a subfolder of its own,
`quarry-replica`, of the folder that the host gives it. It starts empty, removing anything
a previous process left in that subfolder and nothing else, so its copies always come from
the store it wraps.

### Sharing one worker across many indexes

Least-recent use alone suits a worker whose queries spread evenly over its indexes. When
one worker serves many indexes (an index per language, say) and traffic is uneven, a burst
of queries for a rarely searched index evicts the data of a popular one, and the popular
index's next queries pay cold reads again. Requests cannot be routed by index, so every
worker sees the whole mix, and each must decide for itself which indexes deserve room.

An `IndexHeat` counts the queries of each index, with a weight that halves every 10
minutes, so it follows recent traffic, and names the `hot_count` most queried indexes as
hot. A host creates one and gives it to every layer that keeps data:

   * **Memory.** Given as `index_heat` in the engine's options, the engine counts each
     search and get, and the in-process cache keeps a newly loaded object only when its
     key belongs to a hot index; keys outside `indexes/` are always kept. Objects of other
     indexes are used for the query that loaded them but not kept in memory.
   * **The local replica.** Given as `heat` in its options, the replica copies an index's
     objects only once its count reaches `min_queries`, so a rarely searched index never
     starts a copy. To make room it removes the copies of the least queried index first,
     and only for an index queried more than that one; otherwise the new copy waits.
   * **The disk cache** needs no counts: keeping only reads seen twice already keeps a
     rarely searched index's one-off reads out.

Since every worker sees the same mix, their caches settle on the same popular indexes
without any routing. An index outside them still answers every query correctly; its reads
go to storage, as a cold worker's do.

### Warming a new worker

A new worker's caches are empty, and its own queries fill them slowly: one worker sees
only its share of the traffic, so many minutes pass before it has read what popular
indexes' queries read again. A deployment usually knows which indexes will be busy where
it runs, such as the languages most searched in a region, and can have a worker copy them
before their queries arrive.

   * **The host names the indexes.** `Engine::list_query_objects` lists the serving-tier
     objects a query of an index's newest epoch may read, with each one's size and role
     (small, dictionary, postings, and so on) from the manifest. The host seeds the local
     replica with them (`ReplicaStore::seed`), most wanted first. Seeded copies go ahead
     of any a read queued, skip the size request when the manifest gave the size, and are
     pinned: no other copy displaces them.
   * **Small objects go first, then whole indexes.** The Lambda query host copies every
     warm index's metadata, ID maps, dictionary indexes, and filter columns first, since
     every query reads them. Then it copies one index at a time, most searched first: its
     dictionary blocks, postings, stored fields, vector signatures, positions, and rescore
     rows. When the replica runs out of room, what is left out is the least searched
     index's, not a part of every index. Each copy serves reads once it is whole.
   * **Copies run after the response.** A function host freezes an instance between
     requests, so background copies only progress while a request runs. The Lambda host
     registers an extension in its own process that keeps each invocation open after the
     handler returns, while copies remain, for up to `WARM_AFTER_MS` (5 seconds by
     default) and never past the invocation's deadline. The caller has its response when
     the handler returns. The instance takes no new request meanwhile, so the platform
     may start a few more instances for the first requests; those that are not needed are
     retired as traffic settles. A deployment measures that cost against how much sooner
     its workers are warm, and sets the time to suit, or 0 to turn it off.

Warming changes nothing a query returns: an index's reads come from its copies once they
are whole, and from storage until then, as on any worker.

### What a worker keeps warm

The structures a query touches for every request are small and stay cached on a busy
worker: the manifest, each segment's [metadata](formats/README.md#segment-metadata) (the
child map, permission index and string table, row group offsets, and partition
directories, plus a delta segment's dictionary index), the epoch's shared dictionary
index, the dictionary blocks for common terms, the tombstone bitmaps,
and the filter columns.
Posting lists are cached as they are read. Vector data is not: every vector query reads
its probed signature ranges, their row map entries, and its rescore rows by ranged reads,
and no worker loads a whole matrix or row map into memory. A host with local disk may keep
whole copies of them on that disk instead ([the local replica](#the-local-replica)).

A worker also keeps the visibility bitset it computed for each claim set it has served,
keyed by the segment's permission index and the request's claims, compared as sets. A
document's visibility depends on nothing else, so a later request with the same claims
on the same segment reads no permission groups. A worker keeps bitsets for at most 16
claim sets per segment, one bit per document each. Nothing relies on that reuse: a query
that finds no bitset computes its own from the groups its claims name
([Permissions](formats/permissions.md#computing-visibility)).

### The cold path

A cold worker runs the same algorithm as a warm one. It reads only what the query needs,
by ranged reads, and never downloads a whole structure before answering:

   * It lists the commit log (round C1), reads the newest manifest (C2), reads each
     segment's [metadata](formats/README.md#segment-metadata) and the epoch's
     [shared dictionary](formats/lexical.md#shared-dictionary-bssd) index (C3), and then
     reads the dictionary blocks for the query's term keys (C4). A key takes one
     ranged read of one shared block for all the base segments together, plus one block
     read in each delta segment. The metadata is one read per segment, and it carries the
     partition directories, the child map, the permission index and string table, the row
     group offsets, and a delta segment's dictionary index, so no later round reads any
     of them.
   * In round 1 it reads only the permission groups the claims name
     ([Permissions](formats/permissions.md#computing-visibility)), with the filter columns
     and tombstones it needs.
   * In round 1 and round 2 it reads exactly the posting ranges and vector ranges the
     algorithms in [Ranking](ranking.md) select. The row map entries of the probed rows
     are read with the probed signature ranges, never the whole row map. Vector reads are
     coalesced: probed ranges of the binary signature matrix that lie at most 64 KiB
     apart are merged into one read, as are probed row map ranges at most 8 KiB apart and
     int8 rescore rows at most 32 KiB apart. Each gap balances two costs. Every byte a
     read returns shares the worker's one network link, so an unneeded kilobyte delays
     every other transfer. Every request costs the worker processor time to sign, send,
     and receive, and a function host's processor is slow enough that a cold query's
     hundreds of requests are a large part of its time. Rescore rows are scattered and
     each is large, so merging them saves many requests for bytes the link carries
     quickly; row map entries are small, so a narrow gap already merges most of them.
     The binary matrix keeps a wide gap because probed partitions are long runs of rows,
     so its gaps are few. Each request also has a price, which the merging lowers.
   * It never loads a whole vector matrix or row map into memory, on the query path or in
     the background. A [local replica](#the-local-replica) answers these same ranged
     reads from whole copies on local disk, once it has them.

Coalescing changes which reads happen, never what a query returns: a cold worker and a
warm worker produce identical results for the same request against the same epoch
([Ranking](ranking.md#determinism-and-exactness)).

### Picking up a new epoch

When the reader protocol finds a newer epoch, the worker fetches that epoch's manifest and
nothing else up front. Most of a new epoch's segments are segments the worker has already
cached (an epoch that adds a delta segment still references the existing base), so the
next queries read only the new delta's blocks and the new tombstone files. A new epoch
never causes a re-download of the base.

## Reader protocol

### The idea

An index's versions are the entries of its commit log,
`indexes/{indexId}/log/{epoch}.json`, and the newest entry is the live epoch
([Builder](builder.md)). There is no mutable "current version" pointer. A worker learns
about new epochs by listing the log after the entry it already has. Listing on every query
would add a durable-tier round trip to every query, so a worker lists at most once per
refresh interval and otherwise trusts what it last saw.

That gives Quarry its whole consistency model: a worker's view of an index is at most one
refresh interval stale, and within one query the view is perfectly consistent, because the
query reads one epoch's manifest and nothing else. A worker that cannot reach the log
keeps serving its last epoch only for a bounded time, which keeps this safe when storage
misbehaves. **Planned, not built:** a second guard, in which a worker that finds a block
missing (because garbage collection removed an old epoch) moves to the newest epoch and
tries again.

### Rules

`refreshSeconds` is the index's refresh interval, read from the cached manifest's
`settings` (default 60, allowed 1–900; [Builder](builder.md) lists every setting). For
each index, a worker caches the newest epoch it has seen, that epoch's manifest, and the
time it last confirmed that epoch was newest.

   1. **Choose the epoch.** If the cached epoch was confirmed less than `refreshSeconds`
      ago, use it. Otherwise, list `log/` on the durable tier, starting after the cached
      epoch's key (from the beginning of `log/` when no epoch is cached), following each
      page's `next_start_after` until the listing ends ([Storage](storage.md)), and take
      the newest entry. The whole listing, however many pages it takes, has one 4-second
      timeout. If the listing returns nothing after the cached epoch, the cached epoch is
      still the newest; either way, record the confirmation time.
   2. **If the listing fails** (an error or the 4-second timeout), keep serving the cached
      epoch and retry the listing on the next query. A worker may do this for at most 15
      minutes past the cached epoch's refresh time, that is, until 15 minutes after the
      moment the listing first became due. After that, it fails the index's queries rather
      than serve an epoch that garbage collection may already have deleted. A worker with
      no cached epoch has nothing to fall back on and fails the query.
   3. **Get the manifest.** If the chosen epoch's manifest is not cached, get
      `log/{epoch}.json` from the durable tier. Manifests never change, so a cached
      manifest is valid for as long as its log entry exists.
   4. **Pin the epoch for the query.** Resolve every later read in the query through that
      one manifest. A query never mixes epochs.
   5. **Recover from a missing block.** **Planned, not built:** this step. Today a block
      read that returns NotFound from both tiers fails the query with NotFound, and the
      engine neither re-lists nor retries. As designed, if a block read in an unpinned
      query returns NotFound, the epoch has been collected underneath the worker. The
      worker re-lists the log (as in step 1, ignoring the refresh interval) and retries
      the whole query once on the newest epoch. If the retry also fails, the query fails.

An empty log means the index does not exist; the query fails with an index-not-found
error.

Listings stay short because garbage collection keeps the log short. The retention set,
the log entries garbage collection keeps, is capped at the newest 1,000 entries, one
listing page, in addition to the `rollbackSeconds` limit
([Garbage collection](garbage-collection.md)). A cold worker's listing from the beginning
of `log/` therefore fits in one page plus the entries committed since the last collection,
and a warm worker's listing, which starts after its cached epoch, usually returns a
handful of entries. A busy index trades rollback horizon for these cheap listings: once
1,000 newer entries exist, an epoch leaves the retention set even if it is younger than
`rollbackSeconds`.

The 15-minute limit is what the retention and garbage-collection settings are built
around. A superseded epoch stays restorable for `rollbackSeconds` (within the 1,000-entry
cap), whose floor is `refreshSeconds` + 960 seconds, and garbage collection's grace period
before deleting the objects of a removed epoch is `maxMergeSeconds` + `refreshSeconds` +
960 seconds ([Garbage collection](garbage-collection.md)). The grace period covers a
worker that is one refresh interval plus the 15-minute stale limit behind, with a minute
of margin, however the epoch left the retention set, so a worker serving a stale epoch
within the limit never finds that epoch's objects deleted under it.

### Pinned epochs

A request may pin an epoch by number (the request's `epoch`, below), so that a caller
paging through results across several requests sees one consistent version. A pinned epoch
is honored while its log entry, `log/{epoch}.json`, exists. Garbage collection deletes the
entry in its first run after the epoch leaves the retention set
([Garbage collection](garbage-collection.md)).

A pinned request uses its epoch's cached manifest, or else reads `log/{epoch}.json`. A
missing entry fails the request with NotFound, the same error as a missing index, and so
does a block read of collected objects.

**A pin has an age limit.** A worker honors a pin only while the epoch is the newest that
the worker knows, or was replaced no more than `rollbackSeconds` ago. The worker reads the
time of the replacement from the manifest of the next epoch. An older pin fails with
NotFound, also when the worker still has the old manifest and its objects in a cache. This
limits how long a caller can read a deleted document, or a document with its old
audiences, through a pin. A host that needs a shorter limit must not pass `epoch` from
its callers.

**Planned, not built:** the `head` check and HTTP 410 below. The engine makes no `head`
request for a pinned epoch and has no distinct error for one that is gone. As designed:

   * A worker checks that a pinned epoch's log entry still exists with a metadata request
     (`head`) on `log/{epoch}.json`, at most once per refresh interval per pinned epoch.
   * If the log entry no longer exists, the request gets HTTP 410 Gone.
   * If the entry exists but any block read in the query returns NotFound, the request
     also gets HTTP 410 Gone. That can happen only when garbage collection removed the
     epoch after the worker's last check. A pinned query is never silently retried on a
     different epoch.

A caller that receives 410 starts its paging over without a pin, or with the epoch
reported in a fresh response.

### Errors

The reader protocol and request validation produce these failures. The library reports
them as `QuarryError` values: `InvalidRequest` for an invalid request, `NotFound` for a
missing index, entry, or block, and `Other` for a failed listing. The HTTP status is the
mapping for an HTTP host to use. **Planned, not built:** an HTTP host. The [Lambda query
host](run-modes.md#the-query-host) reports any of these as a function failure with the
error type `QuarryError`. For an `Other` error the host writes the cause to its log and
returns a fixed message, because a storage error can name buckets, keys, and request IDs.
A host of your own must do the same before it sends an error to an end user.

| Condition | HTTP status |
| --- | --- |
| The request is invalid (see the request rules below) | 400 Bad Request |
| The index's log is empty | 404 Not Found |
| A pinned epoch's log entry is gone, or a pinned query's block read returned NotFound | **Planned, not built:** 410 Gone. Today this is the same `NotFound` as a missing index, which an HTTP host would map to 404 |
| The log could not be listed and no epoch is usable (none cached, or the 15-minute limit passed) | 503 Service Unavailable |
| An unpinned query failed again after its one retry on the newest epoch | **Planned, not built:** 503 Service Unavailable. Today there is no retry, and a missing block fails the query with `NotFound` |

These statuses are the recommended mapping. **Planned, not built:** 410 as a status that
callers can rely on.

## Request

A request names one index and carries the query in the form the engine needs. The engine
never analyzes text or computes embeddings: the program that calls `search` analyzes the
query's text into tokens (the same way producers analyzed the documents) and embeds it
into a vector first ([Producers](producers.md)).

```jsonc
{
   "index": "articles",
   "epoch": null,                                   // or an epoch number, to pin one
   "tokens": { "exact": [ "solar", "panels" ], "loose": [ "solar", "panel" ] },
   "fields": [ "title", "content" ],
   "boosts": { "title.exact": 5.0 },
   "vector": { "field": "chunkVector", "f32": "<base64 of 1,024 little-endian float32 values>" },
   "filters": [ { "field": "site", "anyOf": [ "web" ] }, { "field": "publicationDate", "gte": "2020-01-01" } ],
   "claims": [ { "type": "role", "value": "member", "attributes": { "region": "r1" } } ],
   "phrase": { "enabled": true, "window": 100, "weight": 0.032, "mode": "proximity" },
   "match": "loose",
   "fusion": { "rrfK": 60, "lexicalWeight": 1.0, "vectorWeight": 1.0 },
   "vectorScanTarget": 48000,
   "pins": [ { "id": "doc-777", "rank": 1 } ],
   "k": 10,
   "from": 0,
   "depth": 100
}
```

| Field | Meaning | Default |
| --- | --- | --- |
| `index` | The index identifier, `[a-z0-9-]{1,64}` | Required |
| `epoch` | An epoch number to pin, or `null` for the newest epoch | `null` |
| `tokens` | Query tokens keyed by variant name. Each variant's tokens apply to every searched field that declares that variant, in order (order matters for phrases). An entry is one token, or an array of alternatives for one word, as in [documents](producers.md#token-positions) ([Ranking](ranking.md#words-with-alternatives)). A pair variant takes no tokens of its own: its pair tokens come from its source variant's ([Ranking](ranking.md#pair-terms)) | No lexical retrieval |
| `fields` | The text fields to search | Every `text` field in the schema |
| `boosts` | Weights keyed by field variant (`{field}.{variant}`); a boost replaces that variant's schema weight for this query | The schema's weights |
| `vector` | `field`, a vector field in the schema, and `f32`, base64 of exactly that field's `dims` little-endian float32 values | No vector retrieval |
| `vectors` | Vector fields scored by similarity instead of rank, each with `field` and `f32`, and optionally `weight`, `floor`, and `unknownWordWeight`, which default to the field's `similarity` in the schema ([Ranking](ranking.md#similarity-scoring)). A request takes `vector` or `vectors`, not both | None |
| `required` | Words every result must hold, as tokens by variant; not scored unless also in `tokens` ([Word rules](#word-rules)) | None |
| `requiredAny` | Words of which every result must hold any one form: an array with one entry for each word, each entry the forms of that word as tokens by variant ([Word rules](#word-rules)) | None |
| `excluded` | Words no result may hold, as tokens by variant ([Word rules](#word-rules)) | None |
| `minimumShouldMatch` | `variant` and `value`: how many of that variant's query tokens a result must hold ([Word rules](#word-rules)) | `queryDefaults.minimumShouldMatch`, or none |
| `filters` | Conditions every returned document must meet, combined with AND | None |
| `facets` | Fast fields to count the candidates by; see [facets](#facets) | None |
| `sort` | Fast fields to order results by, each `field` with an `order` of `asc` (the default) or `desc`; see [sort](#sort) | Score order |
| `searchAfter` | A sorted page's cursor: the `sort` of the last hit of the previous page ([Sort](#sort)) | None |
| `collapse` | `{ "field": ... }`, a fast keyword field: return one result per value of it ([Collapse](#collapse)) | None |
| `highlight` | `{}`, or `{ "fields": [...] }` naming text fields: report where each returned hit holds the query's words ([Highlights](#highlights)) | No highlights; with `{}`, the searched `fields` |
| `claims` | The caller's permission claims ([Permissions](formats/permissions.md)) | None |
| `phrase.enabled` | Whether to run the phrase rescore | `queryDefaults.phraseEnabled`, `true` by default |
| `phrase.window` | How many top fused candidates the phrase rescore examines | `queryDefaults.rescoreWindow` |
| `phrase.weight` | The largest phrase bonus: in `adjacent` mode, the bonus for a document in which every adjacent query pair occurs as a phrase | `queryDefaults.phraseWeight` |
| `phrase.mode` | `adjacent` rewards query neighbors that appear as neighbors in the typed order; `proximity` rewards every pair of query tokens by how close together it appears, in either order ([Ranking](ranking.md#phrase-rescore)) | `queryDefaults.phraseMode` |
| `phrase.maxGap` | In `proximity` mode, the co-occurrence cost at which a pair of tokens stops earning a bonus; greater than 0 ([Ranking](ranking.md#proximity-mode)) | `queryDefaults.phraseMaxGap` |
| `phrase.inOrderShare` | In `proximity` mode, the share of the bonus that rewards exact in-order neighbors, from 0 to 1 | `queryDefaults.phraseInOrderShare` |
| `synonyms.enabled` | Whether the epoch's [synonym set](synonyms.md) adds alternatives for the request's tokens | `queryDefaults.synonymsEnabled`, `true` by default |
| `synonyms.weight` | The multiplier on a synonym term's weight, from 0 to 1 ([Synonyms](synonyms.md#scoring)) | `queryDefaults.synonymWeight` |
| `commonWords` | `score` scores every term; `pairs` leaves the most common words that the query's pair terms cover to those pairs ([Ranking](ranking.md#leaving-common-words-to-their-pairs)) | `queryDefaults.commonWords` |
| `commonWordsShare` | In `pairs` mode, the share of a segment's units above which a covered word is left out, from 0 to 1 | `queryDefaults.commonWordsShare` |
| `match` | `loose` ranks by score alone; `exactFirst` puts documents holding every typed word, in an `exact` variant, ahead of the rest; `exactWordsFirst` applies the same order inside the word list only, then merges ([Ranking](ranking.md#exact-words-first)); `exact` searches only `exact` variants, ignoring the vector ([Ranking](ranking.md#exact-matching)) | `queryDefaults.match` |
| `fusion.method` | How each list's documents earn credit: `rrf` by rank, `minMax` by score rescaled between the list's lowest and highest, or `zScore` by score in standard deviations from the list's mean ([Ranking](ranking.md#fusion)) | `queryDefaults.fusionMethod`, `rrf` by default |
| `fusion.rrfK` | The reciprocal rank fusion constant | `queryDefaults.rrfK` |
| `fusion.lexicalWeight`, `fusion.vectorWeight` | Per-list multipliers in fusion | `queryDefaults.lexicalWeight` and `vectorWeight`, 1.0 each by default |
| `fusion.unknownWord` | What to do when a query word is rare: `variant`, the variant whose tokens are counted; `maxUnits`, the unit count below which a word is unknown; `lexicalWeight`, the word lists' weight then; and optionally `vectorWeight`, the `vector` list's weight then ([Ranking](ranking.md#unknown-words)) | `queryDefaults.unknownWord`, or none |
| `fusion.belowFloor` | `drop` returns nothing when no word matched and no document reaches a similarity floor; `nearest` returns the nearest documents despite their floors ([Ranking](ranking.md#similarity-scoring)) | `queryDefaults.belowFloor`, `drop` by default |
| `vectorScanTarget` | The minimum number of vector rows to scan, the recall and latency dial | `queryDefaults.vectorScanTarget` |
| `vectorOversample` | How many vector rows the binary stage keeps for rescoring, as a multiple of the vector list's depth ([Ranking](ranking.md#vector-retrieval)) | `queryDefaults.vectorOversample`, 8 by default |
| `vectorRowsPerDocument` | The most rows of one document that the binary stage keeps for rescoring ([Ranking](ranking.md#vector-retrieval)) | `queryDefaults.vectorRowsPerDocument`, 4 by default |
| `vectorBreadthDecay` | How much a document's other close rows add to its vector score, from 0 to 1 ([Ranking](ranking.md#vector-retrieval)) | `queryDefaults.vectorBreadthDecay`, 0 (off) by default |
| `fieldMatch` | Bonuses for documents whose whole field closely matches the query, each with `field`, `variant`, `weight`, and `minSimilarity` ([Ranking](ranking.md#field-matching)) | `queryDefaults.fieldMatch`, or none |
| `keywordMatch` | Bonuses for documents holding an exact keyword value, each with `field`, `anyOf`, and `weight` ([Ranking](ranking.md#keyword-matching)) | None |
| `pins` | Curated documents to place at fixed ranks: `id` and 1-based `rank` | None |
| `prefix` | Wildcard words: `tokens` (the words to expand, sent in their positions as usual), `maxExpansions` (1 to 64), and `minLength`; see [wildcards and repair](#wildcards-and-repair) | No wildcards; 3 expansions, and words of at least 3 characters |
| `repair` | Typo repair of one variant's words: `variant`, `edits` and `cjkEdits` (steps of `minLength` and `maxEdits`, 1 to 3), `minDocs`, `minGain`, `rareBelow`, `rareWeight` (0 to 1), and `skip` (words never repaired); see [wildcards and repair](#wildcards-and-repair) | No repair. With `repair`: `edits` of 1 from 4 characters and 2 from 8, `cjkEdits` of 1 from 2, `minDocs` 10, `minGain` 10, `rareBelow` 0, and `rareWeight` 0.3 |
| `asTyped` | Report what wildcards and repair would change in `rewrites`, without changing the search | `false` |
| `k` | Hits to return | `queryDefaults.k` |
| `from` | Hits to skip, for paging | 0 |
| `depth` | How many documents each retrieval list keeps; see [depth](#depth) | `queryDefaults.depth`, or at least `from` + `k`, or max(100, `from` + `k`) when neither is set |
| `vectorDepth` | How many documents the vector list keeps, when it should keep fewer than `depth`; see [depth](#depth) | `queryDefaults.vectorDepth`, or `depth` |

Every omitted knob takes its value from the schema's `queryDefaults`
([Schema](schema.md)). The stock defaults are `k` 10, `rescoreWindow` 100, `rrfK` 60,
`vectorScanTarget` 48,000, `phraseWeight` 0.032, and `phraseMode` `proximity`.

**Request rules.** A request that breaks any of these rules is rejected as invalid; the
engine never clamps or ignores an out-of-range value.

   * `k` is an integer of at least 1, `from` an integer of at least 0, and `from + k` may
     not exceed 1,000.
   * `depth` is an integer of at least `from + k` and at most 10,000. `vectorDepth` is an
     integer of at least `from + k` and at most `depth`.
   * A request needs `tokens`, `vector`, `vectors`, a `keywordMatch`, or a combination, or
     a `sort`. With only one list, the other is empty and fusion ranks by that list alone.
   * Every field in `fields`, `boosts`, `vector`, and `filters` must exist in the schema
     with a suitable kind; a vector's length must match the field's `dims`. Every field in
     `filters` must be declared `fast: true`.
   * **Ranges.** Every boost is finite and greater than 0. `fusion.rrfK`,
     `fusion.lexicalWeight`, `fusion.vectorWeight`, and `phrase.weight` are finite and at
     least 0. `phrase.window` is an integer from 1 to 10,000. `phrase.mode` is `adjacent`
     or `proximity`. `vectorScanTarget` is an integer of at least 0, `vectorOversample` is
     at least 1, `vectorRowsPerDocument` is an integer of at least 1, and
     `vectorBreadthDecay` is from 0 to 1. Every component of the query vector is finite
     (not NaN or ±∞).
   * **Similarity vectors.** Each field appears at most once. A vector needs a `weight`
     and a `floor`, from the request or from its field's `similarity` in the schema.
     `weight` and `unknownWordWeight` are at least 0, and `floor` is from 0 to below 1. A
     `fusion.unknownWord` names a variant the schema has, and its weights are at least 0.
   * **Exact modes.** A `match` of `exactFirst`, `exactWordsFirst`, or `exact` needs
     tokens for at least one variant the schema declares `exact`.
   * Within one variant, the scoring plan uses each distinct token once; repeated tokens
     still count in the `adjacent` phrase check, which uses the token sequence as given.
     Pair terms and the `proximity` phrase check use distinct words: entries holding the
     same alternatives, in any order, are one word.
   * **Filters.** A `keyword` field takes one of `anyOf`, `noneOf`, and `startsWith`,
     each an array of strings. With `anyOf`, a document passes when any of its values is
     in the array; with `noneOf`, when none is, so a document with no value passes. With
     `startsWith`, a document passes when any of its values starts with any string in the
     array; no string can be empty, and a value equal to a string passes. The comparison
     is by bytes, so to match a path and everything below it, end the string with the
     path separator. A `date` or `number`
     field takes any of `gt`, `gte`, `lt`, and `lte`; dates are ISO 8601 as in upsert
     operations ([Producers](producers.md)). A document with no value fails an `anyOf`,
     `startsWith`, or range filter. A filter can also name an entry field, with the
     keyword tests. Such a filter is tested on each access entry of a document, together
     with the claims ([Permissions](formats/permissions.md#access-entries)).
   * **Sizes.** These limits keep the work of one request bounded. A request over a limit
     is refused, and is never cut short:

     | What | Limit |
     | --- | --- |
     | Positions in each variant of `tokens`, `required`, `excluded`, and each entry of `requiredAny` | 1,000 |
     | Entries of `requiredAny`, each of which names at least one word | 100 |
     | `filters` | 100 |
     | Values of one filter | 10,000 |
     | `keywordMatch` clauses, and the values of each | 100 and 1,000 |
     | `pins` | 1,000 |
     | `prefix.tokens` | 100 |
     | `repair.skip` | 1,000 |
     | `claims` | 10,000 |
     | Bytes in each token, filter value, keyword value, pin ID, and claim string | 1,024 |
     | `vectorScanTarget` | 10,000,000 |
     | `vectorOversample` and `vectorRowsPerDocument` | 1,000 |

     `fields` names each field at most once.
   * **Claims are trusted input.** The API layer derives them from the caller's verified
     credentials, never from request parameters an end user controls. A claim has a
     `type`, a `value`, and `attributes` mapping attribute names to strings
     ([Permissions](formats/permissions.md)).
   * **Pins come from the API layer.** It supplies them from its own curation data, never
     from end-user input. Each pin's `rank` is an integer from 1 to 1,000, and a request
     names each pinned `id` at most once; pins may share a rank
     ([Ranking](ranking.md#final-order-pins-and-paging)).

### Word rules

Scoring treats every token as optional. Word rules say which words a result must or must
not hold, as filters do for other values:

```jsonc
{
   "tokens": { "exact": [ "solar", "panels", "roof" ] },
   "required": { "exact": [ "solar" ] },
   "excluded": { "exact": [ "wind" ] },
   "minimumShouldMatch": { "variant": "exact", "value": -1 }
}
```

   * A document holds a word when any searched field or child holds it. Synonyms do not
     count: a rule is about the words themselves.
   * `required` needs every distinct word listed, and `excluded` rules out any document
     holding one. Their words need not appear in `tokens`, and they add no score. An entry
     can hold [alternatives](producers.md#token-positions), and a document holds the word
     when it holds any of them.
   * `requiredAny` is for a word that an analyzer gives in more than one variant, such as
     its typed form and its stem. Each entry lists the forms of one word, as tokens by
     variant, and a document must hold one form of each entry. `required` asks for every
     word in each variant it names, so it cannot say that either form will do.
   * `minimumShouldMatch` counts the distinct words `tokens` sends for its variant. Its
     value is a count (`2`), a count that may be missing when negative (`-1`), or either
     as a percentage (`"75%"`, `"-25%"`, rounded down). The result is kept between 1 and
     the number of words. A query with no tokens for the variant ignores it.
   * `required` and `excluded` rule a document out of every list, vector results and pins
     included. `minimumShouldMatch` limits only the word lists, as a minimum in other
     engines
     limits its own clause, so a vector match can still return a document that lacks the
     words. A minimum of one needs no check.

**Cost.** Each rule reads its words' postings whole, before retrieval, and a word most
documents hold has a long list. Prefer rules on words that aren't common.

### Facets

A **facet** counts a query's candidates by the values of one fast field, as a search
page's sidebar shows them ("News (12), Video (4)"). It reads the same fast-value columns
filters use ([fast values](formats/fast-values.md)), for the candidates only, so it adds
no posting reads:

```jsonc
"facets": [
   { "field": "site", "size": 5 },
   { "field": "published", "ranges": [ { "key": "lastYear", "gte": "2025-01-01" }, { "key": "older", "lt": "2025-01-01" } ] }
]
```

   * **Keyword fields** return their `size` most common values (an integer from 1 to
     1,000, default 10), the most common first and equal counts by value. A document
     with several values counts once under each.
   * **Date and number fields** return `min` and `max` among the candidates (dates in
     milliseconds since the Unix epoch) and one count per range in `ranges`, in request
     order. A range takes a `key` and any of `gt`, `gte`, `lt`, and `lte`, as a range
     filter does. Ranges may overlap, and a value outside every range counts in none.
   * **Entry fields** count as keyword fields do, over the
     [access entries](formats/permissions.md#access-entries) that `matchedEntries` lists
     for each candidate. A candidate counts once under each value, also when several of
     its entries hold the value.
   * Every facet reports `missing`, the candidates with no value for the field.
   * A request takes at most 20 facets, and a facet at most 1,000 ranges. A facet field
     must be declared `fast`; keyword facets take no `ranges`, and date and number facets
     take no `size`.

**What is counted.** A facet counts the response's `candidates`: every eligible document a
retrieval list contributed, after filters, word rules, and permissions, before paging and
pins. They are the documents the query ranks, not every document holding a query word: a
lexical list keeps its best `depth` documents, so on a broad query the counts describe the
best matches rather than the whole index. A caller that wants counts over more matches
raises `depth`, which costs what a deeper query costs. **Planned, not built:** counting
every match, which needs every posting of the query's words read whole.

### Sort

By default results come in score order. A `sort` orders them by the values of fast
fields instead, as "newest first" or "by title" does:

```jsonc
"sort": [ { "field": "published", "order": "desc" }, { "field": "title" } ]
```

   * **Order.** Keys apply in turn, at most 8, each field once. A document with no value
     for a key sorts after every document that has one, in either order. A keyword
     document with several values sorts by the first of them in the key's order: its
     least for `asc` and its greatest for `desc`. Keywords compare as UTF-8 bytes, and
     dates as milliseconds since the Unix epoch. Documents equal on every key keep the
     [final order](ranking.md#final-order-pins-and-paging) among themselves: score, the
     schema's tie-breaks, then ID.
   * **With words or a vector**, the sort orders the request's candidates, the documents
     its retrieval lists found within `depth`, so it orders the best matches rather than
     every document that holds a query word.
   * **With neither**, the request browses: every eligible document is a candidate, after
     filters, word rules, and permissions, with a score of 0. A browse reads each
     segment's sort columns whole and checks every document's eligibility, so its cost
     grows with the index rather than with `depth`. Its [facets](#facets) count every
     eligible document.
   * **Pins** place documents in score order, so a sorted request takes none.

Each hit of a sorted request carries `sort`: its value for each key (`null` for a missing
value), then its ID. Sending that array back as `searchAfter` returns the hits that follow
it, so a caller pages through any number of results with `k` per page and no `from`:

```jsonc
"sort": [ { "field": "published", "order": "desc" } ],
"searchAfter": [ 1735689600000, "doc-1182" ],
"k": 20
```

A cursor needs no server state, because the order is total and the caller pins the epoch
([Pinned epochs](#pinned-epochs)). `searchAfter` needs a `sort` and takes no `from` and
no pins. The response's `candidates` and facets describe the whole result on every page,
not only what follows the cursor.

### Collapse

Some corpora hold many documents that a results page should show once: the chapters of
one book, the pages of one site. `collapse` keeps one result per value of a fast keyword
field:

```jsonc
"collapse": { "field": "series" }
```

   * **The group's best.** Each group keeps its best document in the
     [final order](ranking.md#final-order-pins-and-paging), after phrase rescoring,
     field matching, and recency; an exact tie keeps the document earlier in the index. A
     document with several values belongs to the group of its least value, and one with
     no value stands alone.
   * **`hits[].collapsed`** counts the other candidates its group held, so a page can
     offer "4 more from this series".
   * **Within the candidates.** A query collapses its candidates, the documents its lists
     kept within `depth`, so a page can hold fewer than `k` hits when many candidates
     share values; a larger `depth` gives it more to choose from. The response's
     `candidates` and facets count before collapsing. Pins are placed after it, so a
     pinned document may share a value with another hit.
   * **Paging.** A query with tokens or a vector pages a collapsed result with `from`. A
     [browse](#sort) collapses every eligible document before its cursor applies, so it
     pages with `searchAfter` and never shows a group twice; its groups keep their first
     document in sort order, and a tie keeps the document earlier in the index.

### Highlights

A search page marks the query's words in each result. The engine stores no text to mark,
but it knows where each word occurs: positions, the same ones [phrase
rescoring](ranking.md#phrase-rescore) reads. With `highlight`, each returned hit carries
`highlights`, one entry per field variant that holds a query word:

```json
"highlights": [
   { "field": "body", "variant": "exact", "child": 3, "positions": [ 12, 13, 40 ] },
   { "field": "title", "variant": "exact", "positions": [ 0 ] }
]
```

   * **Positions** are the indexes of the producer's token positions for that field's
     value, ascending and each listed once. The producer analyzed the text, so the caller
     maps each position back to the span of text it came from and marks it.
   * **Words** are the request's tokens for the variant, with any one-word synonym that
     expanded them ([Synonyms](synonyms.md)). A position holding any alternative of a
     word counts.
   * **Variants** count only when they keep `positions` and the request sends tokens for
     them. A pair variant keeps none.
   * **Child-unit fields** report the hit's best child only, as `child`, its index within
     the document, the same child `bestChild` names. A hit with no best child reports no
     child-unit field.
   * **Cost.** Highlights read positions for the returned page only, and phrase
     rescoring has often read them already. A field with no positions, or a hit holding
     no query word in a field, has no entry.

### Depth

The **depth** of a query is how many documents each retrieval list keeps. The lexical
skipping threshold is measured at that depth, the vector oversample is up to
`vectorOversample` × the vector list's depth rows, and only the first `depth` documents of
each list are fused ([Ranking](ranking.md)). A request may set `depth`; by default it is
max(100, `from` + `k`). The vector list keeps `depth` documents too, unless the request or
the schema sets a smaller `vectorDepth`. Then a deep word list, for a large rescore
window, runs beside a shallow vector list. A smaller vector depth rescores fewer vector
rows, but the binary scan still covers at least `vectorScanTarget` rows, so a caller that
wants a cheaper scan also lowers that. A `queryDefaults.vectorDepth` is raised to `from` +
`k` and lowered to `depth` when the request's paging needs it. The response echoes both
depths the query used.

Results are stable across pages only for the same epoch, the same knobs, and the same
depths. With the default, page 2 of a query is computed from the same candidate lists as
page 1 whenever both fit within 100 results, but a page that reaches past rank 100 raises
the default depth and can reorder earlier ranks. A caller that pages therefore sends one
explicit `depth`, at least the `from` + `k` of the deepest page it will fetch, on every
page, along with the pinned epoch, and sends one explicit `vectorDepth` too when it sets
one.

## Response

```json
{
   "index": "articles",
   "epoch": 42,
   "depth": 100,
   "hits": [
      {
         "rank": 1,
         "id": "doc-48112",
         "score": 0.0325,
         "lexical": { "rank": 1, "score": 6.84 },
         "vector": { "rank": 2, "score": 0.812 },
         "bestChild": { "key": "p12", "anchor": "#p12" },
         "stored": { "title": "Solar Panels on Every Roof", "url": "https://example.org/doc-48112" }
      }
   ],
   "candidates": 2417,
   "reads": { "requests": 3, "bytes": 412331, "localRequests": 0, "localBytes": 0 }
}
```

The values above are illustrative.

| Field | Meaning |
| --- | --- |
| `epoch` | The epoch the query read; a caller pins it to page consistently |
| `depth` | The depth the query used, the request's or the default; a caller keeps it constant to page consistently |
| `vectorDepth` | The vector list's depth the query used; see [depth](#depth) |
| `hits[].rank` | The hit's absolute 1-based rank, counting `from`: the first hit of a request with `from` 20 has rank 21 |
| `hits[].id` | The document's ID |
| `hits[].score` | The final score: fused, plus any phrase bonus, times any recency factor |
| `hits[].lexical`, `hits[].vector` | The document's rank and score in each retrieval list; omitted for a list the document is not in |
| `hits[].bestChild` | The child that best matched (`key` and `anchor` from the document store), for deep-linking; omitted when the match was on the document itself |
| `hits[].stored` | The schema's `stored` fields from the document store |
| `hits[].collapsed` | Present when the request [collapses](#collapse): how many other candidates share the hit's value |
| `hits[].matchedEntries` | Present when the index has [access entries](formats/permissions.md#access-entries): the entries through which the caller reaches the hit, each by its place in the document's `entries` list, from 0. An entry is listed when the claims can see it and it passes each entry filter. A document that was written with no entries reports `[ 0 ]` |
| `hits[].highlights` | Present when the request asks for [highlights](#highlights): each field variant's `field`, `variant`, `positions`, and for a child-unit field `child` |
| `hits[].sort` | Present when the request sorts: the hit's sort values, then its ID, which a [`searchAfter`](#sort) takes to continue after it |
| `candidates` | Distinct eligible documents across both retrieval lists before paging |
| `belowFloor` | Present and `true` when `fusion.belowFloor` is `nearest` and the hits came from below the similarity floors |
| `rewrites` | Present when wildcards or repair changed a word or would have: one entry per word with `variant`, `position` (its index in that variant's tokens), `typed`, `replacement`, `reason`, and `applied` ([wildcards and repair](#wildcards-and-repair)) |
| `facets` | Present when the request names facets: one entry per facet, in request order, with its `field`, `values` (`value` and `count`) for a keyword or `ranges` (`key` and `count`), `min`, and `max` for a date or number, and `missing` ([Facets](#facets)) |
| `reads` | Storage requests and bytes for this query. `localRequests` and `localBytes` count the reads a [local replica](#the-local-replica) answered, which `requests` and `bytes` leave out. **Planned, not built:** `reads.cacheHits`, and a [query record](observability.md#query-records) with the per-round breakdown |
| `timingsMs` | **Planned, not built:** wall time in total and per phase. The response has no timings today; the Lambda query host adds its own [`ms` and `cpuMs`](run-modes.md#the-query-host) |

Because ranks are absolute, a caller that searches several indexes can merge their results
by rank. A pinned document's `score` is its organic score, or 0 if it was not among the
candidates; its `rank` is the pinned rank.

## Wildcards and repair

Quarry stores words as hashed keys, so on its own it can't find the words that start with
a prefix. An index whose schema has [`wordList`](schema.md#word-lists) also keeps each
segment's words in plain text ([word lists](formats/word-list.md)), and a request can use
them. Nothing changes unless the request asks.

   * **Wildcards.** The caller sends a wildcard word as a token in its usual position and
     lists it in `prefix.tokens`. Quarry never decides on its own that a word is a prefix.
     In each listed variant, a position holding exactly that word becomes a position of
     the `maxExpansions` most common words that start with it, the word itself first when
     the index holds it. A word shorter than `minLength`, or with no such words, stays as
     typed.
   * **Repair.** With `repair`, each word of `repair.variant` that no document in scope
     holds is replaced by the best candidate, and each word held by fewer than `rareBelow`
     documents keeps its place and gains the candidate as an alternative weighted by
     `rareWeight`, scored like a [synonym](synonyms.md#scoring). A rare word is often a
     real word, such as a name, so the second form only suggests ("did you mean") and
     never takes a searcher's own results away.
   * **Candidates.** A candidate is a word within the allowed edits (a swap of two
     neighboring letters counts as one edit), or the word split into two words of at least
     3 characters each (2 in Hangul, kana, or Han characters). Every candidate must be in
     at least `minDocs` documents and `minGain` times as many as the typed word. Among
     those, the most likely typo wins, then the most documents: a doubled or undoubled
     letter or a changed accent is a likelier typo than another edit, a change at the
     first letter is a rarer one, and a split (a missing space) is a little less likely
     than one edit, because two short words often join into a string that was never meant
     as both. An edit can change or remove a typed accent, but not the letter under it,
     because a searcher who types an accent chose that letter. Words in Hangul, kana, or
     Han characters try splits first and take `cjkEdits`. Words listed in `skip`, words
     with a digit, words shorter than the first step's `minLength`, positions that already
     hold alternatives, and wildcard words are never repaired. Callers put words their own
     analysis recognized, such as a citation or a symbol, in `skip`.
   * **Other variants.** Quarry does no analysis, so a repair reaches only
     `repair.variant`. A caller sends that variant in the searcher's own spelling, and
     other variants, such as stemmed forms, keep the typed word.
   * **Scope.** Counts include only documents the schema's `wordList.claims` can see. A
     request's `anyOf` filters on `wordList.facets` fields narrow them to the documents
     with those values, so a search of one site is never offered a word only another site
     holds.
   * **The report.** Every change is an entry of the response's `rewrites`, so a caller
     can say what was searched. With `asTyped`, the search runs as sent and the entries
     have `applied: false`, which gives the "search instead for" link its search.

The merged word lists of an epoch are read once per worker and cached.

## Suggestions without a search

`suggest(request)` takes a search request and returns only the rewrites its wildcards and
repair would make, as `{ "index", "epoch", "rewrites" }`, without searching. Quarry can't
analyze a replacement, so a caller that wants a repaired word in every variant (stemmed
forms too) asks for suggestions, analyzes the suggested words its own way, and sends a
new search.

## Get by ID

`get(index, ids, epoch: Option<u64>, claims)` fetches documents by ID. For each ID that is
eligible in the epoch, it returns the document's stored fields (the schema's `stored`
fields, as a search hit's `stored` holds them) and its version; it omits every other ID.
The result names the epoch it read. An ID is eligible when the document:

   * exists in the epoch;
   * is not tombstoned; and
   * is visible to `claims`, by the same [permission predicate](formats/permissions.md)
     a search applies.

When the index has [access entries](formats/permissions.md#access-entries), each document
also has `matchedEntries`: the entries that `claims` can see, as a search hit reports
them. A get takes no filters. It takes at most 1,000 IDs, and its claims have the
[limits](#request) of a search request.

An ID that fails any of these is simply absent, so a caller cannot tell a document it may
not see from one that does not exist. `epoch` pins an epoch as a search request's
`epoch` does, and `None` reads the newest; a get follows the
[reader protocol](#reader-protocol), including its [errors](#errors), exactly as a search
does. Like search, get is part of the trusted query API: its `claims` come from the
calling program ([serving model](#serving-model)).

A get reads what a search reads for its pins and its page: the document ID map entries
for the IDs, their segments' tombstones, and the permission groups the claims name, in one
round, then the document store row groups that hold the eligible documents, in a second.
A cold worker first runs rounds C1 to C3; a get needs no dictionary blocks.

## Rounds

A query runs in dependent rounds. Everything inside a round runs in parallel, and a round
with nothing to fetch costs nothing.

| Round | Fetches | Only when |
| --- | --- | --- |
| C1 | Commit log listing (durable tier) | The cached epoch was confirmed longer ago than the refresh interval |
| C2 | Manifest (durable tier) | The epoch's manifest is not cached |
| C3 | Each segment's metadata (`meta.bin`: partition directories, child map, permission index and string table, row group offsets, and a delta's dictionary index), the shared dictionary index, and the synonym set | Not cached |
| C4 | The dictionary blocks for the query's term keys: one shared block per key, plus one block per key in each delta segment | Not cached |
| 1 | Posting lists of up to 32 KiB in full, and heads of longer lists (every list in full in a segment scored exhaustively); visibility data (the permission groups the claims name, filter columns, and tombstones); document ID map entries for pins; probed partition ranges of the binary signature matrix and their row map entries | Not cached |
| 2 | Blocks of blocked lists that can still matter (none in a segment scored exhaustively); int8 rows of vector candidates | Not cached |
| 2B | Child-unit blocks still unread for candidates that can reach θ | The breadth-bonus cap is greater than 0 and round 2 pruned such blocks |
| E | Posting blocks of each exact token that can hold a candidate's units, when not already fetched | `match` is `exactFirst` or `exact` |
| 3 | Position groups (and their posting blocks, when not already fetched) for candidates in the phrase window; for a child-unit field, the group holding the best child, or every group whose block intersects the child range of a document with no best child | Phrase rescore is on and some positions-enabled variant has two or more query tokens (two or more distinct ones in `proximity` mode) |
| 4 | Document store row groups for the returned page, one ranged read of `doc/rows.bin` each | Not cached |

The request's depth sets how much rounds 1 and 2 fetch: θ is the depth-th best score, so a
deeper query prunes fewer blocks, and the vector oversample, and with it the int8 rows
fetched in round 2, is up to `vectorOversample` × the vector list's depth rows. Skipping
is decided per segment: a segment with more than 4,000 terms in the plan does none, so
every one of its posting lists is read whole in round 1 and round 2 fetches none of its
blocks, while the query's other segments still skip
([Ranking](ranking.md#rounds-1-and-2)).

The final order breaks its last ties by document ID
([Ranking](ranking.md#final-order-pins-and-paging)), which comes from the document store.
Only tied runs (candidates equal on everything before the ID) that start within the
returned ranks need their IDs, plus the one tied run, if any, that straddles the edge of
the phrase window: it decides which candidates the window holds, while runs inside the
window are reordered after phrase scoring anyway. Rank fusion produces many exact ties,
so this keeps a hybrid query from reading a row group for nearly every candidate in the
window. Every such run's IDs load together, in one round, never run by run.

**The round bound.** A query runs at most four dependent rounds for the query itself (1,
2, 3, and 4), and a cold worker at most four more first (C1 to C4) to establish the epoch,
its directories, and the dictionary blocks: at most eight in all. Two conditional rounds
can add one each: round 2B, with a breadth bonus, and round E, in an exact match mode. A
warm worker with everything cached runs zero rounds for a query without a vector; a vector
query still reads its vector ranges in rounds 1 and 2. All of a round's reads go to the
serving tier except C1 and C2, which go to the durable tier, where the commit log lives.

Rounds are a budget an implementation is held to. **Planned, not built:** testing helpers
that record each read with the round it belongs to, so a read-budget test can assert
dependent rounds, requests, and bytes for a cold query and, for a query without a vector,
zero reads for its warm repeat ([Testing](testing.md#read-budget-tests)).

## Reading from storage

### Tier fallback and retries

Every block read goes to the serving tier first. If the serving tier returns an error or
times out, the worker reads the same key and range from the durable tier, which holds a
copy of every object the serving tier holds ([Architecture](architecture.md)). The query
is slower, not wrong. Ordinary retries with backoff apply to transient errors on either
tier.

NotFound is not a transient error. On the serving tier it falls back to the durable tier
like any other failure, because the object may be missing only from the mirror; NotFound
from the durable tier means the object is gone, and the query fails with NotFound.
**Planned, not built:** the reader protocol's [missing-block rule](#rules) in that case.

### Every read is idempotent

A block read asks for bytes of an object that never changes, under a name that is never
reused. Reading it twice, from either tier, at any time while it exists, returns the same
bytes. Nothing on the query path writes anything. So any read can be repeated, duplicated,
or abandoned without coordination, and a query that is retried from the start reproduces
the same result against the same epoch.

### Hedged reads

**Planned, not built:** hedged reads. No read is duplicated today, so a query waits for
its slowest read. This section is the design.

Object storage has a long latency tail: most reads return quickly, and a few take many
times longer. A query waits for the slowest read in each round, so with dozens of reads
per round, the tail sets the query's latency.

The designated tool against the tail is the **hedged read**: when a read has not returned
within a hedge delay, the worker sends a duplicate of the same read, uses whichever
response arrives first, and abandons the other. Hedging is safe only because every read is
idempotent: duplicates cannot conflict, and either response is correct.

   * A hedge goes to the same tier as the original. Falling back to the durable tier is
     for failures, not for slowness.
   * The hedge delay should sit near a high percentile of the tier's observed latency for
     reads of that size, so hedges stay a small fraction of requests. An implementation
     tracks the distribution per tier and derives the delay from it; it does not hard-code
     one.
   * A worker hedges each read at most once. Hedges are ordinary requests and appear in
     the query record's per-round request counts.

## Observability

**Planned, not built:** a query record. Today the response's [`reads`](#response) is all a
query reports. As designed, every query returns a query record with per-round requests,
bytes, raw-block and parsed-object cache hits, and wall time; segments and files touched;
terms planned, looked up, and found; posting lists read whole and heads read,
blocks fetched and pruned, and terms treated as non-essential; vector partitions probed,
rows scanned, and rows rescored; candidates by list and eligibility outcome; phrase window
and position groups fetched; per-phase times; and whether the worker was cold.
[Observability](observability.md) specifies the record.
