# Overview

Quarry is a search engine that runs without servers. All the data of an index is in files
in object storage. Short-lived compute processes read only the parts of those files that a
query needs, and they cache what they read in memory. When nobody searches, nothing runs
and the only cost is storage. When a burst of traffic arrives, as many workers as the
platform permits can start at the same time. This is possible because no worker must load
or own data before it can answer a query.

This document explains the problem that Quarry solves, how its parts fit together, and
what occurs from end to end when Quarry answers a query and when it publishes a change.
The linked documents give the details. The [glossary](glossary.md) defines the terms.

## The problem

Every traditional search engine copies its index onto the machines that answer queries. It
then uses much effort to manage those copies. It must decide which machine holds which
shard, route each query to the correct machine, replicate for availability, and copy
everything again when a machine fails or a new machine starts. That model has three costs
that are important for many workloads:

   * **It cannot scale to zero.** A cluster that holds the index must continue to run to
     hold it. Thus an index that is searched a few times an hour costs as much to keep
     available as an index that is searched constantly.
   * **Scaling up is slow and risky.** A new node is not useful until its shards are
     copied and warmed. When many nodes start at the same time, they all put a heavy load
     on the same source at the same time. This is a cold storm.
   * **The cluster is a system to operate.** Shard placement, replica management,
     rebalancing, version upgrades, and failover are continuous work for the operator of
     the cluster.

Quarry removes the problem and does not manage it. The index is in exactly one place,
object storage. Its layout lets a worker answer a query with only a few quick rounds of
small reads. Compute owns nothing. Any worker can answer any query for any index. A new
worker is useful on its first request. When a worker is lost, nothing else is lost.

## Goals

The design goals of Quarry, in priority order:

   1. **Scale to zero.** No idle cost other than storage.
   2. **Near-instant scale-up with no cold storm.** Many workers can start at the same
      time, and the first query of each worker reads only the blocks that the query needs.
   3. **Warm query latency comparable to a managed search cluster**, on the order of tens
      of milliseconds of engine time.
   4. **Operational simplicity.** No cluster software, no shard management, and no version
      upgrades of a running service.
   5. **Exact per-document access control.** Quarry checks every candidate against the
      permissions of the searcher with the exact rule, never with an approximation.
   6. **Freshness in minutes, and rebuilds cheap enough to be routine.**

Every part of the design serves one of these goals. The [principles](principles.md) state
the rules that follow from them.

## What Quarry does

Quarry does three things. These three things are the whole engine:

   * **Storage.** It defines the file formats of an index and their layout across two
     storage tiers ([architecture](architecture.md), [storage](storage.md), and the
     [format documents](formats/README.md)).
   * **Retrieval.** It finds candidate documents by keyword matching and by meaning
     ([ranking](ranking.md)). Keyword matching is lexical retrieval over posting lists of
     precomputed BM25 impacts, with block-max skipping. Retrieval by meaning is vector
     retrieval over 1-bit signatures in IVF partitions, rescored with int8 vectors.
   * **Ranking.** It scores candidates, merges the lexical and vector lists with
     reciprocal rank fusion, boosts phrase matches, enforces per-document permissions,
     collapses chunk entries such as passages into their parent documents, and returns a
     page of results in a stable order ([ranking](ranking.md)).

Quarry is general-purpose. Every choice that is specific to a corpus (fields, ranking
parameters, vector settings, and collapse behavior) is per-index configuration in the
[schema](schema.md). Thus different teams can run different indexes on the same engine.

Two things are intentionally outside Quarry:

   * **Text analysis.** Tokenization, normalization, and stemming occur before Quarry sees
     any text. Quarry receives finished tokens and treats them as opaque strings.
   * **Embedding.** The model that a deployment chooses makes the vectors for search by
     meaning. Quarry stores and searches them. A 1,024-dimension float32 vector is a
     typical example.

Both occur in producers on the write side and in the query caller on the read side. As a
result, the engine has no code that is specific to a language or to a model. A deployment
can also change its analysis or its embedding model without a change to Quarry.

## How the pieces fit

Quarry has four kinds of participants. Only storage connects them:

| Participant | What it is | What it holds |
| --- | --- | --- |
| Producers (outside Quarry) | The ingest service of a deployment, or scripts during development, that call the producer library of Quarry | Nothing; they commit transactions |
| Builders | Workers that make new index versions from committed transactions | Nothing after they finish |
| Query workers | Stateless processes that answer searches | Only caches, which are safe to lose |
| Storage | A durable tier and a serving tier: object storage, or two local directories | All index data, immutable, plus the parts and commit records of transactions, and the commit log |

A garbage collector also runs on a schedule. It deletes what no retained index version
needs. The [architecture](architecture.md) describes each component.

```text
   Producers (outside Quarry)                         Query callers (outside Quarry)
   validate, analyze, embed                           analyze and embed the query
            │                                                    │
            │ commit transactions                                │ search request
            ▼                                                    ▼
   ┌──────────────────────── Durable tier ──────────────┐   ┌──────────────────┐
   │ changes/{indexId}/   parts and commit records      │   │  Query workers   │
   │ indexes/{indexId}/   commit log, claims, segments, │◄──┤  (stateless,     │
   │                      tombstones, deletes, state    │   │   cached blocks) │
   └──────┬───────────────────────────▲─────────────────┘   └────────┬─────────┘
          │ read changes               │ 1. write segments            │
          ▼                            │ 3. create log entry N + 1    │ block reads
   ┌──────────────┐                    │                              ▼
   │   Builders   ├────────────────────┘                    ┌──────────────────┐
   │ claim, build,│ ────────── 2. mirror segments ────────► │   Serving tier   │
   │ mirror,      │                                         │ segments and     │
   │ commit       │                                         │ tombstones       │
   └──────────────┘                                         └──────────────────┘
```

*Producers and builders write to storage, and query workers only read from it.
Nothing connects them directly. Query workers list the commit log on the durable tier one
time in each refresh interval, and they read blocks from the serving tier.*

The [architecture](architecture.md) explains each of these key ideas:

   * An **index** is a sequence of **epochs**. An epoch is one complete, immutable version
     of the index. Its **manifest** describes it: a small JSON file that lists every block
     that the epoch uses, plus the statistics and lookup tables that queries need.
   * The manifest of epoch *N* is entry *N* of the **commit log** of the index. To publish
     a new epoch, a builder creates the next-numbered entry with create-if-absent: a write
     that succeeds only if nobody has created that entry yet. That is the only
     coordination primitive in Quarry.
   * An epoch is made of **segments**: self-contained miniature indexes, each with its own
     dictionary, postings, vectors, document store, and permissions. A **base** segment
     holds most documents. Small **delta** segments hold recent changes. **Tombstones**
     hide replaced and deleted documents.
   * All index data is divided into immutable **blocks**. Because blocks never change, any
     copy of a block, in any cache or on either tier, is always valid.

## The read path

A search request holds pre-analyzed query tokens, an optional query vector, the permission
claims of the caller, and query-time options such as the fields to search, boosts,
filters, and the result page. The caller derives the claims from the verified credentials
of the searcher, and Quarry trusts them. The steps below show what a query worker does
with the request. The [query execution](query.md) document specifies the request, the
reader protocol, and the rounds. The [ranking](ranking.md) document specifies retrieval,
collection, and scoring.

   1. **Pick the epoch.** The worker uses the newest epoch that it knows. It lists the
      commit log on the durable tier again at most one time in each refresh interval of
      the index (60 seconds by default). If the manifest of the epoch is not cached, the
      worker fetches it one time, because manifests never change. The query pins that one
      epoch for its full execution, so it never mixes two versions of the index. A request
      can also pin a specific older epoch, for consistent paging, while the log entry of
      that epoch exists.
   2. **Plan without reading (round zero).** The worker compiles the claims of the caller
      into a lookup table. It packs the query vector into a binary signature and an int8
      rescore vector. It computes the term key of every (field variant, token) pair and
      looks up each term key in the term dictionary. It ranks the vector partitions by
      distance from the query. On a warm worker, all of this is in memory.
   3. **Round one.** The worker does all the reads of this round in parallel. It reads
      every short posting list in full, and only the head of each long posting list. It
      reads the visibility data of the segment: the permission index and the permission
      groups that the claims of the caller name, filter columns, tombstones, and the chunk
      map. It reads the binary signatures and row map entries of the nearest vector
      partitions. The worker accumulates impacts into document scores and computes the
      floor θ: the score that a new document must beat to be in the results. It scans the
      probed signatures by Hamming distance and keeps an oversampled set of the nearest.
   4. **Round two.** In parallel, the worker reads only the blocks of long posting lists
      whose stored score ceilings can still lift a document over θ, and the int8 rescore
      rows of the vector candidates. It never fetches data that cannot change the result.
      (The worker uses skipping only where skipping is provably exact. For a segment that
      has more than 4,000 terms in the plan of the query, round one reads every posting
      list of that segment whole instead.)
   5. **Collect.** The collector checks each candidate one time: the candidate must not be
      tombstoned, must pass every filter, and must be visible under the exact permission
      predicate. The collector collapses chunk entries into their parent documents, so the
      results are always distinct documents. The lexical list and the vector list are each
      cut to the depth of the request, and then merged with reciprocal rank fusion. By
      default, the depth is the larger of 100 and the end of the requested page; the
      vector list can keep fewer.
   6. **Round three, only for queries of two or more tokens with phrase rescore on.** The
      worker reads position data for the top candidates in the rescore window. It boosts
      documents whose query tokens appear adjacently in order or, in proximity mode, close
      together in either order.
   7. **Order.** Recency decay adjusts the scores of dated content. The worker then sorts
      the final list with stable tie-breakers. Only after the sort does it put pinned
      results at their fixed ranks.
   8. **Round four.** The worker reads the document-store rows for only the one page that
      it returns. It responds with ranked hits, plus counts of the storage reads that it
      made. Each hit has its absolute rank, its stored fields, and, when the request asks,
      its top chunks for deep links. **Planned, not built:** a
      [query record](observability.md#query-records) that describes the work done.

Every read inside a round is issued in parallel, and a round that has nothing to fetch
costs nothing. A query runs a small, fixed number of dependent rounds against storage (the
bound is in [query execution](query.md#rounds)). A cold worker adds rounds for these
tasks:

   * To list the log.
   * To fetch the manifest.
   * To fetch the metadata of each segment (one object that holds its dictionary index,
     vector directories, and other small structures).
   * To fetch the dictionary blocks.

On a warm worker with everything cached, every read except the vector ranges is a cache
hit, and a query without a vector runs zero storage rounds.

A worker never downloads data in bulk, on the query path or in the background. Workers are
stateless and each worker serves every index, so no worker can rely on a cached index. A
fully cold query reads only what it needs. That bounded, lazy cold path prevents cold
storms.

Every read is idempotent against immutable data, so a failed read is simply retried.
**Planned, not built:** [hedging](query.md#hedged-reads) a slow read: the worker sends a
duplicate and keeps the answer that arrives first.

## The write path

Producers never touch an index, and they never write files into the storage of Quarry
themselves. They call the typed producer library of Quarry. The library validates every
operation and writes the files into the inbox of the index, which is a change folder
beside the index. Builders make new epochs from the committed transactions in that folder.
The [producers](producers.md) and [builder](builder.md) documents specify each step.

   1. **Produce.** A producer runs text analysis and embedding, and opens a transaction on
      the index. It adds upserts, deletes by ID, and deletes by filter, with finished
      tokens and vectors, and then commits the transaction. The library validates each
      operation against the live schema as the producer adds it, so errors reach the
      producer immediately. The library writes the operations into immutable parts as the
      parts fill. Last, `commit()` writes a commit record with create-if-absent. The name
      of the commit record is a KSUID (a time-sortable unique identifier) made at commit
      time. Until the commit record exists, builders ignore the transaction. Every
      operation has a version, and the highest version wins.
   2. **Wake a builder.** A change source tells a builder that the index has a new commit
      record. A change source is an S3 event notification, a file-system watcher, or a
      poller, plus a slow scheduled sweep in every mode. Parts that are being written wake
      nothing. Wake-ups are only hints: a builder always lists the window of commit
      records behind the current watermark. Thus a lost notification delays a build but
      never loses a change, and a duplicate notification wastes at most one invocation.
   3. **Decide what to build.** The builder reads the newest manifest, epoch *N*. It
      chooses a due merge or the pending transactions, in commit order. It builds a
      replace as a rebuild, and other transactions as a delta. If nothing is due or
      pending, it exits.
   4. **Claim.** The builder claims epoch *N* + 1: it creates a claim file with
      create-if-absent. If another builder already works on that epoch, this builder
      exits, so a burst of notifications causes one build. (A host that can run a due
      merge or rebuild waits for a delta in progress instead. Thus a stream of deltas
      cannot prevent the merge or rebuild indefinitely.)
   5. **Build.** For a delta, the builder reads pending commit records in name order and
      takes whole transactions, up to the operation and byte caps of the epoch. A
      transaction always goes wholly into one epoch. The builder reads each part by the
      key that its commit record lists, and verifies the part. It applies each operation
      only if the version of the operation is newer than the stored version of the
      document. Thus a delayed or repeated change can never overwrite newer data. The
      builder finds the old copy of each replaced or deleted document through the document
      ID maps of the segments. It writes a new delta segment over the upserted documents,
      and writes tombstones for the old copies. An invalid transaction is rejected whole,
      quarantined with a report, and its commit record is treated as handled. Thus a bad
      transaction never stalls the index.
   6. **Mirror.** The builder writes every new object to the durable tier first. Then it
      copies the objects that queries read to the serving tier and verifies the checksum
      of each copy.
   7. **Commit.** The builder creates commit-log entry *N* + 1 with create-if-absent. If
      another builder already created that entry, this builder abandons its objects for
      garbage collection and starts again on top of the winner. If not, the new epoch is
      live, and query workers start to use it within one refresh interval. The builder
      then loops while newer commit records remain.

Durability comes from the structure: blocks first, log entry last. A committed transaction
is in a committed epoch, or it is still in the change folder. There is no time in which it
disappears silently. Readers see epoch *N* or epoch *N* + 1, never a mixture.

The same loop handles the rest of the life of an index:

   * **Merges** combine the base and its accumulated deltas into one new base, and they
     remove the tombstoned documents. A merge is the next epoch of the builder, claimed
     and committed like a delta.
   * **Rebuilds** replace every segment at the same time. A producer requests a rebuild
     with a replace: a transaction that replaces every document of the index and,
     optionally, its schema. A replace is how an index is created, how its schema changes,
     and how a deployment reloads the index after an analysis or embedding change.
     Rebuilds are routine operations, not emergencies.
   * **Rollbacks** commit a copy of an earlier retained manifest as the next epoch.
   * **Garbage collection** deletes epochs outside the retention set, objects that no
     retained epoch references, expired commit records and their parts, and the parts of
     abandoned transactions. It deletes them after grace periods that are long enough that
     no query in progress and no running build can still need them
     ([garbage collection](garbage-collection.md)).

## Serving model

Quarry is one library with five entry points:

   * Search one index.
   * Get documents from one index by ID.
   * Build one index.
   * Collect the garbage of one index.
   * Roll an index back to an earlier epoch.

Search and get are a trusted internal API: the program that calls them authenticates its
own callers, and it derives their permission claims and pins itself. No worker owns data,
so there is nothing to balance, pin, or warm manually. The platform routes any request to
any worker, and the first query of a new worker reads only a few more blocks than the
query of a warm worker. The replacement of every worker in the middle of a burst has no
effect, because a replacement is a new worker that makes the same reads. Caches make
workers progressively cheaper, but never different in capability.

The compute platform is a deployment decision, not an architectural commitment.
Pay-per-request functions are good for traffic that comes in bursts and scales to zero.
Containers or always-on instances become cheaper for each unit of compute if traffic
becomes high and steady. In a regional failover, traffic arrives at the workers of another
region. Each region owns an independent copy of the pipeline and storage.

## Run modes

Quarry never talks to a cloud service directly. It reads and writes storage through a
small `BlobStore` interface, and a change-source interface wakes builders. With different
implementations of these interfaces, the same engine runs in three modes
([run modes](run-modes.md)):

| Mode | Storage | What wakes builders | Used for |
| --- | --- | --- | --- |
| Local | Two directories, `durable/` and `serving/` | File-system watcher, plus the sweep | Development and unit tests. **Planned, not built:** [read-budget tests](testing.md#read-budget-tests) in CI |
| Local against remote | Real S3 buckets, restricted to an allow list of development buckets | Poller, plus the sweep | Tests of real S3 semantics from a debugger |
| Remote | S3 Standard and S3 Express One Zone | S3 event notifications, plus the sweep | Production |

The hosts are thin. The local host is the `quarry` command-line tool. The remote hosts are
Lambda functions that storage events and schedules trigger, or that are invoked directly.
Wall-clock latency is validated remotely, from the same region as the buckets.

**Planned, not built:** a guard on performance in local mode. A counting store, which
exists, records every read. With it, tests can then assert read budgets (dependent rounds,
requests, and bytes) for cold and warm queries ([testing](testing.md#read-budget-tests)).

## Planned, not built

These documents keep the design of some features that the code does not have today, so
that the features can be built from the design later. Each such passage has the mark
**Planned, not built:**, and tells what exists today in its place, if anything:

   * **`quarry serve`**, an HTTP development server ([hosts](run-modes.md#hosts)).
   * **Hedged reads** ([query execution](query.md#hedged-reads)).
   * **The re-list and retry** after a block read returns NotFound
     ([reader protocol](query.md#rules)).
   * **The pinned-epoch `head` check and HTTP 410**
     ([pinned epochs](query.md#pinned-epochs)).
   * **`reads.cacheHits` and `timingsMs`** in the search response
     ([response](query.md#response)).
   * **`MetricsSink`** ([storage](storage.md#metricssink)), **query records**
     ([observability](observability.md#query-records)), and **the EMF, print, and JSON
     Lines sinks** ([observability](observability.md#sinks)).
   * **`ChangeSource` as a trait** ([storage](storage.md#changesource)). The wake-ups
     themselves work.
   * **Indexed keyword postings driving candidate generation.** Today
     [keyword matching](ranking.md#keyword-matching) is the only reader of those postings
     ([fast values](formats/fast-values.md#indexed-keywords)).
   * **`dropped` in `Status::Applied`** and in the state object
     ([status](producers.md#status)).
   * **Read-budget tests** ([testing](testing.md#read-budget-tests)), **other tests**
     ([testing](testing.md#planned-tests)), and **the brute-force reference** for
     exactness ([ranking](ranking.md#how-to-test-it)).

## Where to go next

   * [Principles](principles.md), for the rules behind these choices.
   * [Architecture](architecture.md), for the components, tiers, caches, block model, and
     crate layout.
   * The [documentation index](README.md), for every document and a suggested reading
     order.
