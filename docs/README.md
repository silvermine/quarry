# Quarry documentation

Quarry is a serverless search engine. Its index is a set of immutable blocks in object
storage, query workers are stateless processes that read those blocks and cache them in
memory, and builders turn transactions committed by producers into new index versions by
coordinating only through create-if-absent writes in storage. Nothing runs when nobody is
searching, and nothing has to be loaded or placed before a new worker can answer a query.

These documents are the specification of Quarry. The conceptual documents explain what
each piece is and why it is designed the way it is; the specification documents define
every protocol, file format, setting, and algorithm precisely enough to write a compatible
builder or reader independently. Terms are defined on first use and collected in the
[glossary](glossary.md).

Some of what these documents specify is not built yet. Each such passage is marked
**Planned, not built:**, and the [overview](overview.md#planned-not-built) lists them all.

## Documents

### Concepts

| Document | What it covers |
| --- | --- |
| [Overview](overview.md) | What Quarry is, the problem it solves, how the pieces fit, and the read and write paths end to end |
| [Principles](principles.md) | The project principles, the reasoning behind each, and what each one rules out |
| [Architecture](architecture.md) | Components, the two storage tiers, the in-process caches, the block model, and the crate layout |
| [Security model](security.md) | What Quarry enforces, what the program that calls Quarry must do, and what access to storage means |
| [Glossary](glossary.md) | Every term used across the documents, alphabetized |

### Operating Quarry

| Document | What it covers |
| --- | --- |
| [Storage](storage.md) | Object layout, the `BlobStore` contract, create with confirmation, and the S3 and file-system adapters |
| [Run modes](run-modes.md) | Local, local against remote, and remote modes; change sources; hosts; the `quarry` command-line tool; and the Lambda hosts' events, settings, and responses |
| [Quarry on AWS Lambda](lambda.md) | How a Lambda function searches with the Node.js binding or the query function: the caches and the local replica on temporary storage, work after each response, indexes to copy at start, and many indexes in one function |
| [Schema](schema.md) | The index schema, field kinds, query defaults, and which settings need a rebuild |
| [Producers](producers.md) | What producers own, the producer API, transactions and replaces, parts and commit records, and quarantine |
| [Builder](builder.md) | The commit log, epochs, the settings table, the watermark and its window, claims, the builder loop, the version rule, merging, and rollback |
| [Garbage collection](garbage-collection.md) | The retention set, gc markers, grace periods, commit-record and parts cleanup, and the serving-tier sweep |
| [Query execution](query.md) | How a query works, the serving model, caches and cold workers, the reader protocol, the request and response, get by ID, dependent rounds, and reading from storage |
| [Synonyms](synonyms.md) | Synonym rules, compiling a set with the producer's analysis, warnings, configuring an index, and query-time expansion and scoring |
| [Ranking](ranking.md) | Lexical retrieval with exact skipping and pair terms, vector retrieval, the collector, scoring, fusion, phrase rescore, recency, final ordering, pins, paging, and the exactness requirement |
| [Observability](observability.md) | Build and collection records, and the planned query records and metrics sinks |
| [Testing](testing.md) | The test helpers, what the suite covers, golden tests, and the planned read-budget and other tests |

### File formats

| Document | What it covers |
| --- | --- |
| [Format conventions](formats/README.md) | Byte order, varints, the file header, the magic table, term keys, ordinals, identifiers, integrity, and compatibility |
| [Manifest](formats/manifest.md) | The manifest (commit-log entry) format and its rules, and the builder's state object |
| [Lexical](formats/lexical.md) | The term dictionaries, posting lists, impacts, and positions |
| [Fast values](formats/fast-values.md) | Fast-value columns for filters, recency, and tie-breaks |
| [Vectors](formats/vectors.md) | Binary signatures, int8 rescore rows, the row map, the partition directory, and the partition build |
| [Document store](formats/document-store.md) | Row groups, the document ID map, and delete versions |
| [Permissions](formats/permissions.md) | The string table, the permission index and groups, claim compilation, the subset-match predicate, and computing visibility |
| [Tombstones](formats/tombstones.md) | Tombstone bitmaps |
| [Sizing](formats/sizing.md) | Sizing formulas, with a computed worked example |

## Reading order

### Learning the design

Read these in order to understand how Quarry works and why, without the byte-level detail:

   1. [Overview](overview.md), for the problem and the two paths through the system.
   2. [Principles](principles.md), for the rules every later decision follows.
   3. [Architecture](architecture.md), for the components, tiers, caches, and blocks.
   4. [Builder](builder.md), for how a new index version is published safely.
   5. [Query execution](query.md), for how a query reads as little as possible, and
      [ranking](ranking.md), for how it stays exact.
   6. [Run modes](run-modes.md), for how the same engine runs on a laptop and in the
      cloud.

Keep the [glossary](glossary.md) open alongside.

### Implementing Quarry

Read the conventions before any format, and the protocols before the code that follows
them:

   1. [Overview](overview.md), [principles](principles.md), and
      [architecture](architecture.md).
   2. [Format conventions](formats/README.md), then the [manifest](formats/manifest.md).
   3. [Storage](storage.md), for the `BlobStore` contract every other piece depends on.
   4. [Schema](schema.md) and [producers](producers.md), for the input to a build.
   5. [Builder](builder.md), then the formats a builder writes:
      [lexical](formats/lexical.md), [fast values](formats/fast-values.md),
      [vectors](formats/vectors.md), [document store](formats/document-store.md),
      [permissions](formats/permissions.md), and [tombstones](formats/tombstones.md).
   6. [Query execution](query.md) and [ranking](ranking.md), which read those formats.
   7. [Garbage collection](garbage-collection.md), which depends on both the builder's and
      the reader's guarantees.
   8. [Run modes](run-modes.md), [observability](observability.md), and
      [testing](testing.md), for the hosts, the records, and the tests.
   9. [Sizing](formats/sizing.md), to check an implementation's output against the
      formulas.
