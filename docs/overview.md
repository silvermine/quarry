# Overview

Quarry is a search engine that runs without servers. All of an index's data lives as files
in object storage. Short-lived compute processes read only the pieces of those files a
query needs, and cache what they read in memory. When nobody is searching, nothing is
running and the only cost is storage. When a burst of traffic arrives, as many workers as
the platform allows can start at once, because none of them has to load or own any data
before it can answer a query.

This document explains the problem Quarry solves, how its pieces fit together, and what
happens end to end when a query is answered and when a change is published. The details
live in the documents it links to; terms are defined in the [glossary](glossary.md).

## The problem

Every traditional search engine copies its index onto the machines that answer queries,
and then spends enormous effort managing those copies: deciding which machine holds which
shard, routing each query to the right machine, replicating for availability, and
re-copying everything when a machine dies or a new one starts. That model has three costs
that matter for many workloads:

   * **It cannot scale to zero.** A cluster that holds the index has to keep running to
     hold it, so an index that is searched a few times an hour costs as much to keep
     available as one that is searched constantly.
   * **Scaling up is slow and risky.** A new node is useless until its shards are copied
     and warmed. When many nodes start at once, they all hammer the same source at the
     same time: a cold storm.
   * **The cluster is a system to operate.** Shard placement, replica management,
     rebalancing, version upgrades, and failover are ongoing work for whoever runs it.

Quarry removes the problem instead of managing it. The index lives in exactly one place,
object storage, laid out so that answering a query takes only a few quick rounds of small
reads. Compute owns nothing. Any worker can answer any query for any index, a brand-new
worker is useful on its first request, and losing a worker loses nothing.

## Goals

Quarry's design goals, in priority order:

   1. **Scale to zero.** No idle cost beyond storage.
   2. **Near-instant scale-up with no cold storm.** Many workers can start at once, and
      each one's first query reads only the blocks that query needs.
   3. **Warm query latency comparable to a managed search cluster**, on the order of tens
      of milliseconds of engine time.
   4. **Operational simplicity.** No cluster software, no shard management, and no version
      upgrades of a running service.
   5. **Exact per-document access control.** Every candidate is checked against the
      searcher's permissions with the exact rule, never an approximation.
   6. **Freshness in minutes, and rebuilds cheap enough to be routine.**

Every part of the design exists to serve one of these goals. The
[principles](principles.md) state the rules that follow from them.

## What Quarry does

Quarry does three things, which are the whole engine:

   * **Storage.** It defines the file formats of an index and how they are laid out across
     two storage tiers ([architecture](architecture.md), [storage](storage.md), and the
     [format documents](formats/README.md)).
   * **Retrieval.** It finds candidate documents by keyword matching (lexical retrieval
     over posting lists of precomputed BM25 impacts, with block-max skipping) and by
     meaning (vector retrieval over 1-bit signatures in IVF partitions, rescored with int8
     vectors) ([ranking](ranking.md)).
   * **Ranking.** It scores candidates, merges the lexical and vector lists with
     reciprocal rank fusion, boosts phrase matches, enforces per-document permissions,
     folds child entries such as passages into their parent documents, and returns a
     stably ordered page of results ([ranking](ranking.md)).

Quarry is general-purpose. Every corpus-specific choice (fields, ranking parameters,
vector settings, and collapse behavior) is per-index configuration in the
[schema](schema.md), so different teams can run different indexes on the same engine.

Two things are deliberately outside Quarry:

   * **Text analysis.** Tokenization, normalization, and stemming happen before Quarry
     sees any text. Quarry receives finished tokens and treats them as opaque strings.
   * **Embedding.** The vectors used for meaning-based search are produced by whatever
     model a deployment chooses. Quarry stores and searches them; a 1,024-dimension
     float32 vector is a typical example.

Both happen in producers on the write side and in the query caller on the read side. This
keeps the engine free of language-specific and model-specific code, and lets a deployment
change its analysis or its embedding model without changing Quarry.

## How the pieces fit

Quarry has four kinds of participants, connected only through storage:

| Participant | What it is | What it holds |
| --- | --- | --- |
| Producers (outside Quarry) | A deployment's ingest service, or scripts during development, calling Quarry's producer library | Nothing; they commit transactions |
| Builders | Workers that turn committed transactions into new index versions | Nothing after they finish |
| Query workers | Stateless processes that answer searches | Only caches, which are safe to lose |
| Storage | A durable tier and a serving tier: object storage, or two local directories | All index data, immutable, plus transactions' parts and commit records, and the commit log |

A garbage collector also runs on a schedule to delete what no retained index version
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

*Producers and builders only write to storage, query workers only read from it, and
nothing connects them directly. Query workers list the commit log on the durable tier once
per refresh interval and read blocks from the serving tier.*

The key ideas, each explained in the [architecture](architecture.md):

   * An **index** is a sequence of **epochs**. An epoch is one complete, immutable version
     of the index, described by its **manifest**: a small JSON file listing every block
     the epoch uses, plus the statistics and lookup tables queries need.
   * Epoch *N*'s manifest is entry *N* of the index's **commit log**. Publishing a new
     epoch means creating the next-numbered entry with create-if-absent, a write that
     succeeds only if nobody has created that entry yet. That is the only coordination
     primitive in Quarry.
   * An epoch is made of **segments**: self-contained miniature indexes, each with its own
     dictionary, postings, vectors, document store, and permissions. A **base** segment
     holds most documents; small **delta** segments hold recent changes. Replaced and
     deleted documents are hidden with **tombstones**.
   * All index data is cut into immutable **blocks**. Because blocks never change, any
     copy of a block, in any cache or on either tier, is valid forever.

## The read path

A search request carries pre-analyzed query tokens, an optional query vector, the caller's
permission claims, and query-time options such as fields to search, boosts, filters, and
the result page. The caller derives the claims from the searcher's verified credentials;
Quarry trusts them. Here is what a query worker does with it. The
[query execution](query.md) document specifies the request, the reader protocol, and the
rounds, and the [ranking](ranking.md) document specifies retrieval, collection, and
scoring.

   1. **Pick the epoch.** The worker uses the newest epoch it knows about, re-listing the
      commit log on the durable tier at most once per the index's refresh interval (60
      seconds by default). If the epoch's manifest is not cached, it fetches it once;
      manifests never change. The query pins that one epoch for its whole execution, so it
      never mixes two versions of the index. A request may also pin a specific older
      epoch, for consistent paging, while that epoch's log entry exists.
   2. **Plan without reading (round zero).** The worker compiles the caller's claims into
      a lookup table, packs the query vector into a binary signature and an int8 rescore
      vector, computes the term key of every (field variant, token) pair, looks each up in
      the term dictionary, and
      ranks the vector partitions by distance from the query. On a warm worker all of this
      is in memory.
   3. **Round one.** In parallel, it reads every short posting list in full, only the head
      of each long posting list, the segment's visibility data (the permission index and
      the permission groups the caller's claims name, filter columns, tombstones, and the
      child map), and the nearest vector partitions' binary signatures and row map
      entries. It accumulates impacts into document scores and computes the floor θ: the
      score a new document must beat to make the results. It scans the probed signatures
      by Hamming distance and keeps an oversampled set of the nearest.
   4. **Round two.** In parallel, it reads only the blocks of long posting lists whose
      stored score ceilings can still lift a document over θ, and the int8 rescore rows of
      the vector candidates. Everything that cannot change the result is never fetched.
      (Skipping is used only where it is provably exact: a segment with more than 4,000
      terms in the query's plan has every one of its posting lists read whole in round
      one instead.)
   5. **Collect.** The collector checks each candidate once: not tombstoned, passing every
      filter, and visible under the exact permission predicate. It folds child entries
      into their parent documents, so the results are always distinct documents. The
      lexical and vector lists are each cut to the request's depth (by default the larger
      of 100 and the end of the requested page; the vector list can keep fewer) and
      merged with reciprocal rank fusion.
   6. **Round three, only for queries of two or more tokens with phrase rescore on.** It
      reads position data for the top candidates in the rescore window and boosts
      documents whose query tokens appear adjacently in order or, in proximity mode, close
      together in either order.
   7. **Order.** Recency decay adjusts the scores of dated content, the worker sorts the
      final list with stable tie-breakers, and only then places pinned results at their
      fixed ranks.
   8. **Round four.** It reads the document-store rows for just the one page being
      returned, and responds with ranked hits, each carrying its absolute rank, its best
      child for deep-linking, and its stored fields, plus counts of the storage reads it
      made. **Planned, not built:** a [query record](observability.md#query-records)
      describing the work done.

Every arrow inside a round is issued in parallel, and a round with nothing to fetch costs
nothing. A query runs a small, fixed number of dependent rounds against storage (the
bound is in [query execution](query.md#rounds)), and a cold worker adds rounds to list
the log, fetch the manifest, fetch each segment's metadata (one object holding its
dictionary index, vector directories, and other small structures), and fetch the
dictionary blocks. On a warm worker with everything cached, every read except the vector
ranges is a cache hit, and a query without a vector runs zero storage rounds. A worker
never downloads anything wholesale, on the query path or in the background: workers are
stateless and each one serves every index, so none can count on an index being cached, and
a totally cold query reads only what it needs. That bounded, lazy cold path is what
prevents cold storms.

Because every read is idempotent against immutable data, failed reads are simply retried.
**Planned, not built:** [hedging](query.md#hedged-reads) a slow read by sending a
duplicate and keeping whichever answers first.

## The write path

Producers never touch an index, and never write files into Quarry's storage themselves.
They call Quarry's typed producer library, which validates every operation and writes the
files into the index's inbox, a change folder beside the index, and builders turn the
committed transactions there into new epochs. The [producers](producers.md) and
[builder](builder.md) documents specify each step.

   1. **Produce.** A producer runs text analysis and embedding, opens a transaction on the
      index, adds upserts, deletes by ID, and deletes by filter carrying finished tokens
      and vectors, and commits it. The library validates each operation against the live
      schema as it is added, so errors reach the producer at once, and writes the
      operations into immutable parts as they fill. `commit()` writes a commit record
      last, with create-if-absent, named with a KSUID (a time-sortable unique identifier)
      minted at commit time; until it exists, builders ignore the transaction. Every
      operation carries a version, and the highest version wins.
   2. **Wake a builder.** A change source (an S3 event notification, a file-system
      watcher, or a poller, plus a slow scheduled sweep in every mode) tells a builder
      that the index has a new commit record; parts being written wake nothing.
      Wake-ups are only hints: a builder always lists the window of commit records behind
      the current watermark, so a lost notification delays a build but never loses a
      change, and a duplicate wastes at most one invocation.
   3. **Decide what to build.** The builder reads the newest manifest, epoch *N*, and
      chooses a due merge or the pending transactions, in commit order: a replace is
      built as a rebuild, and other transactions as a delta. If nothing is due or
      pending, it exits.
   4. **Claim.** It claims epoch *N* + 1 by creating a claim file with create-if-absent.
      If another builder is already working on that epoch, it exits, so a burst of
      notifications produces one build. (A host that can run a due merge or rebuild waits
      for a delta in progress instead, so a stream of deltas cannot starve it.)
   5. **Build.** For a delta, it reads pending commit records in name order and takes
      whole transactions, up to the epoch's operation and byte caps; a transaction always
      lands wholly in one epoch. It reads each part by the key its commit record lists,
      verifies it, and applies each operation only if its version is newer than the
      document's stored version, so a delayed or repeated change can never overwrite
      newer data. It finds the old copy of each replaced or deleted document through the
      segments' document ID maps, writes a new delta segment over the upserted documents,
      and writes tombstones for the old copies. An invalid transaction is rejected whole,
      quarantined with a report, and treated as applied, so a bad transaction never stalls
      the index.
   6. **Mirror.** It writes every new object to the durable tier first, then copies the
      objects queries read to the serving tier and verifies each copy's checksum.
   7. **Commit.** It creates commit-log entry *N* + 1 with create-if-absent. If another
      builder already created it, this builder abandons its objects for garbage collection
      and starts over on top of the winner. Otherwise the new epoch is live, and query
      workers pick it up within one refresh interval. The builder then loops while newer
      commit records remain.

Durability is structural: blocks first, log entry last. A committed transaction is either
in a committed epoch or still in the change folder; there is no window in which it
silently vanishes. Readers see epoch *N* or epoch *N* + 1, never a mixture.

The same loop handles the rest of an index's life:

   * **Merges** consolidate the base and its accumulated deltas into one fresh base, with
     tombstoned documents actually removed. A merge is just the builder's next epoch,
     claimed and committed like a delta.
   * **Rebuilds** replace every segment at once. A producer requests one with a replace:
     a transaction that replaces every document of the index and, optionally, its schema.
     Replaces are how an index is created, how its schema changes, and how a deployment
     reloads it after an analysis or embedding change. Rebuilds are routine operations,
     not emergencies.
   * **Rollbacks** commit a copy of an earlier retained manifest as the next epoch.
   * **Garbage collection** deletes epochs outside the retention set, objects no retained
     epoch references, expired commit records and their parts, and the parts of abandoned
     transactions, after grace periods long enough that no in-flight query or running
     build can still need them ([garbage collection](garbage-collection.md)).

## Serving model

Quarry ships as one library with five entry points: search one index, get documents from
one index by ID, build one index, collect one index's garbage, and roll an index back to
an earlier epoch. Search and get are a trusted internal API: the program that calls them
authenticates its own callers and derives their permission claims and pins itself.
Because no worker owns data, there is nothing to balance, pin, or warm by hand: the
platform routes any request to any worker, and a new worker's first query only reads a
few more blocks than a warm one's. Replacing every worker in the middle of a burst is a
non-event, because a replacement is just a new worker making the same reads. Caches make
workers progressively cheaper but never different in capability.

The compute platform is a deployment decision, not an architectural commitment.
Pay-per-request functions fit spiky, scale-to-zero traffic; containers or always-on
instances become cheaper per unit of compute if traffic turns high and steady. Regional
failover is traffic arriving at another region's workers, each region owning an
independent copy of the pipeline and storage.

## Run modes

Quarry never talks to a cloud service directly. It reads and writes storage through a
small `BlobStore` interface, and builders are woken through a change-source interface.
Swapping the implementations runs the same engine three ways ([run modes](run-modes.md)):

| Mode | Storage | What wakes builders | Used for |
| --- | --- | --- | --- |
| Local | Two directories, `durable/` and `serving/` | File-system watcher, plus the sweep | Development and unit tests. **Planned, not built:** [read-budget tests](testing.md#read-budget-tests) in CI |
| Local against remote | Real S3 buckets, restricted to an allow list of development buckets | Poller, plus the sweep | Exercising real S3 semantics from a debugger |
| Remote | S3 Standard and S3 Express One Zone | S3 event notifications, plus the sweep | Production |

The hosts are thin: the `quarry` command-line tool locally, and Lambda functions triggered
by storage events and schedules, or invoked directly, remotely. Wall-clock latency is
validated remotely, from the same region as the buckets.

**Planned, not built:** guarding performance in local mode, where a counting store records
every read, so tests can assert read budgets (dependent rounds, requests, and bytes) for
cold and warm queries ([testing](testing.md#read-budget-tests)).

## Planned, not built

These documents keep the design of some features the code lacks today, so they can be
built from it later. Each passage is marked **Planned, not built:**, and says what exists
today in its place, if anything:

   * **`quarry serve`**, an HTTP development server ([hosts](run-modes.md#hosts)).
   * **A Lambda garbage-collection host** ([hosts](run-modes.md#hosts)).
   * **Hedged reads** ([query execution](query.md#hedged-reads)).
   * **The re-list and retry** after a block read returns NotFound ([reader
     protocol](query.md#rules)).
   * **The pinned-epoch `head` check and HTTP 410** ([pinned
     epochs](query.md#pinned-epochs)).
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
