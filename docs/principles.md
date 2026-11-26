# Principles

Quarry's design follows a short list of principles. Each principle came from a design goal
(see the [overview](overview.md#goals)) and was then applied consistently. Thus most
specific decisions in these documents are a principle applied to one case. When a new
question occurs, use these principles to answer it.

Each principle below has three parts: the statement, the reason, and what the principle
rules out. A principle that rules out nothing is not a principle, so the last part is as
important as the first.

## 1. Blocks are immutable, and create-if-absent is the only coordination primitive

**The principle.** Quarry writes every object one time, with create-if-absent, and never
changes it. To publish a new index version, a writer creates the next-numbered commit-log
entry, and exactly one writer can create it. Builder claims, gc markers, and every other
coordinating file use the same primitive.

**Why.** Immutability makes every copy of a block valid forever. Thus caches need no
invalidation, and readers can never see a half-updated structure. Every storage backend
that is a useful target provides create-if-absent. S3 provides it as a conditional
`PutObject` with `If-None-Match: *`. A local POSIX file system provides it as a temporary
file linked into place with `link(2)`, which fails atomically when the name is taken.
Sequentially numbered log entries make that primitive into mutual exclusion: two builders
that race for epoch *N* + 1 cannot both win. When the response to a write is lost, the
writer compares the stored object's checksum with its own
([create with confirmation](storage.md)). Thus retries are also unambiguous.

**What it rules out.**

   * A mutable head pointer advanced by compare-and-swap. It needs ETags, which local
     disks do not have. A mutable pointer is also exactly the kind of object that no cache
     can hold.
   * Locks, leases, or a coordination service as the mechanism that makes commits safe.
     Claims exist, but only to prevent duplicate work. A builder whose claim expired can
     still finish, and it then loses at commit.
   * Time-sortable names for commit entries. Two writers make two different names, and
     both succeed. Ordering is not exclusion.
   * An overwrite of any object, at any time. A deployment's S3 bucket policy should deny
     any `PutObject` without `If-None-Match`.

## 2. Storage is the only shared state

**The principle.** Producers, builders, query workers, and the garbage collector
communicate only through storage. Compute processes own nothing, and hold nothing that
cannot be rebuilt from storage.

**Why.** If every answer can be made again from storage alone, shard placement, replica
management, warm-up orchestration, and failover copying are not necessary. Any worker can
answer any query for any index, a new worker is useful immediately, and the loss of a
worker loses nothing. Every run mode also behaves the same: two directories on a laptop
and two S3 buckets in the cloud provide the same primitives, so the same code coordinates
the same way in both.

Every age that matters for safety (claim ages, build deadlines, and garbage-collection
ages) is a worker's own clock minus a storage last-modified time. Thus no two workers ever
compare their clocks with each other. A margin absorbs a worker's skew from the storage
clock: the 300 seconds in every builder lease, and the collector's grace period and
`orphanSeconds`, which tolerate minutes of skew. The check that a commit record is not
named too far in the future also compares the record's name with its own storage time, not
with any worker's clock.

**What it rules out.**

   * Queues, databases, or caches as coordination or correctness mechanisms. A
     notification is a hint that wakes a builder. The truth is always a listing of
     storage.
   * Correctness decisions based on any cache. Caches only make work faster. The epoch to
     read always comes from the commit log.
   * Workers that own a shard, a partition, or an index.
   * A comparison of two processes' wall clocks to make any safety-critical decision.

## 3. Dependent read rounds are bounded

**The principle.** A query does a small, fixed maximum number of sequential waits on
storage. Everything inside a round is issued in parallel. The bound, for warm and cold
workers, is in [query execution](query.md#rounds).

**Why.** Storage latency is on the query path, so the number of dependent round trips, not
the number of bytes, dominates latency. A bound on rounds is a bound on the worst-case
query. That includes the first query of a new worker, and it is the reason that the system
can survive a cold burst. Block size, posting layout, the split between list heads and
blocks, vector partitioning, and the lazy document store all exist to keep the round count
fixed and the requests of each round few. When a query needs many small ranges of one
object, the reader coalesces them, because an extra request costs more than a few hundred
extra kilobytes.

**What it rules out.**

   * Graph-based vector indexes such as HNSW. Their search is a long chain of dependent
     pointer hops, which is the worst access pattern against remote storage.
   * Formats in which a reader must read one structure to find the next, for more rounds
     than the specified rounds allow.
   * A download of a whole index, or of any large structure, on the query path or in the
     background. Workers are stateless and each one serves every index, so a worker can
     never rely on a cached index, and a fully cold query reads only what it needs.

## 4. Results are exact; skipping and prefilters never change answers

**The principle.** Every optimization that avoids work must be provably unable to change
the result. Term skipping, block-max pruning, and the permission index make queries
cheaper, never different.

**Why.** An optimization that sometimes changes answers makes relevance untestable and
hides bugs: a missing result looks like a ranking effect, not like a defect. Quarry's
skipping has three properties:

   * It uses stored score ceilings that are true upper bounds (a term's maximum impact and
     a block's maximum impact).
   * It sums every score in one fixed order.
   * It prunes only when a ceiling is safely below a floor θ that counts only documents
     that can actually be returned, with a margin that absorbs floating-point rounding.

Thus a skipped block provably holds nothing that could enter the result depth. Where no
such proof exists, Quarry does not skip: a segment with more than 4,000 terms in a query's
plan has every one of its postings scored.

The permission index reads only the audiences that a searcher's claims could satisfy, so
everything it skips is invisible to that searcher. Final ordering uses stable tie-breakers
down to the document ID. Thus a given epoch and request always produce the same page, and
paging with one epoch, the same knobs, and one `depth` never repeats or skips a document.

Only one stage is approximate by design: vector retrieval, which is approximate
nearest-neighbor search by nature. Even there, the approximation is a stated, tunable dial
(`vectorScanTarget`) with deterministic tie-breaking. The binary stage only nominates
candidates, and int8 rescoring orders them.

**What it rules out.**

   * Heuristic early termination ("stop after the first thousand matches").
   * Truncating a chunk-ranked list and then collapsing, which can return fewer than *k*
     distinct documents. Collapse occurs during collection.
   * Ranking by Hamming distance alone.
   * Result order that depends on the order in which reads arrive.

## 5. Permissions are exact, never approximated

**The principle.** The collector checks every candidate document against the searcher's
claims with the exact permission predicate, before the document can enter a result list. A
document is never hidden from someone who is entitled to see it, and never shown to
someone who is not.

**Why.** Access control is a correctness property, not a relevance property. Pre-flattened
approximations, such as expanding audiences into role lists or filtering after ranking,
leak documents or hide them without notice. The exact rule is affordable for every
candidate because the builder and the query each prepare the check:

   * The builder compiles each distinct audience one time into a compact binary record
     with dictionary-encoded strings. The records are grouped by type and value, each with
     a bitmap of the documents that carry the audience.
   * The query compiles the caller's claims one time into a hash map. It evaluates the
     rule one time per distinct audience in the groups that its claims name, and unions
     the bitmaps of the satisfied audiences.

Thus the check of each candidate is one bit test.

The predicate is pluggable: Quarry ships the `subset-match` predicate, and a deployment
with a different permission grammar supplies its own predicate over its own stored format.
A deployment should property-test its predicate against its own reference implementation,
so that a difference between the two cannot stay unnoticed.

**What it rules out.**

   * Permission filtering after the top results are chosen, which can return fewer results
     than requested or leak counts.
   * Lossy permission encodings, and approximate permission filters that can exclude an
     allowed document.
   * Engine-side interpretation of claim lifetimes. Expiry belongs to claims on the
     caller's side: an application stops issuing or sending an expired claim. Audiences
     have only `exact` and `anyOf` attributes.
   * Claims taken from request parameters that an end user controls. Claims are trusted
     input that the calling service derives from verified credentials.

## 6. Analysis and embedding live outside the engine

**The principle.** Quarry receives finished tokens and finished vectors. Producers analyze
and embed documents before they write them in a transaction. The query caller analyzes and
embeds the query before it searches.

**Why.** Text analysis is language-specific and changes on its own schedule, and embedding
models change faster still. Because both are outside the engine:

   * Quarry stays a general storage, retrieval, and ranking product.
   * Each deployment can choose its own analysis and model.
   * An analysis upgrade is a replace, not an engine release.

Quarry still helps to detect drift. Commit records can carry opaque analysis fingerprints,
and the builder counts the fingerprints that do not match the manifest's. That count tells
a deployment that its index needs a rebuild.

**What it rules out.**

   * Tokenizers, stemmers, or embedding clients inside the engine, or as required
     dependencies.
   * Engine-side interpretation of deployment rules about documents, such as default
     audiences.
   * Any query-time path in which the engine calls a model.

## 7. The core is cloud-agnostic, behind small interfaces

**The principle.** The engine core depends on two interfaces and on nothing else: a
`BlobStore` with five operations (get, whole or a byte range; metadata lookup;
create-if-absent; listing; and delete), and a clock. AWS appears only in adapters and
hosts. **Planned, not built:** a change source and a metrics sink as two more interfaces
([storage](storage.md#the-interfaces-the-core-depends-on)).

**Why.** A small storage surface is easy to implement correctly, easy to emulate, and easy
to test. Because of it, the same engine runs on a laptop with two directories, on a laptop
against real S3, and in Lambda. Because of it, the storage tier can also be replaced if a
backend's latency or pricing changes. Every service that the engine depends on is one more
thing to emulate locally and operate remotely, so the core depends on none.

**What it rules out.**

   * AWS SDK calls, or any cloud SDK, in the core. Only the S3 adapter uses the AWS SDK,
     and it compiles only with the `quarry` crate's `s3` feature.
   * Engine features that need storage operations other than the five, such as overwrite,
     compare-and-swap, or server-side queries.
   * Coordination through a cloud queue, such as an SQS FIFO queue per index.

## 8. Local mode is first-class, and it is where performance is guarded

**The principle.** Local mode is a complete deployment, not a mock. Wall-clock latency is
validated remotely. **Planned, not built:** asserting read budgets, measured in dependent
rounds, requests, and bytes, in local tests for cold and warm queries
([testing](testing.md#read-budget-tests)).

**Why.** If developers can develop, debug, and test the engine without a deployment, they
develop and test it more. A count of reads is deterministic and has meaning on any
machine. A laptop's latency numbers have no meaning, because of its network distance from
the cloud. A counting store records every read with its key, range, size, and query round.
Thus a test can start a fresh engine with empty caches, run real queries against a built
index, and fail when a change adds a round or a request.

A latency store adds tier delays, so local wall time approximates the remote shape. A
fixed clock with seeded random sources makes builds byte-reproducible, so a format change
shows as a diff. The local file-system adapter keeps the "mirror before commit" ordering
of remote mode under test.

**What it rules out.**

   * Features that work only in the cloud, or only with a cloud emulator.
   * Performance testing that relies only on timing.
   * Non-deterministic builds, such as an unseeded random number generator in partition
     reseeding.

## 9. Rebuilds are routine

**The principle.** A full rebuild of an index is an ordinary, safe, frequent operation. It
is used to create an index, change its schema, or re-index after an analysis or embedding
change.

**Why.** If rebuilds are cheap and safe, everything that is fixed in the stored bytes can
be changed safely, and formats can stay simple because they never need in-place migration.
A producer requests a rebuild with a replace. A replace is a transaction that replaces
every document of the index and, optionally, its schema. It is committed like any other
transaction and built as a fresh base.

A replace deletes every document older than its replace version, and the highest version
wins, whatever order transactions are applied in. Other transactions can commit changes
while a long replace is being written. Those changes survive the replace when their
versions are at or above the replace version, and nothing is lost or duplicated. Rebuilds
carry recent delete versions forward, so a delayed upsert cannot resurrect a deleted
document. A rolled-back replace is never applied again. A rejected replace, which is
invalid or failed too often, is recorded by an advance epoch, so it is never retried.
Rollback itself is one commit of an earlier manifest.

**What it rules out.**

   * In-place migration of stored formats.
   * Downtime, or a second index swapped in by hand, to change a schema.
   * Settings changes that would invalidate stored data without notice. Anything that is
     fixed in the bytes changes only through a rebuild.

## 10. Configuration over engine changes

**The principle.** Everything that differs between corpora is declared per index in the
schema and settings: fields and their kinds, token variants and their weights, vector
dimensions and partitioning, the permission predicate and attributes, the collapse key and
aggregation, tie-break fields, recency adjustments, query defaults, and merge thresholds.
A new use case is a new schema, not a fork.

**Why.** One engine can then serve many indexes and many teams, and relevance is tuned as
it is on a hosted engine. The schema is explicit about the two classes of tunable
parameter:

   * Build-time parameters (BM25 `k1` and `b`, a field's kind, unit, or variants, and
     `rescoreDims`) are fixed in impacts and stored rows, so a change to one requires a
     rebuild.
   * Query-time parameters (fields, boosts, filters, the phrase window, weight, and mode,
     fusion weights and the RRF constant, the vector scan target, the depth, and the page)
     are part of each request, and a change to one costs nothing.

Schema weights and `queryDefaults` are defaults for those query-time parameters. The
builder never multiplies a weight into impacts, so a request can override any of them at
no cost. But a change to a stored default is a schema change: it changes the `schemaHash`
and needs a replace. Every setting has a default and an allowed range, and the builder
quarantines a change that violates one.

**What it rules out.**

   * Corpus-specific behavior in engine code, such as hard-coded fields or ranking
     constants.
   * Unvalidated settings, or settings with no default.
   * An unclear division between build-time and query-time parameters.

## 11. Observability is part of the contract

**The principle.** Every search, build, and garbage collection returns one structured
record of what it did, with fixed field names, as part of the core's output. The host
decides where records go.

**Planned, not built:** a record for each search, and the read-budget tests. Builds and
garbage collections return their records today. A search returns only its read counts
([observability](observability.md)).

**Why.** A serverless engine has no long-running process to inspect, so its own accounting
is the only view of its behavior. Records count:

   * reads and bytes per dependent round;
   * cache hits;
   * segments and files touched;
   * terms and blocks skipped;
   * vector partitions probed;
   * candidates before and after eligibility;
   * conflicts;
   * quarantines;
   * time per phase.

The same records drive the read-budget tests and production alarms, so a test failure and
an alarm describe a regression in the same terms. Garbage collection reports late commit
records and the age of the oldest pending commit. Thus problems that would otherwise be
silent become visible, such as a producer that stalls past its write deadline.

**What it rules out.**

   * Metrics added in hosts, with names that differ between local and remote.
   * Silent failure modes: skipped files, lost commits, and stuck merges are always
     counted.
   * A core that depends on a particular metrics or logging service.
