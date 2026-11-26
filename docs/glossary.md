# Glossary

Every term used across the Quarry documents, in alphabetical order. Terms that are also
field names, file names, or setting names are written in code style. "See" links to the
document that specifies the term.

Three words have more than one meaning in Quarry, and the documents always qualify them:
a **claim** is either a builder's reservation of an epoch or a searcher's permission
label, a **commit** either publishes an epoch or makes a producer's transaction visible,
and a **merge** is either segment compaction or (as **fusion**) rank fusion. Each is
listed under each meaning. A **term** is a (field variant, token) pair, except in
ranking's plan, where it is that pair in one segment; its entry gives both senses.

| Term | Meaning | See |
| --- | --- | --- |
| Absolute rank | A hit's rank counting `from`, so callers can merge result lists from several indexes by rank | [Ranking](ranking.md) |
| Advance epoch | An epoch of kind `advance`, which changes no segments or tombstones. It moves the watermark past commit records whose transactions were all stale, rejected, deletes of unknown documents, or settings-only, writing a new delete-versions file if it recorded any deletes | [Builder](builder.md#epoch-kinds) |
| Analysis | Turning raw text into normalized tokens (tokenization, normalization, stemming). It happens outside Quarry, in producers and the query caller | [Producers](producers.md) |
| Analysis fingerprint | An opaque value, per field variant, that identifies the analysis a producer used. The builder counts fingerprints in commit records that differ from the manifest's; only a replace changes the manifest's | [Producers](producers.md#the-commit-record) |
| Anchor | A child's deep-link target, such as `#p12`, stored in the document store and returned with the best child | [Document store](formats/document-store.md) |
| Access entry | One place of a document, with its own audiences and its own values for the entry fields. A document is eligible when one entry passes the claims and the entry filters together | [Permissions](formats/permissions.md#access-entries) |
| `anyOf` | An attribute kind: the audience lists a set of strings, and a claim satisfies it when its value is one of them | [Permissions](formats/permissions.md) |
| Approximate nearest neighbor (ANN) | Finding the stored vectors closest to a query vector approximately, but much faster than an exact scan | [Vectors](formats/vectors.md) |
| Attribute | A named qualifier on an audience or claim, such as a region, declared in the schema with an ID from 0 to 15 and a kind, `exact` or `anyOf` | [Permissions](formats/permissions.md) |
| Attribute mask | The `u16` bitmap in an audience record whose bit *i* is set when attribute ID *i* is present | [Permissions](formats/permissions.md) |
| Attribute-based access control (ABAC) | Permissions expressed as typed values plus qualifying attributes, rather than flat role names | [Permissions](formats/permissions.md) |
| Audience | A document-side permission label: a type, an optional value, and attributes. A document is visible when at least one of the searcher's claims satisfies at least one of its audiences | [Permissions](formats/permissions.md) |
| Audience group | The distinct audiences of one segment that share a type and value (or name no value), each with a Roaring bitmap of the documents that carry it, stored in `aud/groups.bin` (`BSPG`); a query reads only the groups its claims name | [Permissions](formats/permissions.md#groups-bspg) |
| Availability Zone (AZ) | One isolated data-center cluster within a cloud region | [Architecture](architecture.md) |
| Back-pressure | A host that cannot run merges refuses to build a delta once the epoch has 2 × `mergeDeltaCount` or more delta segments, reporting outcome `backPressure`, so deltas cannot pile up while no merge runs; freshness degrades until a merge-capable host merges | [Builder](builder.md#the-builder-loop) |
| Backlog | The number of pending commit records and the age of the oldest, reported by garbage collection | [Observability](observability.md) |
| `backPressure` | The build-record outcome of a host that refused a delta under back-pressure | [Observability](observability.md#build-records) |
| Base segment | The segment that holds most of an index's documents, written by a rebuild or merge. An epoch normally has one; a rebuild or merge writes several only when one would hold a vector matrix over 4 GB | [Builder](builder.md#the-builder-loop) |
| Batch halving | After `mergeFailureLimit` failed attempts at one delta epoch, the next attempt takes half the previous batch's transactions (`maxTransactions` and `first` in its claim), down to one transaction, never splitting a transaction; a single transaction that fails that often is rejected with reason `build failure` | [Builder](builder.md#the-builder-loop) |
| Begin time | The time a transaction began, in milliseconds since the Unix epoch, and the default version of its operations; its begin KSUID, minted at the same moment, names its parts folder | [Producers](producers.md#versions) |
| Below floor | The state of a query with no word match and no document at any similarity floor; `fusion.belowFloor` chooses between returning nothing and the nearest documents | [Ranking](ranking.md#similarity-scoring) |
| Best child | The child entry behind a document's better-ranked list entry, returned with the hit for deep-linking | [Ranking](ranking.md) |
| Best Match 25 (BM25) | The standard keyword relevance formula combining term frequency saturation, inverse document frequency, and document-length normalization, with constants `k1` and `b` | [Lexical](formats/lexical.md) |
| `BlobStore` | The storage interface the core depends on, with five operations: `get` (whole or a byte range), `head` (metadata lookup), `put_if_absent` (create-if-absent), `list` (ordered and paged on the durable tier; complete but unordered on the serving tier), and `delete` | [Storage](storage.md#blobstore) |
| Block | An immutable chunk of index bytes, stored as its own object or as a byte range inside one, and fetched by one read. In a posting list, a run of up to 128 postings behind the skip table | [Architecture](architecture.md) |
| Block-max | Stored per-block score ceilings (the maximum impact in each posting block) that let a query skip blocks that cannot change the result | [Ranking](ranking.md) |
| Blocked list | A posting list of more than 128 postings, split into blocks of 128 behind a skip table so each block is independently fetchable | [Lexical](formats/lexical.md) |
| Breadth bonus | An optional, bounded bonus for a document with several matching children: `perExtraChild` per extra child, capped at `cap`. When `cap` is greater than 0, queries do no skipping (see exhaustive scoring) | [Ranking](ranking.md#document-and-child-scores) |
| Build limit | How long after claiming a builder may commit: `maxDeltaSeconds` for delta, advance, and rollback epochs, and `maxMergeSeconds` for merges and rebuilds. It sets the builder's deadline and, plus 300 seconds, its claim's lease | [Builder](builder.md#claims) |
| Build record | The structured record a build returns for each epoch it committed or attempted | [Observability](observability.md) |
| Builder | The worker that claims the next epoch, builds it from committed transactions or existing segments, mirrors it, and commits it | [Builder](builder.md) |
| Builder loop | The numbered procedure one build invocation runs for one index, repeating until nothing is due or pending | [Builder](builder.md) |
| Candidate | A document or child that a retriever has found and the collector is considering | [Ranking](ranking.md) |
| Capability check | Step 4 of the builder loop: a host declares which kinds of epoch it can run and how much time it has left, and never claims a kind it cannot finish within that kind's build limit; it builds a delta instead, or exits | [Builder](builder.md#the-builder-loop) |
| Centroid | The representative binary signature of a vector partition, computed by majority vote over its members | [Vectors](formats/vectors.md) |
| Change source | What wakes a builder for an index: S3 event notifications, a file-system watcher, a poller, or the scheduled sweep. Wake-ups are only hints | [Run modes](run-modes.md) |
| Checksum | Every object's full-object CRC64NVME, recorded in the manifest as base64 of the big-endian 8-byte value and verified on reads and mirroring | [Format conventions](formats/README.md) |
| Child | One entry of a child-unit field, such as a passage, with a `key` unique within its document and an optional `anchor` | [Schema](schema.md) |
| Child index | A child's position within its document's `children`: its child ordinal minus the document's first child ordinal | [Format conventions](formats/README.md) |
| Child map | The per-segment file (`BSCM`) of each document's child count, about one byte per document, from which a reader rebuilds first-child ordinals to map child ordinals to documents | [Format conventions](formats/README.md#the-child-map-bscm) |
| Child ordinal | A child's dense per-segment number, contiguous by document | [Format conventions](formats/README.md) |
| Child unit | A field with `unit: child`, holding one value per child; its postings and vectors are per child and collapse to documents in the collector | [Schema](schema.md) |
| Claim (builder) | A file `claims/{epoch}-{attempt}.json`, created with create-if-absent, that reserves the right to build one epoch for the length of its lease. It avoids duplicate work; it does not make commits safe | [Builder](builder.md#claims) |
| Claim (permission) | A searcher-side permission label (type, value, and attributes) that the caller derives from verified credentials and sends with the query | [Permissions](formats/permissions.md) |
| Claim compilation | Translating the caller's claims through a segment's string table into hash maps keyed by (type ID, value ID) and by type ID, once per query | [Permissions](formats/permissions.md) |
| Coalescing | Merging nearby byte ranges of one object into one larger read, because an extra request costs more than a few hundred extra kilobytes | [Query](query.md#the-cold-path) |
| Cold worker | A query worker with nothing cached for an index, typically just started; it runs extra rounds to find the epoch and its directories ([the bound](query.md#rounds)) and never downloads anything wholesale, on the query path or in the background; it reads only what the query needs | [Query](query.md#the-cold-path) |
| Collapse | Folding child entries into their parent document during collection, so results are always distinct documents | [Ranking](ranking.md) |
| Collapse key | The schema setting that names what children fold into, with its aggregation (`max`) and breadth bonus | [Schema](schema.md) |
| Collection record | The structured record a garbage collection returns | [Observability](observability.md) |
| Collector | The document-keyed top-*k* structure every candidate passes through: it checks eligibility, collapses children, tracks the floor, and ranks | [Ranking](ranking.md) |
| Commit (epoch) | Creating commit-log entry *N* + 1 with create-if-absent; the only way to publish an epoch | [Builder](builder.md) |
| Commit (transaction) | Writing a transaction's commit record, which makes the transaction visible to builders; dropping a transaction without committing abandons it | [Producers](producers.md#transactions) |
| Commit ID | The KSUID that `commit()` mints for a transaction and returns: the commit record's name, the key of its quarantine reports, and what `status` takes | [Producers](producers.md#the-commit-record) |
| Commit log | An index's numbered manifest files, `indexes/{indexId}/log/{epoch}.json`; the newest entry is the live epoch | [Builder](builder.md) |
| Commit record | The object `changes/{indexId}/commits/{commitKsuid}.json`, written once and last by `commit()`, that makes a transaction visible to builders. It lists every part with its length, checksum, and operation count, and carries the transaction's kind, version, schema hash or schema, filter deletes, settings, synonym selection, and analysis fingerprints. Only commit records wake builders | [Producers](producers.md#the-commit-record) |
| Common words | For a pair variant, the source variant's tokens that appear in more than `commonShare` of a segment's units, at most `maxCommonWords` of them. Each base segment chooses its own, deltas reuse their base's, and each segment records its list in `pairWords` | [Ranking](ranking.md#pair-terms) |
| Compaction | See merge (segment compaction) | [Builder](builder.md) |
| `continuation` | The opaque token an unordered store, such as the serving tier, returns with a truncated listing page; the caller passes it back to get the next page | [Storage](storage.md#blobstore) |
| Counting store | A `BlobStore` wrapper that records every call with its key, range, bytes, and query round, for read-budget tests | [Testing](testing.md) |
| Create with confirmation | The helper every engine write uses: on `exists`, compare the stored checksum with the body's, and treat a match as this writer's own create | [Storage](storage.md) |
| Create-if-absent | A write that succeeds only if the target does not exist yet; Quarry's only coordination primitive | [Storage](storage.md) |
| `createdAt` | A manifest's ISO 8601 UTC timestamp, to whole seconds, from the committing builder's clock. It sets the age recency measures; no safety rule uses it | [Manifest](formats/manifest.md#top-level) |
| Deadline | The point, one build limit after its claim's storage last-modified time, by which a builder must commit. Every retry stops at it, and the builder checks it before every serving-tier copy and before the commit. The producer library has its own commit deadline (see producer guarantee) | [Builder](builder.md#claims) |
| `defaultVisibility` | What a document with no audiences gets: `public` or `none` | [Permissions](formats/permissions.md) |
| Delete | A transaction operation that removes one document by ID; applied, it tombstones the old ordinal and records the delete's version. See also filter delete | [Producers](producers.md#operations) |
| `delete_where` | The transaction call that adds a filter delete | [Producers](producers.md#filter-deletes) |
| Delete versions | The file `deletes/{ksuid}.bin` (`BSDV`) that remembers recent deletes and their versions, so a delayed older upsert cannot resurrect a deleted document | [Document store](formats/document-store.md) |
| Delta segment | A small, self-contained segment over recently changed documents | [Builder](builder.md) |
| Dependent round | One sequential wait on storage during a query, inside which all reads are parallel. How many a query may run is in [query execution](query.md#rounds) | [Query](query.md) |
| `depth` | How many documents each retrieval list keeps: the request's `depth`, by default max(100, `from` + `k`), within the bounds of [Request](query.md#request), and echoed in the response. It sets θ's rank, and the vector list's depth unless `vectorDepth` lowers it; pages are stable only for one epoch, the same knobs, and the same depths | [Query](query.md#depth) |
| Dictionary index | The per-segment file `dict/index.bin` (`BSDX`) of each dictionary block's first and last term keys and byte range in `dict/blocks.bin`, so a lookup reads one small block; bundled into a delta segment's metadata, and its own object in a base segment | [Lexical](formats/lexical.md#dictionary-index-bsdx) |
| Directory bucket | The S3 bucket type of S3 Express One Zone, used for the serving tier: single-digit-millisecond reads in one Availability Zone, but no key-ordered listing, which is why no protocol lists the serving tier | [Storage](storage.md#s3-adapter) |
| Disk cache | An optional wrapper around the serving tier (`DiskCache`) that keeps small immutable reads as local files, such as on a function host's ephemeral storage; it keeps a read the second time it is seen, copies after the read returns, and evicts by least-recent use | [Query](query.md#the-disk-cache) |
| Document | The unit Quarry returns as a result, identified by its `id` | [Producers](producers.md) |
| Document frequency (DF) | How many units contain a given term | [Lexical](formats/lexical.md) |
| Document ID map | The per-segment table (`BSIM`) from ID hash to version and ordinal, used to find what an update or delete replaces and the document's stored version | [Document store](formats/document-store.md) |
| Document store | Per-segment gzip JSON row groups holding each document's stored fields and children, concatenated in `doc/rows.bin` and read by range only for the page returned | [Document store](formats/document-store.md) |
| Document unit | A field with `unit: document`, holding one value per document | [Schema](schema.md) |
| Durable tier | The storage that holds everything and is the master copy: S3 Standard, or the local `durable/` directory | [Architecture](architecture.md) |
| Eligible | Not tombstoned, passing every filter, and visible under the permission predicate; checked once per document before collection | [Ranking](ranking.md) |
| Embedded Metric Format (EMF) | A CloudWatch log-line format that carries both metrics and the full record. **Planned, not built:** the remote metrics sink that writes each record as one such line | [Observability](observability.md#sinks) |
| Embedding | A model-produced numeric vector representing a text's meaning. It is computed outside Quarry | [Vectors](formats/vectors.md) |
| Engine posting space | A field variant the engine writes itself, `{field}.kw` (indexed keywords). Its postings store impact 1, take no part in `impactScale`, and are never scored. [Keyword matching](ranking.md#keyword-matching) reads them. **Planned, not built:** a query that reads them as filters | [Lexical](formats/lexical.md#impacts) |
| Entry field | A keyword field that the schema's permission field names in `entryFields`, and that only access entries hold | [Permissions](formats/permissions.md#access-entries) |
| Epoch | One complete, immutable, numbered version of an index; epoch *N*'s manifest is commit-log entry *N* | [Builder](builder.md) |
| Essential term | A query term whose cumulative score bound P_g[*i*], summed over its own segment's terms only, is not safely below the floor θ, so it can lift a new document of that segment into the results; its blocks are fetched unless their own bounds are safely below θ | [Ranking](ranking.md#rounds-1-and-2) |
| Exact words first | The `match` mode `exactWordsFirst`: documents holding every exact token lead the word list only, and vector bonuses then merge with it | [Ranking](ranking.md#exact-words-first) |
| `exact` | An attribute kind: the claim's value must equal the audience's single string | [Permissions](formats/permissions.md) |
| Exhaustive scoring | Lexical retrieval with no term skipping, block pruning, or candidate dropping: every planned posting list of a segment is read whole in round 1 and every one of its postings is scored. Used for a segment with more than 4,000 terms in the plan; the query's other segments still skip | [Ranking](ranking.md#rounds-1-and-2) |
| Failed claim | A builder claim for whose epoch a later attempt exists, or whose epoch's log entry or gc marker names a different builder; any other claim may belong to a builder about to commit, so it never counts. Failed claims of the last 24 hours drive merge suspension, batch halving, and rebuild rejection, each limited by `mergeFailureLimit` | [Builder](builder.md#failed-claims) |
| Facet | A count of a query's candidates by the values of one fast field, returned beside the hits | [Query execution](query.md#facets) |
| Fast value | A per-document `date`, `number`, or `keyword` value stored in a fast-value column (`BSFV`) for filters, facets, sorts, recency, and tie-breaks | [Fast values](formats/fast-values.md) |
| Field collapse | Keeping one result per value of a fast keyword field, the best of each group; distinct from collapsing children into documents | [Query execution](query.md#collapse) |
| Field match | A bonus for a document whose whole field closely matches the query as a set of distinct words, tolerating a word missing or wrong | [Ranking](ranking.md#field-matching) |
| Field | A named part of a document, declared in the schema with a kind: `text`, `keyword`, `date`, `number`, `vector`, or `permission` | [Schema](schema.md) |
| Field variant | An alternate token form of a text field, such as `title.exact` and `title.loose`, indexed as its own posting space with its own default weight | [Schema](schema.md) |
| File header | The 16-byte header every binary object begins with: magic, format version, flags, record count, and a reserved word | [Format conventions](formats/README.md) |
| Filter | A query-time condition on a fast value, applied before a candidate enters the collector | [Ranking](ranking.md) |
| Filter delete | A delete of every document matching `anyOf` filters on `fast` keyword fields, combined with AND, whose version is less than the filter delete's; the builder remembers it, so a later-applied upsert of a matching document with a lower version cannot bring it back. Added with `delete_where` | [Producers](producers.md#filter-deletes) |
| Fixed clock | A `Clock` that returns set times, used with seeded random sources to make builds byte-reproducible | [Testing](testing.md) |
| Floor (θ) | The depth-th best score among documents that can actually be returned; a block, term, or candidate whose bound is safely below it is skipped. Not to be confused with the recency floor | [Ranking](ranking.md#definitions) |
| Fusion | Rank fusion: merging the lexical and vector lists by rank with reciprocal rank fusion | [Ranking](ranking.md) |
| `futureDated` | The state object's list of future-dated commit records seen so far that are in-window for the epoch: records whose name is more than `skewToleranceSeconds` ahead of their own storage last-modified time. Their transactions are rejected, and they never become the watermark and are never pending again | [Builder](builder.md#the-rules) |
| Garbage collection | The scheduled job that removes epochs outside the retention set, unreferenced objects (including, once a day, stray serving-tier copies), old claims, markers, and reports, abandoned transactions' parts, and expired transactions | [Garbage collection](garbage-collection.md) |
| Gc marker | A file `gc/{epoch}-{ksuid}.json`, written fresh by every collection run that deletes an epoch's log entry, before the delete. It lists every object the epoch referenced, the epoch's committing `builder`, and its effective settings; the grace period runs from the newest marker for that epoch. Markers are deleted after a day | [Garbage collection](garbage-collection.md#step-2-log-entries) |
| Get | `get(index, ids, epoch, claims)`: returns, for each ID that exists in the epoch, is not tombstoned, and is visible to the claims, its stored fields and its version, omitting the rest. Like search, it is part of the trusted internal library API | [Query](query.md) |
| Grace period | How long a gc marker protects the objects it lists, measured from the newest marker for the epoch: `maxMergeSeconds` + `refreshSeconds` + 960 seconds | [Garbage collection](garbage-collection.md#step-3-data-objects) |
| Hamming distance | The number of bit positions in which two bit strings differ, computed as XOR then popcount | [Vectors](formats/vectors.md) |
| Head | The start of a blocked posting list: the posting count, block count, and skip table, small enough to fetch alone | [Lexical](formats/lexical.md) |
| Hedged request | **Planned, not built:** a duplicate read sent when the first is slow, keeping whichever answers first; safe because every read is idempotent | [Query](query.md) |
| Host | A thin wrapper that runs a core entry point: the `quarry` command-line tool locally, Lambda functions remotely | [Run modes](run-modes.md) |
| Hot index | One of the `hot_count` indexes a worker has queried most, by its `IndexHeat`: a count of queries whose weight halves every 10 minutes; only hot indexes' objects are kept in the in-process cache | [Query](query.md#sharing-one-worker-across-many-indexes) |
| ID hash | The first eight bytes of the MD5 digest of a document's UTF-8 ID, read big-endian, used to sort the document ID map and delete versions | [Document store](formats/document-store.md) |
| Impact | A posting's entire precomputed BM25 contribution for one (term, unit, field variant), quantized to one byte from 1 to 255 | [Lexical](formats/lexical.md) |
| `impactScale` | A segment's factor for quantizing scores to impacts: 255 divided by the largest score among its text-field postings, or 1 when it has none. A posting contributes (weight × impact) / impactScale | [Lexical](formats/lexical.md#impacts) |
| In-window | A commit record *c* is in-window for manifest *m* when ts(*c*) ≥ W(*m*); see window | [Builder](builder.md#the-window) |
| Index | One searchable collection with its own schema, settings, commit log, and segments, named by an index identifier matching `[a-z0-9-]{1,64}` | [Storage](storage.md) |
| Index-wide ordinal | A document's segment `ordBase` plus its segment-local ordinal | [Format conventions](formats/README.md) |
| int8 rescore vector | The leading `rescoreDims` components of a vector (stored in the manifest as `i8Dims`), normalized over those components and stored as signed bytes from −127 to 127 (`BSVQ`), used to order vector candidates | [Vectors](formats/vectors.md#int8-rescore-matrix-bsvq) |
| Inverse document frequency (IDF) | A weight that makes rare terms count more | [Lexical](formats/lexical.md) |
| Inverted file index (IVF) | Partitioning vectors into centroid-led groups and scanning only the groups nearest the query | [Vectors](formats/vectors.md) |
| `k` | The number of results a request returns; `from + k` may not exceed 1,000 | [Query](query.md) |
| k-means | Clustering by repeatedly assigning items to their nearest centroid and recomputing centroids; Quarry runs it in Hamming space | [Vectors](formats/vectors.md) |
| k-nearest neighbors (k-NN) | Finding the *k* stored vectors closest to a query vector | [Vectors](formats/vectors.md) |
| Keyword field | A field of exact string values, stored as a fast-value column and, when `indexed`, as postings under `{field}.kw` | [Schema](schema.md) |
| Keyword match | A bonus for a document holding one of a keyword field's exact values, read from its indexed postings | [Ranking](ranking.md#keyword-matching) |
| KSUID | A time-sortable unique identifier: a 4-byte count of seconds since 2014-05-13T16:53:20Z and 16 random bytes, written as 27 base62 characters. Names transactions' parts folders and commit records, segments, and builder-written files | [Format conventions](formats/README.md) |
| Lag window | See window. `lagSeconds` (default 300) is how far the window reaches behind the watermark, before the extra `skewToleranceSeconds` | [Builder](builder.md#the-window) |
| Late commit record | A commit record whose upload started more than `lagSeconds` − `skewToleranceSeconds` after its name's time, past the producer library's deadline, so a builder may have skipped it. Garbage collection reports it, best effort, so the producer can write the changes again; a record that started on time and finished late is not caught | [Garbage collection](garbage-collection.md#step-5-commit-records-and-their-parts) |
| `lastRebuild` | The rebuild an epoch's base descends from, recorded in its state object | [Manifest](formats/manifest.md#the-state-object) |
| Latency store | A `BlobStore` wrapper that adds per-tier delays, so local wall time approximates the remote shape | [Testing](testing.md) |
| Lease | How long a builder claim holds its epoch: the claim kind's build limit plus 300 seconds, measured as the claimant's clock minus the claim's storage last-modified time. Another builder may take over only after it ends | [Builder](builder.md#claims) |
| Least recently used (LRU) | A cache eviction policy that discards the longest-unused item first | [Architecture](architecture.md) |
| Lexical best child | The child with the largest child-level score c(*x*), ties to the lower child ordinal, when any child has c(*x*) > 0 | [Ranking](ranking.md#document-and-child-scores) |
| Live epoch | The epoch of the newest commit-log entry | [Builder](builder.md) |
| Local replica | An optional wrapper around the serving tier (`ReplicaStore`) that keeps whole copies of chosen objects, such as vector matrices, on local disk; it copies in the background after a first read (with query counts, only for indexes queried often enough), and answers reads from a copy only once it is whole | [Query](query.md#the-local-replica) |
| Log-structured merge (LSM) | The write pattern of immutable layers plus background compaction | [Architecture](architecture.md) |
| Magic | The four ASCII bytes at the start of every binary object that name its file type, such as `BSDI` | [Format conventions](formats/README.md) |
| Manifest | The JSON file describing one epoch: its schema, settings, statistics, segments, tombstones, object checksums, and the key of its state object. Epoch *N*'s manifest is commit-log entry *N* | [Manifest](formats/manifest.md) |
| MaxScore | The query-processing technique that splits each segment's terms into essential and non-essential by cumulative score bound, reading non-essential terms only for documents already found | [Ranking](ranking.md) |
| `maxTransactionSeconds` | The index setting (default 86,400; 600 to 604,800) for how long a transaction may stay open: a commit record committed more than this long after its begin time is rejected, and garbage collection deletes an unreferenced parts folder once its begin time is older than this plus `orphanSeconds` | [Producers](producers.md#open-transactions) |
| Merge (segment compaction) | An epoch that combines the base and its deltas into one new base, dropping tombstoned documents and recomputing vector partitions. Not rank fusion | [Builder](builder.md) |
| Merge suspension | When `mergeFailureLimit` or more merge claims have failed within 24 hours, no merge is attempted until they age out or an operator runs one; deltas proceed, and build records report the stuck merge | [Builder](builder.md#the-builder-loop) |
| Merge trigger | A condition that makes the next epoch a merge: more deltas than `mergeDeltaCount`, delta bytes over `mergeDeltaBytesRatio` of base bytes, or tombstoned documents over `mergeTombstoneRatio` | [Builder](builder.md#the-builder-loop) |
| Metrics sink | **Planned, not built:** the interface that receives query, build, and collection records; the host decides where they go | [Observability](observability.md) |
| Mirror | Copying a new epoch's objects that queries read (segment objects other than source rows, and the serving-tier [objects outside segments](formats/manifest.md#objects-outside-segments)) from the durable tier to the serving tier and verifying each checksum, before commit | [Builder](builder.md) |
| `next_start_after` | The key a truncated, ordered listing page returns for continuing: the last entry's key, or, when the page ends on a rolled-up prefix, that prefix with its trailing delimiter replaced by the next byte value (for `/`, `0`). The caller passes it as the next `start_after` | [Storage](storage.md#blobstore) |
| Non-essential term | A query term whose cumulative score bound, summed over its own segment's terms only, is safely below the floor θ; it can only add to documents already found | [Ranking](ranking.md#rounds-1-and-2) |
| Operation | One line of a part: an upsert or a delete, each with an `id` and an explicit `version` | [Producers](producers.md#operations) |
| `ordBase` | The offset the manifest assigns a segment so its local ordinals become index-wide ordinals | [Manifest](formats/manifest.md) |
| Ordinal | A document's dense number within a segment, from 0 in build order | [Format conventions](formats/README.md) |
| Orphan | An object no remaining log entry references, such as one a losing builder abandoned; deleted once it is older than `orphanSeconds`, no marker younger than the grace period lists it, and a log entry newer than it exists | [Garbage collection](garbage-collection.md#step-3-data-objects) |
| Oversample | How many vector candidates the binary stage keeps for rescoring, among rows of eligible documents: `min(rows, vectorOversample × the vector list's depth)`, with at most `vectorRowsPerDocument` rows of one document ([Query](query.md#depth)) | [Ranking](ranking.md#vector-retrieval) |
| Pair term | A term of a pair variant: one order-independent token for two adjacent, distinct source tokens of which at least one is a common word, scored by BM25 like any term, so a phrase made of common words carries weight | [Ranking](ranking.md#pair-terms) |
| Pair variant | A text variant with `pairsOf`, whose tokens the builder derives from the named source variant of the same field as pair terms; producers never send them | [Schema](schema.md) |
| `pairWords` | A segment entry's common words for each pair variant, keyed by field variant; queries form that segment's pair tokens from it | [Manifest](formats/manifest.md) |
| Parent epoch | The epoch an epoch was built on, `parentEpoch` in the manifest; always in the retention set while its child is newest | [Manifest](formats/manifest.md) |
| Parsed-object cache | A worker's in-memory cache of decoded blocks, such as decompressed row groups and string tables | [Architecture](architecture.md) |
| Part | A file `changes/{indexId}/parts/{beginKsuid}/{nnnnn}.jsonl` of up to 64 MB of a transaction's upserts and ID deletes, written with create-if-absent as the transaction fills and never changed; its commit record lists it | [Producers](producers.md#parts) |
| Partition | A contiguous range of vector rows assigned to one centroid; a query probes the nearest partitions | [Vectors](formats/vectors.md) |
| Partition directory | The per-field file (`BSVP`) of partition row offsets and centroids | [Vectors](formats/vectors.md) |
| Pending | A commit record a builder has yet to handle: in-window for the newest manifest, and in neither `recent` nor `futureDated` | [Builder](builder.md#the-rules) |
| Permission index | The per-segment directory `aud/index.bin` (`BSPX`) of audience groups by type and value, with each group's byte range in `aud/groups.bin` and the place of the unlabeled bitmap | [Permissions](formats/permissions.md#index-bspx) |
| Permission predicate | The function that decides whether a document is visible to a set of claims; Quarry ships `subset-match`, and deployments may supply their own | [Permissions](formats/permissions.md) |
| Phrase rescore | Boosting candidates in the rescore window, using positions: in `adjacent` mode, those whose adjacent query tokens appear adjacently in order; in `proximity` mode, those whose query tokens appear close together in either order. It adds score and never filters | [Ranking](ranking.md) |
| Pinned epoch | An epoch a request names explicitly for consistent paging; it is served while its log entry exists. **Planned, not built:** HTTP 410 Gone for requests after that; today they fail with NotFound | [Query](query.md#pinned-epochs) |
| Pins | Curated documents a request places at fixed ranks, supplied by the calling service, never from end-user input | [Ranking](ranking.md) |
| Plan order | The fixed order of a query's terms, which is also the order every score is summed in: fields in request order (or the schema's text fields in UTF-8 byte order of name), then variants in byte order of name (pair variants last), then tokens in order of first occurrence, then segments by ascending `ordBase` (for a pair variant, segments first, then each segment's pair tokens) | [Ranking](ranking.md#the-plan) |
| Positions | Per-term, per-unit lists of token positions (`BSPS`), stored only for variants with `positions: true` and read only for phrase rescore | [Lexical](formats/lexical.md) |
| Posting file | A file (`BSPO`) of posting lists packed back to back, up to about 8 MB | [Lexical](formats/lexical.md) |
| Posting list | One term's list of matching units, as ordinal deltas plus impact bytes | [Lexical](formats/lexical.md) |
| Prefilter | Postings that let a query examine only documents that could pass an exact check, it over-matches by construction. **Planned, not built:** an indexed keyword field's `{field}.kw` postings as one | [Ranking](ranking.md#prefilters) |
| Producer | A program outside Quarry that analyzes and embeds documents and commits transactions to an index through the producer library, which validates every operation as it is written | [Producers](producers.md) |
| Producer guarantee | With every producer's clock within `skewToleranceSeconds` of true time, a commit record whose upload completes within `lagSeconds` − `skewToleranceSeconds` of its naming is never skipped. The producer library enforces that deadline itself, and `commit()` returns an error when it passes | [Builder](builder.md#the-producer-guarantee) |
| Proximity mode | The phrase rescore mode `proximity`: every pair of query tokens scores by its cheapest co-occurrence within one value or child, in either order, weighted by the tokens' idf, with a quarter of the bonus for query neighbors found as exact in-order neighbors | [Ranking](ranking.md#proximity-mode) |
| Quantization | Storing numbers with fewer bits: one-byte impacts, 1-bit signatures, and int8 rescore vectors | [Vectors](formats/vectors.md) |
| Quarantine | Setting aside a transaction that fails validation, is future-dated, or fails to build `mergeFailureLimit` times on its own: the builder rejects the whole transaction, writes a report under `quarantine/` keyed by its commit ID, and treats its commit record as handled, so it never stalls the index. A quarantine is not final across rollback replays | [Producers](producers.md#quarantine) |
| Query record | **Planned, not built:** the structured record every search returns, with per-round reads, skipping counts, and phase times | [Observability](observability.md) |
| Query worker | A stateless process that answers searches, holding only caches | [Query](query.md) |
| Ranged read (ranged GET) | Fetching only bytes *a* through *b* of a stored object | [Storage](storage.md) |
| Raw-block cache | A worker's byte-budgeted LRU of bytes read from storage | [Architecture](architecture.md) |
| Read budget | The asserted maximum dependent rounds, requests, and bytes for a query, cold and warm, checked by local tests | [Testing](testing.md) |
| Rebuild | An epoch built from a replace, replacing every segment with one new base (or several, when one would hold a vector matrix over 4 GB) and picking the term-key salt afresh | [Builder](builder.md) |
| `rebuildFloor` | The state object's value at or below which rebuilds are never applied, defaulting to `lastRebuild`. A rollback raises it, so a rolled-back rebuild is not re-applied, and so does a rejected rebuild, so it is never retried | [Builder](builder.md#rollback) |
| Recall | The fraction of the true best results a faster method still finds | [Vectors](formats/vectors.md) |
| Recency adjustment | A post-fusion multiplier, `max(floor, 0.5 ^ (age / halfLifeDays))`, applied to documents matching `appliesTo`, where age is in days from the document's date to the epoch's `createdAt` (never the request time); its `floor` is unrelated to θ | [Ranking](ranking.md#recency) |
| `recent` | The state object's list of commit records that this or an earlier epoch applied, rejected (for any reason but future dating), or found stale, and that are in-window for the epoch | [Builder](builder.md#the-rules) |
| Reciprocal rank fusion (RRF) | Merging ranked lists by summing `weight / (rrfK + rank)` per list, with `rrfK` defaulting to 60 | [Ranking](ranking.md) |
| Refresh interval | How often a query worker re-lists the commit log: `refreshSeconds`, 60 by default | [Query](query.md) |
| Replace | A transaction, opened with `begin_replace`, that replaces every document of an index and optionally its schema: a filter delete matching every document at the replace version, plus its upserts. It is how an index is created, changes schema, or is reloaded after an analysis or embedding change, and the only way to request a rebuild | [Producers](producers.md#replace) |
| Replace version | The version of a replace's implicit delete of everything, by default its begin time: documents the replace does not carry whose versions are below it are removed, and updates at or above it survive | [Producers](producers.md#replace) |
| Rescore window | How many top fused candidates phrase rescore examines, 100 by default | [Ranking](ranking.md) |
| Retention set | The epochs garbage collection keeps: the newest, its parent, and every epoch superseded less than `rollbackSeconds` ago, among the newest 1,000 entries | [Garbage collection](garbage-collection.md#step-1-the-retention-set) |
| Rollback | An epoch that commits a copy of an earlier retained epoch's manifest as the next entry, with a new `builder`, `createdAt`, and state object; run by `quarry rollback` | [Builder](builder.md#rollback) |
| Row group | 128 document-store rows in ordinal order (fewer in a segment's last group), stored as gzip JSON, one byte range of the segment's `doc/rows.bin` given by its row group offsets (`BSRO`); merge source rows use groups of up to 2,000 | [Document store](formats/document-store.md) |
| Row map | The per-field file (`BSVM`) mapping each vector row to its document ordinal and child index | [Vectors](formats/vectors.md) |
| S3 | Amazon Simple Storage Service, cloud object storage; S3 Standard and S3 Express One Zone are its durable and low-latency classes | [Storage](storage.md) |
| Safely below | A bound *b* is safely below θ when *b* × (1 + 2⁻⁴⁰) < θ; every prune decision uses this test, so floating-point rounding can never prune a result | [Ranking](ranking.md#definitions) |
| Salt | The index-wide term-key salt (`termKeySalt`), prefixed to every key input when non-zero. A rebuild picks the smallest salt under which its base has no collision; deltas and merges never change it, and commit despite a collision | [Format conventions](formats/README.md#term-keys) |
| Scheduled sweep | A slow timer, every 10 minutes by default, that wakes every index in every mode, as a safety net under the change sources | [Run modes](run-modes.md) |
| Schema | The per-index JSON declaration of fields, stored fields, BM25 constants, collapse, tie-breaks, adjustments, and query defaults, stored whole in every manifest | [Schema](schema.md) |
| `schemaHash` | The SHA-256 of the schema's canonical JSON; a transaction's must equal the live manifest's when it holds operations or filter deletes | [Schema](schema.md) |
| Segment | A self-contained miniature index over its own documents, with its own dictionary, postings, vectors, document store, permissions, and ID map; base or delta | [Architecture](architecture.md) |
| Segment metadata | The per-segment object `meta.bin` (`BSMB`) that bundles the small structures most queries read: a delta's dictionary index, the child map, permission string table and index, row group offsets, and partition directories, so a cold query reads them in one request | [Format conventions](formats/README.md#segment-metadata) |
| Serving tier | The low-latency mirror of what queries read (segments, tombstones, shared dictionaries, and synonym sets): S3 Express One Zone, or the local `serving/` directory | [Architecture](architecture.md) |
| Serving-tier sweep | A daily part of garbage collection that lists the serving tier completely, in any order, and deletes stray copies meeting the same four conditions as durable data objects, such as a mirror copy made after its epoch was abandoned and collected | [Garbage collection](garbage-collection.md#step-3-data-objects) |
| Settings | Per-index operational values, such as `refreshSeconds` and the merge thresholds, each with a default and an allowed range, stored in the manifest | [Builder](builder.md) |
| `settingsThrough` | The state object's name of the last commit record whose settings were applied; a later transaction's settings and synonym selection apply only when its commit record's name sorts after it | [Builder](builder.md#settings-order) |
| Shared dictionary | The epoch's merged dictionary of its base segments, `shared/{ksuid}/dict-index.bin` and `dict-blocks.bin` (`BSSD`), under a folder named by a fresh KSUID, written by each rebuild and merge: one block lists a term's entry in every base segment that holds it, so a lookup reads one block for all of them | [Lexical](formats/lexical.md#shared-dictionary-bssd) |
| Signature | A vector's 1-bit-per-component sign pattern (`BSVB`), compared by Hamming distance to nominate candidates | [Vectors](formats/vectors.md) |
| Similarity bonus | A vector field's addition to a fused score: `weight` × (similarity − `floor`) / (1 − `floor`), for documents at or above the floor | [Ranking](ranking.md#similarity-scoring) |
| Skew tolerance | `skewToleranceSeconds` (default 60): how far a producer's clock may be from true time, and how far a commit record's name may be ahead of its own storage last-modified time before it is rejected as future-dated | [Builder](builder.md#settings) |
| Skip table | The 16-byte entries in a blocked list's head giving each block's last ordinal, offset, position group, maximum impact, and count | [Lexical](formats/lexical.md) |
| Stale operation | An operation whose version is not greater than the document's stored version; it is counted and skipped | [Builder](builder.md) |
| State object | The builder-only bookkeeping object `indexes/{indexId}/state/{ksuid}.json`, named by the manifest's `state` key: `watermark`, `recent`, `futureDated`, `lastRebuild`, `rebuildFloor`, and `settingsThrough`. It lives on the durable tier only; query workers never read it, which keeps the manifest small however busy the inbox is | [Manifest](formats/manifest.md#the-state-object) |
| Stored fields | The schema's `stored` list: the values the document store returns with a hit | [Schema](schema.md) |
| String table | A per-segment JSON array mapping small integer IDs to strings, used for permission and keyword values | [Permissions](formats/permissions.md) |
| `subset-match` | Quarry's stock permission predicate: an audience is satisfied by a claim with the same type and value that meets every attribute the audience specifies | [Permissions](formats/permissions.md) |
| Term | A (field variant, token) pair, the unit the dictionary indexes. In ranking's plan, a term is that pair in one segment: the plan lists one term per (field variant, token, segment) | [Lexical](formats/lexical.md) |
| Term dictionary | The per-segment lookup (`BSDI` blocks in `dict/blocks.bin`, found through the dictionary index) from term key to document frequency, maximum impact, and posting and position locations | [Lexical](formats/lexical.md) |
| Term frequency (TF) | How many times a token appears in one unit's field variant | [Lexical](formats/lexical.md) |
| Term key | A `u64` hash of `{fieldVariant}:{token}` (salted when the salt is non-zero) that identifies a term | [Format conventions](formats/README.md) |
| `termKeyCollisions` | The build-record count of term-key collisions a builder found among the key inputs of the segment it wrote; a nonzero count is the signal to commit a replace | [Observability](observability.md#build-records) |
| Theta (θ) | See floor | [Ranking](ranking.md) |
| Tie-break | The schema's ordered `date` or `number` fast-value fields that, after score and before the document ID, decide final order, so paging never repeats or skips a document | [Ranking](ranking.md) |
| Token | One normalized searchable unit of text, produced by analysis outside Quarry and treated as an opaque string | [Producers](producers.md) |
| Tombstone | A mark that an old copy of a document is deleted, stored per segment as a Roaring bitmap of local ordinals | [Tombstones](formats/tombstones.md) |
| Top-*k* | Keeping the *k* best-scoring items while scanning candidates | [Ranking](ranking.md) |
| Transaction | A group of changes to one index (upserts, deletes, filter deletes, settings, and a synonym selection) that a producer opens with `begin` or `begin_replace` and commits; a builder applies it whole, in one epoch, or rejects it whole | [Producers](producers.md#transactions) |
| Unit | What a field's values belong to: a document or a child. Ranking statistics count units | [Schema](schema.md) |
| Unknown word | A query token of `fusion.unknownWord`'s variant held by fewer than `maxUnits` units across the searched fields, which swaps in that option's weights | [Ranking](ranking.md#unknown-words) |
| Unlabeled bitmap | The Roaring bitmap in a segment's permission groups of the documents with no audiences, which follow the schema's `defaultVisibility` | [Permissions](formats/permissions.md#groups-bspg) |
| Upsert | A transaction operation that adds or replaces a whole document | [Producers](producers.md#operations) |
| Varint | An unsigned LEB128 integer: seven bits per byte, least significant group first | [Format conventions](formats/README.md) |
| `vectorScanTarget` | The query-time dial for how many vector rows to scan, trading recall for latency; 48,000 by default | [Ranking](ranking.md) |
| Version | An operation's integer that never decreases for a document (a `u64`, from 0 to 2⁵³ − 1 so that it survives JSON exactly), by default the transaction's begin time and best the source's modification time. All versions in one index, including filter-delete and replace versions, are on one scale; two different bodies for one document never share a version | [Producers](producers.md#versions) |
| Version rule | An operation applies only when its version is strictly greater than the document's stored version, so the highest version wins whatever order transactions are applied in; filter deletes and replaces follow the same rule. At equal versions a delete wins. A producer must never send two different bodies for one document at one version | [Builder](builder.md#the-version-rule) |
| Visibility bitset | One bit per document of a segment: whether the caller's claims may see it, the union of the bitmaps of every audience the claims satisfy; a worker may reuse it for the same claim set | [Permissions](formats/permissions.md#computing-visibility) |
| Warm index | An index a deployment names for its query workers to copy to the local replica as they start, mostly after their first responses, before that index's queries arrive | [Query](query.md#warming-a-new-worker) |
| Warm worker | A query worker with an index's blocks cached; with everything cached, a query without a vector runs zero storage rounds, since vector ranges are never cached | [Query](query.md) |
| Watermark | The greatest commit record, other than future-dated records, that an epoch or its ancestors applied; recorded in the epoch's state object | [Builder](builder.md#the-watermark) |
| Window (W(*m*)) | The start of the commit records a builder reads and remembers for manifest *m*: W(*m*) = ts(watermark) − `lagSeconds` − `skewToleranceSeconds`, in KSUID-timestamp seconds. Pending records, `recent`, `futureDated`, and garbage collection's transaction cut all use it | [Builder](builder.md#the-window) |
| Word rule | A condition on which words a result must or must not hold: `required`, `excluded`, or `minimumShouldMatch` | [Query execution](query.md#word-rules) |
