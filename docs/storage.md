# Storage

Quarry keeps everything in storage: the transactions producers commit, the commit log that
says which index version is live, the claims builders use to take turns, and the immutable
blocks queries read. There is no database, lock service, or queue. This document specifies
where every object lives, the small storage interface the engine reaches it through, and
the two adapters that implement that interface: one for Amazon S3 and one for a local file
system.

The design rests on three choices:

   * **Every object is immutable.** Nothing is ever overwritten, so the storage interface
     has no overwrite operation, and caches never need invalidating. A new index version
     is a new commit-log entry that names new and existing segments.
   * **Create-if-absent is the only coordination primitive.** Builders coordinate by
     creating objects only when the name is free. Exactly one writer can create commit-log
     entry N + 1, so exactly one builder publishes epoch N + 1. Every storage backend
     worth targeting provides an atomic create-if-absent, which is why Quarry runs the
     same way on a laptop and in the cloud.
   * **Two tiers, one truth.** The **durable tier** (S3 Standard, or a local `durable/`
     directory) holds every object and is the source of truth. The **serving tier** (S3
     Express One Zone, or a local `serving/` directory) holds a copy of only the objects
     queries read, for low-latency ranged reads. A builder copies new objects to the
     serving tier and verifies them before it commits, so a reader never sees an epoch
     whose blocks are missing there.

See the [architecture](architecture.md) for how the tiers and caches fit together, the
[builder](builder.md) for the protocol that writes these objects, and the
[glossary](glossary.md) for terms such as epoch, segment, and tombstone.

## Object layout

### Keys

Keys use `/` as the separator and compare as UTF-8 byte strings. Storage has two top-level
trees: `changes/`, the transient input the producer library writes, and `indexes/`, the
indexes themselves. Keeping changes out of the index tree means change notifications
filter on one prefix, retention of transactions is one rule, and permissions split
cleanly: producers write only `changes/`, builders read `changes/` and write
`indexes/`, and query workers read only `indexes/`. Producers also need read access to
two folders of the index tree: `indexes/{indexId}/log/`, to read the live manifest's
schema and settings, and `indexes/{indexId}/quarantine/`, to read the reports on their
rejected transactions.

The placeholders in keys are:

| Placeholder | Form |
| --- | --- |
| `{indexId}` | An index identifier, matching `[a-z0-9-]{1,64}` |
| `{epoch}` | The epoch number as 12 zero-padded decimal digits, so key order is numeric order (epoch 42 is `000000000042`) |
| `{attempt}` | The claim attempt as 3 zero-padded decimal digits, from `000` |
| `{ksuid}`, `{segmentId}`, `{beginKsuid}`, `{commitKsuid}` | A KSUID: 27 base62 characters whose byte order is creation-time order to the second ([formats](formats/README.md)). `{beginKsuid}` is minted when a transaction begins and `{commitKsuid}`, the commit ID, when it commits |
| `{nnnn}` | A 4-digit zero-padded decimal sequence number within a segment, from `0000` |
| `{field}` | A schema field name ([schema](schema.md)) |
| `{part}` | A part number within a transaction, 5 zero-padded digits from `00001` |
| `{sha256}` | The lowercase hexadecimal SHA-256 digest of a synonym set's canonical JSON bytes ([synonyms](synonyms.md#configuring-an-index)) |

Every object a builder writes outside a segment is named by a fresh KSUID (a shared
dictionary's two objects share one fresh folder), and every segment has a fresh KSUID as
its identifier, so two builder attempts at the same epoch never write the same name. Only
the names whose uniqueness *is* the coordination use sequential numbers: commit-log
entries and claims. A create of any other builder object that still reports `exists`
after [confirmation](#create-with-confirmation), so that the name holds bytes the builder
did not write, abandons the epoch: the builder never adopts another writer's object, and
never publishes a manifest whose checksum names bytes it did not write.

### The tree

```text
changes/{indexId}/
   parts/{beginKsuid}/
      {part}.jsonl                           transaction parts: upserts and ID deletes, written as they fill
   commits/{commitKsuid}.json                commit records: written once, last, by commit()
   synonyms/{sha256}.json                    synonym sets producers store, named by their content hash
indexes/{indexId}/
   log/{epoch}.json                          commit log: epoch N's manifest
   synonyms/{sha256}.json                    synonym sets epochs name, copied from changes/ by builders
   rebuilds/{commitKsuid}/                   stored task outputs of a replace or large transaction
   claims/{epoch}-{attempt}.json             builder claims
   quarantine/{ksuid}-{ksuid}.json           rejection reports: the commit ID, then a fresh KSUID
   gc/{epoch}-{ksuid}.json                   garbage-collection markers for removed epochs
   state/{ksuid}.json                        builder state objects: watermark and recent commit records
   tombstones/{ksuid}/{segmentId}.roar       tombstone bitmaps, one folder per writing builder attempt
   deletes/{ksuid}.bin                       recent delete versions (BSDV)
   shared/{ksuid}/
      dict-index.bin                         shared dictionary index (BSDX)
      dict-blocks.bin                        shared dictionary blocks, back to back (BSSD)
   segments/{segmentId}/
      meta.bin                               segment metadata: the sections below marked * (BSMB)
      *dict/index.bin                        dictionary index: each block's key range (BSDX); * in deltas
      dict/blocks.bin                        term dictionary blocks, back to back (BSDI)
      *children.bin                          child map (BSCM)
      idmap.bin                              document ID map (BSIM)
      post/{nnnn}.bin                        posting files of about 8 MB (BSPO)
      pos/{nnnn}.bin                         position files (BSPS)
      fast/{field}.bin                       fast-value columns (BSFV)
      fast/{field}.strings.json              keyword string tables
      vec/{field}/binary.bin                 sign-bit matrix (BSVB)
      vec/{field}/i8.bin                     int8 rescore matrix (BSVQ)
      vec/{field}/rowmap.bin                 row-to-document map (BSVM)
      *vec/{field}/partitions.bin            IVF centroids and offsets (BSVP)
      doc/rows.bin                           document store row groups of 128 rows, back to back
      *doc/offsets.bin                       each row group's byte range in doc/rows.bin (BSRO)
      src/{nnnn}.json.gz                     source rows, read only by merges (durable tier only)
      *aud/index.bin                         permission index: the audience groups (BSPX)
      aud/groups.bin                         audience records and document bitmaps (BSPG)
      *aud/strings.json                      permission string table
      words.bin                              word list, when the schema lists words (BSWL)
```

The four-letter codes are the file magic numbers of the binary formats
([formats](formats/README.md)). Keys marked * are not objects of their own: the builder
writes them as sections of the segment's `meta.bin`, and readers find them there
([segment metadata](formats/README.md#segment-metadata)). A base segment's dictionary
index is the exception, an object of its own, because queries use the epoch's
[shared dictionary](formats/lexical.md#shared-dictionary-bssd) for base segments. Where
each object is specified:

| Objects | Specified in |
| --- | --- |
| Parts, commit records, quarantine reports | [Producers](producers.md) |
| Synonym sets | [Synonyms](synonyms.md) |
| Commit log, manifests, claims, state objects | [Builder](builder.md) and [manifest format](formats/manifest.md) |
| Segment metadata | [Format conventions](formats/README.md#segment-metadata) |
| Garbage-collection markers | [Garbage collection](garbage-collection.md) |
| Dictionaries, postings, positions | [Lexical formats](formats/lexical.md) |
| Fast-value columns and string tables | [Fast values](formats/fast-values.md) |
| Vector matrices, row map, partition directory | [Vectors](formats/vectors.md) |
| Document store, ID map, child map, delete versions | [Document store](formats/document-store.md) |
| Permission index, groups, and string table | [Permissions](formats/permissions.md) |
| Tombstone bitmaps | [Tombstones](formats/tombstones.md) |

### Which tier holds what

| Prefix | Durable tier | Serving tier | Read by |
| --- | --- | --- | --- |
| `changes/{indexId}/parts/` | Yes | No | Builders, garbage collection |
| `changes/{indexId}/commits/` | Yes | No | Builders, garbage collection |
| `changes/{indexId}/synonyms/` | Yes | No | Builders, garbage collection |
| `indexes/{indexId}/log/` | Yes | No | Builders, query workers, garbage collection, producers |
| `indexes/{indexId}/claims/` | Yes | No | Builders, garbage collection |
| `indexes/{indexId}/quarantine/` | Yes | No | Producers and operators |
| `indexes/{indexId}/gc/` | Yes | No | Garbage collection, builders |
| `indexes/{indexId}/state/` | Yes | No | Builders, garbage collection |
| `indexes/{indexId}/deletes/` | Yes | No | Builders |
| `indexes/{indexId}/rebuilds/` | Yes | No | Builders, garbage collection |
| `indexes/{indexId}/tombstones/` | Yes | Yes | Query workers, builders |
| `indexes/{indexId}/shared/` | Yes | Yes | Query workers, builders |
| `indexes/{indexId}/synonyms/` | Yes | Yes | Query workers, builders |
| `indexes/{indexId}/segments/` | Yes | Yes | Query workers, builders |

The durable tier holds every key. The serving tier holds only what queries read: segments
(minus their source rows, which only merges read) and the epochs'
[objects outside segments](formats/manifest.md#objects-outside-segments) marked for it,
which are the tombstones, the shared dictionaries, and the synonym sets.
Query workers read the commit log and manifests from the durable tier: a reader lists the
log at most once per refresh interval and caches each manifest forever, because manifests
never change ([query](query.md)). If the serving tier is unavailable, the same reads can
go to the durable tier, which holds identical bytes under identical keys; queries get
slower, not wrong.

Segments are shared between epochs. An epoch that adds one delta segment references the
existing base segment by identifier, so publishing an update never copies the base. An
epoch is nothing but a commit-log entry listing segments and tombstones:

```text
log/000000000041.json  (epoch 41, kept for rollback) ──┬──► segment B1 (base)
                                                       └──► segment D7 (delta)
log/000000000042.json  (epoch 42, live)  ──────────────┬──► segment B1 (base)
                                                       ├──► segment D7 (delta)
                                                       ├──► segment D8 (delta)
                                                       └──► tombstones for B1 and D7
log/000000000043.json  (epoch 43, a later merge)  ─────────► segment B2 (new base)
```

A merge commits an epoch over a single new base. Old segments are deleted only when no
retained epoch references them ([garbage collection](garbage-collection.md)).

### Why listing happens only on the durable tier

Three protocols depend on listing keys in order: readers find the newest commit-log entry
by listing `log/` after the epoch they hold, builders count claims by listing
`claims/{epoch}-`, and builders find pending commit records by listing
`changes/{indexId}/commits/` from a point behind the watermark. Each needs entries in
ascending key order, paged from a starting key. S3 general-purpose buckets list that way.
S3 directory buckets, which Express One Zone uses, do not return listings in key order. So
every protocol listing happens on the durable tier. The one listing of the serving tier is
garbage collection's daily sweep for stray copies, which needs every key but no order
([garbage collection](garbage-collection.md#step-3-data-objects)). Conditional writes and
change notifications are also only needed on the durable tier, which is why everything
except the objects queries read lives there alone.

## Integrity

Every object Quarry writes carries a checksum, and every read is checked, so a corrupt or
truncated block is detected rather than served.

   * **Algorithm.** The checksum is a full-object CRC64NVME, the 64-bit CRC that S3
     computes by default for new uploads. Its parameters are those of the CRC-64/NVME
     catalog entry: polynomial `0xAD93D23594C93659`, initial value and final XOR all ones,
     input and output reflected; the checksum of the ASCII bytes `123456789` is
     `0xAE8B14860A799888`.
   * **Encoding.** A checksum is written as standard base64 (with padding) of the
     big-endian 8-byte value, the form S3 reports, so it is always 12 characters, such as
     `wdLj9KW2x9g=`.
   * **Recorded.** The engine computes every object's checksum and passes it to the store
     on create. The manifest's object tables record each object's byte length and
     checksum: one table per segment for the segment's files, and one top-level table for
     the epoch's [objects outside segments](formats/manifest.md#objects-outside-segments)
     (its delete versions, state object, tombstone files, shared dictionary index and
     blocks, and synonym set).
   * **Whole reads.** A reader that fetches a whole object verifies its length and
     checksum against the manifest's object table and rejects a mismatch as corruption.
   * **Ranged reads.** A checksum cannot cover part of an object, so a ranged reader
     verifies structure instead: the range must lie inside the recorded length, and the
     bytes must decode to exactly their stated size. For example, a posting list that does
     not end where its dictionary entry says it ends is corrupt.
   * **Mirror verification.** When the builder copies segment objects and the serving-tier
     objects outside segments to the serving tier, it compares each serving copy's
     checksum, from `head`, with the durable original's before it commits the epoch. A
     mismatch fails the build; nothing is published.

A transaction's commit record lists each of its parts with its length and checksum, and
the builder verifies every part against that entry as it reads it; a missing or truncated
part rejects the transaction ([producers](producers.md#integrity)). Objects that no object
table or commit record lists (commit records, claims, quarantine reports,
garbage-collection markers, and the manifests themselves) are protected by the store's
checksum check on create. Their readers parse them as JSON and reject malformed content.

## The interfaces the core depends on

The engine core reaches the outside world through two traits, `BlobStore` and `Clock`, and
nothing else. Swapping their implementations is what gives Quarry its [run
modes](run-modes.md). **Planned, not built:** `ChangeSource` and `MetricsSink`, two more
interfaces this document specifies. Neither exists as a trait.

| Interface | What it provides | Who uses it |
| --- | --- | --- |
| `BlobStore` | Immutable object storage | The core, twice: one for the durable tier and one for the serving tier |
| `ChangeSource` | Wake-ups that say an index may have work | **Planned, not built:** the trait. Build hosts wake builders with their own code, not the core |
| `MetricsSink` | A destination for the records every operation produces | **Planned, not built:** the trait, and hosts passing records to it. Hosts print or return records today |
| `Clock` | Wall time | The core |

The core is constructed from a durable `BlobStore`, a serving `BlobStore`, and a `Clock`.
Waking builders belongs to the build host, which turns wake-ups into calls to the core's
build entry point.

### BlobStore

A `BlobStore` is a flat namespace of immutable objects addressed by key. It has five
operations.

| Operation | Inputs | Result |
| --- | --- | --- |
| `get` | A key, and optionally a byte range given as an offset and a length | The object's bytes, or exactly the requested range of them. Fails with NotFound when the key does not exist |
| `head` | A key | The object's size in bytes, its CRC64NVME checksum, and its last-modified time in milliseconds since the Unix epoch; or "absent" when the key does not exist |
| `put_if_absent` | A key, the body, and the body's CRC64NVME checksum | `created` when this call created the object, or `exists` when an object already had that key |
| `list` | A prefix, and optionally a `start_after` key, a `delimiter`, and a `limit`; on an unordered store, a `continuation` instead of `start_after` and `delimiter` | Entries (each a key with its last-modified time), rolled-up `prefixes`, a `truncated` flag, and, when truncated, `next_start_after` (on an unordered store, `continuation`) |
| `delete` | A key | Success, including when the key does not exist |

There is no overwrite, append, rename, or copy. A copy between tiers is a `get` from one
store and a `put_if_absent` on the other.

Every `BlobStore` must guarantee:

   * **Atomic create-if-absent.** Of any number of concurrent `put_if_absent` calls for
     one key, exactly one returns `created`. No reader ever observes a partial object: an
     object is either absent or complete.
   * **Strong consistency.** A completed write is immediately visible to `get`, `head`,
     and `list`, from every client. A completed delete is immediately visible too.
   * **Ordered, paged listing.** `list` returns entries in ascending UTF-8 byte order of
     the full key, starting strictly after `start_after`, with at most `limit` items
     (default 1,000) counting entries and prefixes together. With a `delimiter`, every key
     that contains the delimiter after the prefix is rolled up into one entry in
     `prefixes`: the key up to and including the first such delimiter. A prefix appears
     only when at least one object exists beneath it. When more items remain, `list` sets
     `truncated` and returns `next_start_after`, and the caller continues by passing it as
     the next `start_after`. `next_start_after` is the last item's key when the page ends
     on an entry; when the page ends on a rolled-up prefix, it is that prefix with its
     trailing delimiter replaced by the next byte value (for `/`, the character `0`), so
     the next page starts after every key beneath the prefix instead of listing them
     again. This guarantee is required only of the durable tier.
   * **Complete, unordered listing.** A store that cannot list in key order, such as the
     serving tier, still returns every key under the prefix exactly once across its pages,
     in any order, without `delimiter`; a truncated page carries an opaque `continuation`
     that the caller passes back.
   * **Checksums.** The store records the checksum passed to `put_if_absent` and returns
     it from `head`. A store must reject a body that does not match its checksum rather
     than record it.
   * **Storage time.** Last-modified times come from the storage system (S3's clock, or
     the local file system's modification time), never from a writer's clock. An object's
     last-modified time is when its upload started, not when it completed, so it can show
     that a write began late but never that it finished late. Every age in Quarry is a
     worker's own clock minus a storage last-modified time (claim ages, build deadlines,
     and garbage-collection ages), so no two workers ever compare their clocks with each
     other. Each worker's skew from the storage clock is absorbed by a margin: the 300
     seconds in every builder lease, and, for the collector, the grace period and
     `orphanSeconds`, which tolerate minutes of skew.
   * **Exact ranges.** A ranged `get` returns exactly the requested bytes or fails. A
     range that extends past the end of the object fails; it never returns fewer bytes.

The serving tier needs `get`, `head`, `put_if_absent`, and `delete`, plus a complete,
unordered `list` for garbage collection's daily sweep. No protocol depends on its key
order.

### Create with confirmation

A create can succeed while its response is lost, and the writer's retry then reports
`exists` for an object the writer itself created. Every engine write therefore goes
through one rule:

```text
create_with_confirmation(store, key, body, checksum):
   result ← store.put_if_absent(key, body, checksum), retried on transient errors until the caller's deadline
   if result = created: return created
   stored ← store.head(key)
   if stored is present and stored.checksum = checksum and stored.size = size(body):
      return created          # this writer created it; the first response was lost
   return exists              # another writer's object holds the name
```

A builder's deadline (see [claims](builder.md#claims)) bounds every retry, so a create
never outlives the build it belongs to. Two different writers never produce matching
bodies by accident where it matters: a claim carries a random nonce, and every other
builder-written name is a fresh KSUID or a sequential name whose content names its
builder. A matching body under a sequential name, such as a commit-log entry, can only be
the writer's own.

The producer library writes every part and commit record through the same rule. It mints
a commit record's KSUID once per `commit()` call and retries only that key, and each part
lies under the transaction's own begin KSUID, so a retry that finds the object already
there with its own bytes has succeeded, and a retried commit can never apply a
transaction twice. The commit deadline bounds the retries of a commit record
([producers](producers.md#retrying-a-write)).

### ChangeSource

**Planned, not built:** `ChangeSource` as a trait with the two operations below. Today
each host has its own code and they share no interface: `quarry build --watch` in
`quarry-cli` runs the file-system watcher, the poller, and the sweep, and the Lambda build
host treats its [event](run-modes.md#the-build-host) as the wake-up. The contract below,
that wake-ups are only hints, already holds for all of them.

A `ChangeSource` tells a build host that an index may have new work. It has two
operations: `start`, which takes a callback that receives an index identifier, and `stop`,
which ends delivery. The [run modes](run-modes.md#change-sources) document lists the
implementations.

The contract is deliberately weak. Wake-ups are hints:

   * A source may deliver a wake-up more than once, for an index with nothing pending, or
     late.
   * A source may miss a wake-up entirely. A slow scheduled sweep, which wakes every
     index, runs in every mode as a safety net.
   * Correctness never depends on a wake-up. A builder always finds its work by listing
     the window behind the watermark ([builder](builder.md#the-window)), so a duplicated
     wake-up costs at most a wasted invocation, and a lost one at most a delayed build.

Only commit records wake builders: a source watches `changes/{indexId}/commits/`, and
parts being written trigger nothing.

### MetricsSink

**Planned, not built:** this trait and everything in this section. Today `Engine::build`,
`rollback`, and `gc` return their records to the caller, `search` produces no record, and
each host prints or returns what it gets ([observability](observability.md)).

A `MetricsSink` receives the structured record that every search, build, and garbage
collection produces ([observability](observability.md)). It has one operation, `emit`,
which takes a query, build, or collection record. A sink decides where records go; the
core never does. Emitting must not change the outcome of the operation that produced the
record: a sink that fails loses the record, not the query or the build.

### Clock

A `Clock` has one operation, `now`, which returns the current time in milliseconds since
the Unix epoch. It is the core's only source of wall time. The core uses it for the time
component of the KSUIDs it mints, for a manifest's `createdAt`, for the deletion time in
delete-versions entries, and as the local side of every age, which it measures against a
storage last-modified time (above). The check that a commit record is not named too far
in the future compares the record's name with its own last-modified time, and the check
that a transaction stayed open no longer than `maxTransactionSeconds` compares its commit
and begin KSUIDs, so neither uses a worker's clock. A fixed clock makes builds
reproducible in tests ([testing](testing.md)).

## S3 adapter

The S3 adapter, in the `quarry` crate behind its `s3` feature, implements `BlobStore` on
Amazon S3. Only that feature depends on the AWS SDK.

| Operation | S3 call | Notes |
| --- | --- | --- |
| `get` | `GetObject`, with `Range: bytes=a-b` when ranged, where `a` is the offset and `b` is offset + length − 1 | `NoSuchKey` becomes NotFound. A ranged response shorter than the requested length fails, because S3 truncates a range that runs past the end of the object |
| `head` | `HeadObject` with `ChecksumMode: ENABLED` | Returns `ContentLength`, the CRC64NVME checksum (base64), and `LastModified`. `NotFound` becomes absent |
| `put_if_absent` | One `PutObject` with `If-None-Match: *` and the `x-amz-checksum-crc64nvme` header; never a multipart upload | HTTP 412 Precondition Failed means `exists`. HTTP 409 `ConditionalRequestConflict` (a concurrent conditional write in flight) is retried. S3 rejects a body that fails the checksum |
| `list` | `ListObjectsV2` with `Prefix`, `StartAfter`, `Delimiter`, and `MaxKeys` | Each entry carries its `LastModified`; `CommonPrefixes` become `prefixes`; `IsTruncated` sets `truncated`, and the adapter computes `next_start_after` from the page's last item. On a directory bucket, which neither orders its listings nor supports `StartAfter`, it lists every key under the prefix with `ContinuationToken`, sorts them, and pages the sorted list by `start_after` itself |
| `delete` | `DeleteObject` | Idempotent: deleting a missing key succeeds |

**Single-request writes.** Every engine object is written with a single `PutObject`, so
each create is one atomic, checksummed request, and its last-modified time is when that
one request started (a multipart upload's is when the upload was initiated). The formats
keep every object far below `PutObject`'s 5 GB limit: posting files are about 8 MB,
transaction parts at most 64 MB, and a builder splits a segment whose single vector
matrix would exceed 4 GB ([the builder](builder.md#the-builder-loop), step 5).

**Bucket types.** The durable tier is an S3 general-purpose bucket, which lists in key
order, supports conditional writes, and sends event notifications. The serving tier is an
S3 Express One Zone directory bucket in the same region as the query workers, which gives
single-digit-millisecond reads. Directory buckets do not list in key order, which is why
no protocol lists the serving tier. The data in the serving tier lives in one Availability
Zone; that is acceptable because every serving object has a durable copy and can be copied
again.

**Bucket policy.** Because no engine object is ever overwritten, the durable bucket's
policy should deny any `PutObject` that lacks `If-None-Match`, so no program, engine or
otherwise, can overwrite an object by mistake:

```json
{
   "Version": "2012-10-17",
   "Statement": [
      {
         "Sid": "DenyUnconditionalPuts",
         "Effect": "Deny",
         "Principal": "*",
         "Action": "s3:PutObject",
         "Resource": "arn:aws:s3:::example-quarry-durable/*",
         "Condition": { "Null": { "s3:if-none-match": "true" } }
      }
   ]
}
```

With this policy in place S3 refuses `CopyObject` into the bucket, which is why the mirror
step copies with `get` and `put_if_absent` rather than a server-side copy. Apply the same
rule to the serving bucket where its bucket type supports an equivalent condition, and in
any case grant write access to the serving bucket only to builders.

## File-system adapter

The file-system adapter, in the `quarry` crate's `storage` module, implements
`BlobStore` on a local directory. Each tier has its own root directory, and a key maps to
the path `{root}/{key}`. It exists so the whole engine, including its coordination, runs
on one machine with the same guarantees as S3.

**`put_if_absent`** writes a new object in steps that make the final name appear
atomically and only ever point at a complete file:

```text
put_if_absent(key, body, checksum):
   if crc64nvme(body) ≠ checksum: fail                       # match S3's checksum rejection
   dir ← directory of {root}/{key}
   for each missing directory from {root} down to dir, outermost first:
      create it; flush it and its parent to disk              # so its new entry is durable
   tmp ← dir/.tmp-{random hex}
   write body to tmp; flush tmp to disk                       # F_FULLFSYNC on macOS, fsync elsewhere
   link(tmp, {root}/{key})                                    # link(2): fails with EEXIST if the name is taken
   remove tmp
   if link failed with EEXIST: return exists
   flush dir to disk                                          # fsync the directory so the new name is durable
   write the checksum to {root}/{key}.crc the same way (temporary file, flush, link);
      ignore EEXIST
   return created
```

Every directory the adapter creates is flushed, together with its parent, before
`put_if_absent` returns `created`, so a crash can never leave a durable object under a
directory entry that was lost. The `link` alone decides the outcome. Unlike a rename,
`link(2)` never replaces an existing name, so of two concurrent writers exactly one
succeeds and the other gets `EEXIST`. Readers never see a partial file, because the final
name is created only after the body is flushed. On macOS, `fsync` does not force data
through the drive's cache, so the adapter uses `fcntl(F_FULLFSYNC)` there.

**The checksum sidecar.** A local file system stores no checksum, so the adapter keeps it
in a sidecar file, `{name}.crc`, holding the base64 checksum. The sidecar is written only
after a successful link of the body, so a sidecar never exists for an object this writer
did not create. An `EEXIST` on the sidecar is ignored, because `head` may have written it
first (below).

**Operations.**

   * `get` reads the file, or the requested byte range of it, and fails if the file holds
     fewer bytes than the range requires. A missing file is NotFound.
   * `head` stats the file for its size and modification time and reads the checksum from
     the sidecar. If the sidecar is missing, because a writer crashed between linking the
     body and linking the sidecar, `head` computes the checksum from the body and writes
     the sidecar itself.
   * `list` walks the directory tree under the prefix, skips temporary files (names
     beginning `.tmp-`) and `.crc` sidecars, reports each file's modification time, sorts
     the full keys by UTF-8 bytes, and then applies `start_after`, `delimiter`, and
     `limit`, computing `next_start_after` by the same rule. A directory with no objects
     beneath it produces no entry and no prefix, matching S3.
   * `delete` unlinks the file, then its sidecar, and ignores either being missing. Empty
     directories left behind are harmless, because listing ignores them.

**Cleanup.** A crash can leave a temporary file behind, or a sidecar whose body was
deleted before the sidecar was. [Garbage collection](garbage-collection.md) deletes
temporary files more than an hour old, and sidecars more than an hour old whose body is
missing, and counts them in its record's `tempFiles`.

**Requirements.**

   * The adapter requires a local POSIX file system with hard links, exclusive `link(2)`,
     and directory `fsync`. Windows file systems are not supported.
   * Network file systems, and container bind mounts of host directories (such as Docker
     Desktop's on macOS), do not reliably provide an atomic, exclusive `link`. Do not use
     them. A container should keep its store on a volume inside the container.
   * Every process that shares a store must run on the same machine and see the same file
     system.
   * macOS file systems are case-insensitive by default, so two keys that differ only in
     case would name the same file. Quarry prevents that by construction: field names,
     which appear in keys, must be unique regardless of case ([schema](schema.md)), and
     index identifiers are lowercase. KSUIDs mix upper and lower case, but two distinct
     KSUIDs that differ only in case are vanishingly unlikely, and if it ever happened the
     second create would report `exists` and fail safely; it could never overwrite.
