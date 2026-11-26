# Producers and transactions

A producer is any program that feeds an index. It never touches the index itself. Instead
it opens a transaction, adds change requests to it ("add or replace these documents,"
"delete those"), and commits it. The producer library writes the transaction into the
index's inbox, a change folder that sits beside the index rather than inside it. A
[builder](builder.md) wakes up when a transaction is committed, applies every transaction
committed since the last version of the index, and publishes the next one.

This split keeps Quarry a generic storage, retrieval, and ranking engine. Everything that
depends on what the documents are, which language they are in, or which embedding model a
deployment trusts stays on the producer's side of the boundary. Everything that depends on
how bytes are laid out for fast reads stays on Quarry's side. What crosses the boundary is
a typed library API, and beneath it a file format, both specified on this page.

Producers never write files into Quarry's storage themselves. They call the library, which
validates every operation as it is added and writes the files.

## What producers own

Producers are outside the engine, and they own everything that turns source content into
engine input:

   * text analysis: tokenizing, normalizing, stemming, or anything else that produces each
     text field's token streams;
   * embedding, including any embedding cache;
   * deployment rules about documents, such as default audiences;
   * choosing each operation's [version](#versions);
   * deciding when an index needs a [replace](#replace), and committing it;
   * resubmitting anything the builder [rejected](#quarantine).

Quarry never analyzes text, calls an embedding model, or interprets a deployment's
business rules. The query side mirrors this: the program that calls the engine's search
entry point analyzes and embeds the query itself, with the same analysis the producer
used, before it searches (see [query](query.md)).

A producer can be a deployment's ingest API, a batch export job, or a script used during
development and testing. Several producers may write to the same index at once; they do
not coordinate with each other or with builders. The library's
[naming and timing rules](#naming-and-timing-rules) are all the coordination there is.

## Why producer input is kept apart from index state

Transactions are transient input. Their files live in their own top-level tree,
`changes/{indexId}/`, beside the index tree, `indexes/{indexId}/` (see
[storage](storage.md)), and garbage collection deletes them after a retention period.
Nothing a query reads ever points at a transaction's files. Once a builder has applied a
transaction, the index holds everything it said, in the index's own formats.

Keeping the two trees apart has practical consequences:

   * **Permissions split cleanly.** Producers write only `changes/`: transactions, and
     synonym sets under `changes/{indexId}/synonyms/`, which are named by their content
     hash and never overwritten ([synonyms](synonyms.md#configuring-an-index)). Builders
     read `changes/` and write `indexes/`, copying a synonym set into the index tree when
     an epoch first names it. Query workers read only `indexes/`. A misbehaving
     producer cannot damage a published index. Producers do need read access to two
     folders of the index tree: `indexes/{indexId}/log/`, to read the live manifest's
     schema and settings (such as `lagSeconds` and `skewToleranceSeconds`, which set the
     commit deadline), and `indexes/{indexId}/quarantine/`, to read the reports on
     transactions the builder rejected.
   * **Notifications filter on one prefix.** A storage event on
     `changes/{indexId}/commits/` means "something may need building"; no other write in
     the system triggers a build, including the parts of a transaction still being
     written.
   * **Retention is simple.** Transactions have one lifetime rule (see [garbage
     collection](garbage-collection.md#step-5-commit-records-and-their-parts)),
     independent of how long any index version lives.
   * **The history is replayable.** Commit records and their parts outlive the rollback
     window. A [rollback](builder.md#rollback) restores an older watermark, and the next
     build re-applies every transaction committed after it, except a replace the
     rollback undid, which is rejected so its producer can commit it again if it is still
     wanted. Because every operation carries a [version](builder.md#the-version-rule),
     that replay is safe.

The durability guarantee follows from the same split. A committed transaction is either in
a committed epoch or still in the change folder; there is no window in which it silently
vanishes.

## The producer API

The library's entry point is a `Producer`, created over the durable store. Everything a
producer does goes through it:

```rust
let producer = Producer::new(durable_store);

let mut txn = producer.begin("articles").await?;          // validates against the live schema
txn.delete_where(&[ Filter::any_of("collection", [ "c-17" ]) ], None)?;
txn.upsert(document, None)?;                               // version: None = default
txn.delete("article-9", None)?;
let id = txn.commit().await?;                               // returns the commit ID (a KSUID)

match producer.status("articles", &id).await? {
   Status::Pending => {},
   Status::Applied { epoch } => {},
   Status::Rejected { report } => {},
}
```

### Transactions

A **transaction** is a group of changes to one index that a builder applies all at once,
in one epoch, or not at all. A producer that needs a group of changes to become visible
together puts them in one transaction. A transaction may be any size: it is never split
across epochs (see [the builder loop](builder.md#the-builder-loop)).

   * **`Producer::begin(index)`** opens a transaction. It reads the live manifest and
     validates everything added to the transaction against that schema.
   * **`Producer::begin_replace(index, schema: Option<IndexSchema>, replace_version:
     Option<u64>)`** opens a [replace](#replace): a transaction that replaces every
     document of the index and, when a schema is given, the schema. It is how an index is
     created, how its schema changes, how its `lagSeconds` shrinks, and how a deployment
     reloads an index after an analysis or embedding change. Replaces are routine
     operations, not emergencies.
   * **`Transaction::upsert(document, version: Option<u64>)`** adds or replaces a whole
     document (see [operations](#operations)).
   * **`Transaction::upsert_value(document: &Value, version: Option<u64>)`** adds or
     replaces a whole document given as the JSON of an upsert line without its `op` and
     `version`, for a producer that already holds documents in that form. It is validated
     exactly as `upsert` is.
   * **`Transaction::delete(id, version: Option<u64>)`** deletes one document by ID.
   * **`Transaction::delete_where(filters, version: Option<u64>)`** deletes every document
     that matches the filters (see [filter deletes](#filter-deletes)).
   * **`Transaction::set_settings(settings)`** changes the named
     [index settings](builder.md#settings) as of the epoch that applies the transaction.
   * **`Transaction::set_synonyms(Option<hash>)`** selects the
     [synonym set](synonyms.md#configuring-an-index) queries use from the epoch that
     applies the transaction, by its content hash, or `None` to stop using one.
   * **`Transaction::set_analysis(fingerprints)`** records the
     [analysis fingerprints](#the-commit-record) of the tokens the transaction carries.
   * **`Transaction::flush()`** waits for every part written so far. It is optional, since
     `commit` waits too, but a producer writing a large transaction can call it to bound
     how many parts are in memory.
   * **`Transaction::wait_for_parts(max_in_flight)`** waits for the oldest part writes
     until at most `max_in_flight` are still running, so a producer streaming a large
     transaction keeps several parts uploading at once while bounding how many sit in
     memory.
   * **`Transaction::commit()`** writes the transaction's
     [commit record](#the-commit-record), which makes it visible to builders, and returns
     its **commit ID**, a KSUID.
   * **Dropping** a transaction without committing it abandons it. Its parts are never
     applied, and garbage collection removes them (see
     [open transactions](#open-transactions)).

Four accessors read an open transaction without changing it:

   * **`Transaction::begin_id()`** is the begin KSUID, which names the transaction's parts
     folder.
   * **`Transaction::begin_millis()`** is the begin time in milliseconds since the Unix
     epoch, which is the version of every operation that omits one.
   * **`Transaction::kind()`** is the kind of commit it will write: `changes` or
     `replace`.
   * **`Transaction::schema()`** is the schema operations are validated against: the live
     one, or a replace's new one.

### Shortcuts

Three shortcuts each open, fill, and commit a one-shot transaction, and return its commit
ID:

   * **`Producer::write(index, operations)`** commits a list of upserts, deletes, and
     filter deletes.
   * **`Producer::set_settings(index, settings)`** commits a settings change alone. That
     is how a producer changes a setting such as `refreshSeconds` without a replace.
   * **`Producer::write_synonyms(index, set)`** stores a compiled synonym set, named by
     its content (see [synonyms](synonyms.md#configuring-an-index)), and commits a
     transaction that selects it. It returns the set's hash, which a later
     `set_synonyms` can name again.

`Producer::store_synonyms(index, set)` stores a set without committing anything, so a
replace that creates an index can select it with `set_synonyms`.

### Status

**`Producer::status(index, commit_id)`** reports what became of a committed transaction:

| Status | Meaning |
| --- | --- |
| `Pending` | Committed, and not yet built into an epoch |
| `Applied { epoch }` | Built into that epoch. Query workers see it within the index's `refreshSeconds`. **Planned, not built:** a `dropped` list of the IDs of the documents a schema-changing [replace](#replace) dropped because they do not validate against its schema, read from that epoch's state object and empty for every other transaction. Today those IDs are only in the build's record, as [`droppedSurvivors`](observability.md#build-records) |
| `Rejected { report }` | The builder rejected the whole transaction; `report` is its [quarantine report](#quarantine) |

### Validation

Validation happens as each operation is written, against the live schema (or, in a
replace, the replace's new schema), so errors reach the caller immediately: the call
returns an error, and the operation is not added to the transaction. The library refuses
an operation that violates the [encoding table](#value-encoding) or the schema: an unknown
field, a value of the wrong kind, a token array of the wrong shape, a vector of the wrong
length or with a non-finite component, tokens for a [pair variant](ranking.md#pair-terms),
a duplicate child key, an undeclared audience attribute, more than 65,535 audiences, an
undeclared entry field, entries or audiences where the schema does not take them, an
empty `anyOf` list or one of more than 65,535 values, a version out of range, or a
document ID the transaction already names (see [versions](#versions)). It refuses a filter
delete on a field that is not a `fast` keyword field, and settings that fail
[settings validation](builder.md#settings-change-validation).

The builder validates every transaction again when it reads it, because it cannot trust
what it finds in storage. When any check fails, it rejects the whole transaction, never
part of one, and writes a [quarantine report](#quarantine). Rejecting the whole
transaction keeps the "one transaction, one epoch" guarantee intact: a producer never has
to work out which half of a transaction landed. The builder rejects a transaction when:

   * its commit record or a part fails an [integrity](#integrity) check, or carries a
     [format version](#format-versions) the builder does not know;
   * a part is not valid UTF-8 JSON Lines, or a line is not an object;
   * an operation violates the encoding table or the schema, as above;
   * it holds operations or filter deletes, and its `schemaHash` differs from the live
     manifest's;
   * its `settings` fail settings validation, or its `synonyms` names a set that does not
     exist or does not parse;
   * it was open longer than [`maxTransactionSeconds`](#open-transactions);
   * its commit record's name is more than `skewToleranceSeconds` ahead of the record's
     own storage last-modified time (it is future-dated; see
     [the window](builder.md#the-window)).

Because the library validates as the transaction is written, a rejection after commit is
rare. The main remaining cause is the index's schema changing while the transaction was
open: a replace with a new schema was applied between `begin` and the build.

## Versions

Every operation has a **version**, an integer the builder compares with the document's
stored version (see [the version rule](builder.md#the-version-rule)). The **highest
version wins**, whatever order transactions are applied in. The rule covers filter deletes
and replaces too.

   * **Versions are optional in the API.** When the caller omits one, it is the
     transaction's **begin time**, in milliseconds since the Unix epoch. The library
     always writes an explicit version into the part files, so the builder never applies
     defaults.
   * **Pass the source's modification time when one exists.** The default is safe when the
     order in which a producer writes reflects the source's order. It is wrong when a
     stale event arrives late: the stale change would be stamped newer than a change
     already applied, and would overwrite it.
   * **One scale per index.** All versions in one index must be on one scale (for example,
     all milliseconds since the Unix epoch), because operation versions, filter-delete
     versions, and replace versions are compared with each other.
   * **Given versions need given scope versions.** A replace or filter delete removes
     documents older than its version, and goes on blocking older upserts while it is
     remembered, so a begin-time default is safe only beside operations that use begin
     times too. A transaction whose operations carry their own versions must therefore
     give its replace version and its filter-delete versions as well; the library refuses
     the call that would mix the two.
   * **One operation per document per transaction.** Naming the same document ID twice in
     one transaction, by upsert or delete, is a validation error at the second write. Two
     bodies for one document must never share a version, and a default version would make
     them share one.
   * **Ties.** When the builder decides two operations on one document at the same
     version in one batch, a delete beats an upsert, and between two upserts the later
     commit wins. Against a version already stored, an operation must be strictly
     greater to apply, so a tie with an earlier batch's result changes nothing
     ([the version rule](builder.md#the-version-rule)).

A producer that changes a document gives the change a higher version than any it sent
before for that document.

## Semantics inside a transaction

### Deletes before upserts

Every delete in a transaction (ID deletes, filter deletes, and a replace's implicit delete
of everything) is evaluated against the index as it was **before** the transaction; then
the transaction's upserts apply. A transaction's deletes never remove its own upserts,
whatever order the calls were made in. A transaction that deletes a collection and
re-adds some of its documents therefore leaves exactly those documents.

A delete of a document the index does not hold is still meaningful: the builder records
its version, so a delayed, older upsert of the same document cannot bring it back later.

### Filter deletes

A **filter delete**, `delete_where(filters, version)`, deletes the documents that match
every filter. Each filter is `anyOf` on a keyword field declared `fast`, with the same
syntax and evaluation as [query filters](query.md#request): a document matches when any of
its values is in the list. The version `v` (default: the transaction's begin time) means:
remove matching documents whose version is less than `v`.

The builder remembers a filter delete the way it remembers an ID delete's version. A
later-applied upsert of a matching document with a version less than `v` therefore cannot
bring it back, even when it arrives in a transaction committed after the filter delete was
applied.

### Replace

A **replace**, opened with `begin_replace`, replaces every document of an index at once.
It is a filter delete that matches every document at the **replace version**, plus the
transaction's upserts, plus an optional new schema. The replace version is the
`replace_version` parameter, by default the transaction's begin time.

The builder builds a replace as a fresh base, a rebuild (see
[rebuild modes](builder.md#rebuild-modes)), through the parallel path when it is large.
Producers have no other way to request a rebuild.

Because a replace is versioned like any other delete, other producers need not stop while
one is written. Updates committed by other transactions while a long replace was being
written, with versions at or above the replace version, survive it. Documents the replace
does not carry, and whose versions are older than the replace version, are removed. A
producer that exports an index's whole source therefore opens the replace before it starts
exporting, so the replace version predates every change the export might miss.

A replace that changes the schema changes what every later transaction must validate
against. A transaction committed after the replace under the old schema is rejected with a
`schemaHash` mismatch, and its producer writes it again under the new schema once the
replace's epoch is live. A survivor, a document another transaction wrote at or above the
replace version, that does not validate against the new schema is dropped from the
rebuilt index rather than failing the replace, and its ID is listed in the build record's
[`droppedSurvivors`](observability.md#build-records), so its producer can send it again
under the new schema. **Planned, not built:** also listing it in the replace's
[status](#status). A replace that keeps the same schema, such as one after an analysis
upgrade, needs no resubmission.

A replace that carries upserts but would leave the index empty, because every one of them
is stale, is rejected rather than built. That happens when its versions are on the wrong
scale, such as source versions below the version of a replace the builder still
remembers, and building it would silently remove every document. The index keeps its
documents, and the [quarantine report](#quarantine) says why. A replace with no upserts
still empties the index, since that is what it asks for.

## Storage format

The library writes each transaction as parts plus one commit record, and each synonym set
it stores beside them:

```text
changes/{indexId}/parts/{beginKsuid}/00001.jsonl    written as operations are added; immutable
changes/{indexId}/parts/{beginKsuid}/00002.jsonl
changes/{indexId}/commits/{commitKsuid}.json        written once, last, by commit()
changes/{indexId}/synonyms/{sha256}.json            a synonym set, by write_synonyms
```

`{beginKsuid}` is a KSUID minted when the transaction begins, and `{commitKsuid}`, the
commit ID, is a KSUID minted when it commits (see
[identifiers](formats/README.md#identifiers)). A KSUID is a 4-byte timestamp in seconds
followed by 16 random bytes, encoded as 27 base62 characters, so names sort in
creation-time order. Nothing is ever moved or renamed.

Only commit records wake builders. Storage notifications and pollers (see
[change sources](run-modes.md#change-sources)) watch `changes/{indexId}/commits/`, and
builders list only that folder; parts being written trigger nothing.

### Parts

A **part** holds a transaction's upserts and ID deletes, in the order they were added:

   * UTF-8 [JSON Lines](https://jsonlines.org/): one [operation](#operations) per line.
     Every operation carries an explicit version.
   * At most 64 MB (67,108,864 bytes). There is no operation cap.
   * Optionally compressed with gzip, for a producer whose link to storage is slower than
     its processor: the library's `with_compressed_parts` compresses every part it
     writes. The builder recognizes a compressed part by gzip's first two bytes, which no
     JSON Lines part starts with, and the 64 MB limit applies to the uncompressed lines.
     The commit record's length and checksum are of the stored bytes.
   * Named with five-digit numbers, consecutively from `00001`, so a transaction holds at
     most 99,999 parts.
   * Written once with create-if-absent, as a single request (see
     [storage](storage.md#create-with-confirmation)), as each part fills, and never
     changed or overwritten. On S3 that is one `PutObject`, never a multipart upload.

Filter deletes, settings, and the synonym selection are not operations; they live in the
commit record.

### The commit record

The **commit record** is the object `changes/{indexId}/commits/{commitKsuid}.json`. The
library writes it last, after every part is confirmed, with create-if-absent, under a
KSUID minted at commit time, so commit-record name order is commit order. Until it exists,
no builder knows the transaction exists. It lists every part explicitly, so the builder
reads each part by key, never by listing the parts folder, and verifies it:

```json
{
   "format": 1,
   "begin": "2Ia7Lk3oK0yJ6m1VnQx8pT5sRbE",
   "kind": "changes",
   "version": 1793460000000,
   "schemaHash": "sha256:9c1e…",
   "parts": [
      { "key": "00001.jsonl", "bytes": 61234567, "crc64nvme": "q3Lw…", "operations": 4100 },
      { "key": "00002.jsonl", "bytes": 12000033, "crc64nvme": "Hc0e…", "operations": 812 }
   ],
   "deleteWhere": [
      { "filters": [ { "field": "collection", "anyOf": [ "c-17" ] } ], "version": 1793460000000 }
   ],
   "settings": { "refreshSeconds": 30 },
   "synonyms": "sha256:4f0a…",
   "analysis": { "fingerprints": { "title.exact": "sha256:…" } }
}
```

| Key | Required | Meaning |
| --- | --- | --- |
| `format` | Yes | The part and commit-record [format version](#format-versions), currently 1 |
| `begin` | Yes | The transaction's begin KSUID, which names its parts folder, `parts/{begin}/` |
| `kind` | Yes | `changes` for a transaction from `begin`, or `replace` for one from `begin_replace` |
| `version` | Yes | For `changes`, the transaction's begin time in milliseconds since the Unix epoch, the default version of its operations. For `replace`, the replace version |
| `schemaHash` | When the transaction holds operations or filter deletes | The hash of the schema the transaction was validated against (see [schema](schema.md)). It must equal the live manifest's `schemaHash` when the builder applies the transaction. A replace that keeps the schema carries it too |
| `schema` | No | Only in a `replace` that changes the schema: the complete new schema, in place of `schemaHash` |
| `parts` | Yes | Every part, in order, possibly none: its `key` within the parts folder, its length in `bytes`, its full-object `crc64nvme` checksum (base64 of the big-endian 8-byte value, as in [integrity](formats/README.md#integrity)), and its count of `operations` |
| `deleteWhere` | No | The transaction's [filter deletes](#filter-deletes), each a list of `filters` (combined with AND, each a keyword `field` and its `anyOf` values) and a `version` |
| `settings` | No | The [index settings](builder.md#settings) to change, as of the epoch that applies the transaction. Omitted settings keep their current values, or take the defaults for a new index |
| `synonyms` | No | The content hash of the [synonym set](synonyms.md#configuring-an-index) to use from the epoch that applies the transaction, or `null` to stop using one; omitted keeps the current set |
| `analysis` | No | The analysis fingerprints of the transaction's tokens; see below |

**Analysis fingerprints.** `analysis.fingerprints` maps field variants to opaque strings
that identify the analysis that produced their tokens. The builder applies the tokens
either way, because it cannot check analysis. For a `changes` transaction, it counts each
fingerprint that differs from the manifest's as a mismatch in its build record (see
[observability](observability.md)), which tells the deployment that the index has mixed
analysis and needs a replace. Only a replace changes the manifest's fingerprints.

**Settings and synonyms order.** A transaction's settings and synonym selection apply in
commit order: a commit record whose name sorts at or before the last commit record whose
settings were applied has its settings and synonym selection skipped, though its
operations still apply ([settings order](builder.md#settings-order)).

### Integrity

The builder verifies each part's length and checksum against its commit-record entry as
it reads the part, and that each part holds exactly the number of operations its entry
states. A missing or truncated part, or one whose checksum or operation count differs,
rejects the whole transaction, and the quarantine report names the part.

### Format versions

`format` is the version of the part and commit-record format together. The library writes
the newest version it knows. A builder reads every format version it knows, and rejects
(quarantines) a transaction with a newer one, so a producer upgraded ahead of its
builders fails loudly instead of being misread.

### Naming and timing rules

The commit record's name is how builders find and order transactions, which is why its
timing matters. The library and its host together must:

   1. **Mint the commit KSUID immediately before writing the commit record**, never ahead
      of time. `commit()` does this once all parts are written. The name's timestamp is
      the producer's claim about when the transaction was committed.
   2. **Keep the host's clock within `skewToleranceSeconds` (default 60) of true time.** A
      commit record named more than `skewToleranceSeconds` ahead of its own storage
      last-modified time is rejected as future-dated.
   3. **Complete the commit-record write within `lagSeconds` − `skewToleranceSeconds` of
      minting its name** (240 seconds with the defaults), measured by the host's own
      elapsed time from minting the KSUID. `commit()` stops retrying at that deadline and
      returns an error (see [retrying a write](#retrying-a-write)).

These rules are what let builders find every commit record without a queue. Listing the
commits folder returns records in name order, but the library can name a record, stall,
and finish writing it after a builder has already listed later ones. Builders therefore
re-list a [window](builder.md#the-window) that reaches `lagSeconds` plus
`skewToleranceSeconds` behind the newest commit record they have applied. With every
producer following rules 2 and 3, a commit record is never skipped
([the producer guarantee](builder.md#the-producer-guarantee)): the extra
`skewToleranceSeconds` covers a watermark named by a fast but tolerated clock, and the
deadline covers the slowest permitted write by a slow clock. A commit record is small and
written immediately after its KSUID is minted, so the deadline is easy to meet however
large the transaction.

Parts have no deadline. No builder looks for them until a commit record lists them, and
`commit()` writes the commit record only after every part is confirmed.

The deadline has to be the library's own, because storage cannot enforce it afterward. A
storage last-modified time records when an upload started, not when it completed, so no
builder or collector can tell that a commit record finished late. Garbage collection
reports commit records whose upload *started* after the deadline (see
[late commit records](garbage-collection.md#step-5-commit-records-and-their-parts)), as a
best-effort signal.
The [settings](builder.md#settings) require `lagSeconds` to be at least
`skewToleranceSeconds` + 60, so every commit has at least 60 seconds.

### Retrying a write

Retries are idempotent. The library mints a commit's KSUID once per `commit()` call and
retries only that same key, with create with confirmation: when a write times out and the
retry finds the object already there with exactly the library's bytes, the write
succeeded. The same holds for each part. A retried commit can therefore never apply a
transaction twice.

When the deadline passes before the library can confirm the commit record, `commit()`
returns an error, and the transaction may or may not apply. The caller writes the same
changes again in a new transaction. When the operations carry explicit versions, as the
source's modification times, the second copy is harmless if the first applies too: an
operation applies only when its version is strictly greater than the document's stored
version, so the copy changes nothing.

### Open transactions

How long a transaction may stay open is bounded by an index setting,
`maxTransactionSeconds` (default 86,400; allowed 600 to 604,800; see
[settings](builder.md#settings)). The builder rejects a transaction whose commit time (its
commit KSUID's timestamp) is more than `maxTransactionSeconds` after its begin time (its
begin KSUID's timestamp).

Garbage collection deletes a parts folder that no commit record references once its begin
time is older than `maxTransactionSeconds` + `orphanSeconds`, which covers abandoned and
crashed transactions. It deletes a committed transaction's parts with its commit record
after the change retention period (see
[garbage collection](garbage-collection.md#step-5-commit-records-and-their-parts)).

## Operations

A part line is one operation. There are two: `upsert` and `delete`.

An **upsert** carries the whole document. It replaces any earlier version of the document
entirely; there are no partial updates.

```json
{
   "id": "article-48112",
   "op": "upsert",
   "version": 1793460000000,
   "fields": {
      "title": {
         "exact": [ "storm", "closes", "harbor", "bridge" ],
         "loose": [ "storm", "close", "harbor", "bridg" ]
      },
      "publicationDate": "2026-04-01",
      "contentType": [ "news" ],
      "site": [ "web", "app" ]
   },
   "children": [
      {
         "key": "p12",
         "anchor": "#p12",
         "fields": {
            "content": {
               "exact": [ "the", "harbor", "bridge", "closed", "at", "noon" ],
               "loose": [ "the", "harbor", "bridg", "close", "at", "noon" ]
            }
         },
         "vectors": { "chunkVector": "<base64 of 1,024 little-endian float32 values>" }
      }
   ],
   "stored": {
      "title": "Storm Closes Harbor Bridge",
      "url": "https://example.org/news/article-48112",
      "snippet": "The harbor bridge closed at noon…"
   },
   "audiences": [
      { "type": "role", "value": "subscriber", "attributes": { "region": [ "r1", "r2" ] } }
   ]
}
```

The parts of an upsert:

   * **`fields`** holds the document-unit fields (`unit: "document"` in the schema): text
     fields as token streams per variant, and `keyword`, `date`, and `number` values.
   * **`children`** holds the child entries, such as passages, for child-unit fields
     (`unit: "child"`). Each child has a `key`, an optional `anchor` that the document
     store returns with hits (for example, a fragment to link to), its own `fields` for
     child-unit text fields, and its own `vectors` for child-unit vector fields.
     Child-unit fields appear only inside children; document-unit fields appear only in
     `fields`.
   * **`vectors`** (inside a child, or at the top level for a document-unit vector field)
     maps each vector field to its embedding.
   * **`stored`** holds the values returned with each hit, for the fields the schema's
     `stored` list names (see [document store](formats/document-store.md)).
   * **`audiences`** lists the audience records that may see the document (see
     [permissions](formats/permissions.md)). An omitted or empty list means the schema's
     `defaultVisibility` applies.
   * **`entries`** lists the document's
     [access entries](formats/permissions.md#access-entries), when the schema declares
     `entryFields`. Each entry has `audiences`, as above, and `fields`, which maps an
     entry field to an array of strings. The order of the list is kept, because a result
     names an entry by its place in the list. For example:

     ```json
     "entries": [
        {
           "audiences": [ { "type": "role", "value": "member" } ],
           "fields": { "shelf": [ "main" ], "path": [ "/books/history" ] }
        },
        {
           "audiences": [ { "type": "role", "value": "editor" } ],
           "fields": { "shelf": [ "main" ], "path": [ "/staff/notes" ], "tags": [ "hidden" ] }
        }
     ]
     ```

A **delete** names the document and a version:

```json
{ "id": "article-48112", "op": "delete", "version": 1793460500000 }
```

### Value encoding

| Item | Encoding |
| --- | --- |
| `id` | Non-empty UTF-8 string of at most 512 bytes, unique within the index. It is the stable document key, and the final ranking tie-break compares it as bytes |
| `op` | `"upsert"` or `"delete"` |
| `version` | An integer that never decreases for a document, on the index's one version scale. The API takes it as a `u64`, and the index stores it as one; in a part or a commit record it is a JSON number, and, as an interchange rule, it must be from 0 to 2⁵³ − 1, the integers every JSON implementation reads exactly, so the library refuses a larger one. Always present in a part: the library writes the caller's version or the transaction's begin time. Two different bodies for one document must never share a version. See [versions](#versions) and [the version rule](builder.md#the-version-rule) |
| Text fields | An object keyed by variant name. Each value is the array of that variant's [token positions](#token-positions) in text order: an entry is one token, or an array of alternative tokens for one word. A [pair variant](ranking.md#pair-terms) is never sent: the builder derives its tokens from its source variant |
| `keyword` fields | Always an array of strings, even for one value |
| `date` fields | An ISO 8601 date (`YYYY-MM-DD`, meaning midnight UTC) or a date-time with an offset; stored as milliseconds since the Unix epoch, UTC |
| `number` fields | A JSON number |
| `children` | An array. Each child's `key` is unique within its document, and the child's position in the array becomes its index within the document |
| Vectors | Base64 of exactly the schema's dimension count (`dims`) of little-endian float32 values, every one finite (no NaN or infinity) |
| `stored` | An object of JSON values, one per stored field |
| Audiences | An array of at most 65,535 records. Each record has a `type` string, an optional `value` string (a record without one matches claims of its type with any value; see [permissions](formats/permissions.md)), and optional `attributes` mapping each attribute name declared in the schema to a string (an `exact` attribute) or a non-empty array of at most 65,535 strings (an `anyOf` attribute). Duplicate `anyOf` values are removed |

### Token positions

An entry's index in a variant's array is its position, so positions are always 0, 1, 2,
and so on, with one per word of the text. An entry with several tokens holds alternatives
for that one word, all at its position:

```json
{ "title": { "forms": [ [ "running", "run" ], "quickly" ] } }
```

Use this for what an analyzer knows about a word: its inflected and stemmed forms, its
subwords, or a one-word synonym to find at index time. The alternatives are a set, with no
order and no primary form. Repeats are dropped, and an entry may hold from 1 to 64
distinct tokens. An array of plain strings means one token per position, as it always has.

Everything that measures a text counts positions: the field length that BM25 normalizes
by ([Lexical format](formats/lexical.md#impacts)), and phrase distance. Each alternative
has its own postings, its own document frequency, and its own impact.

A multi-word synonym can't be stacked this way, because an entry holds single tokens for
one position, and a token's position is all an index records. Send those
[at query time](synonyms.md). An analyzer that numbers positions itself, for example
leaving gaps at punctuation, groups its tokens by position and sends them in order. Its
numbers aren't sent.

Audience attributes have only these two kinds. Quarry has no notion of expiry: a
time-limited grant is the caller's concern, expressed by no longer issuing or sending the
corresponding claim at query time. A producer that wants a document to stop being visible
after a date upserts it again with new audiences, or deletes it, when that date arrives.

## Quarantine

A builder rejects a transaction that fails [validation](#validation), and one that fails
to build `mergeFailureLimit` times on its own (reason `build failure`; see
[the builder loop](builder.md#the-builder-loop), step 5). It writes a report to
`indexes/{indexId}/quarantine/{commitKsuid}-{reportKsuid}.json`, keyed by the commit ID,
with a fresh report KSUID every time, and treats the transaction as applied: its commit
record moves into the state object's `recent` list like any applied commit record, so it
is never re-read and never stalls the index. A rejected future-dated commit record goes
into `futureDated` instead (see [the window](builder.md#the-window)). `status` returns the
report as `Rejected { report }`.

```json
{
   "commit": "2Ib1Zp6vN3dC7f1WyKs4gX6tMbG",
   "file": "changes/articles/commits/2Ib1Zp6vN3dC7f1WyKs4gX6tMbG.json",
   "reason": "schemaHash mismatch",
   "line": null,
   "epoch": 43,
   "builder": "build-7f3a"
}
```

| Key | Meaning |
| --- | --- |
| `commit` | The rejected transaction's commit ID |
| `file` | The key of the object at fault: a part, when one part is at fault (missing, truncated, failing its checksum, or holding a bad line), and otherwise the commit record |
| `reason` | A short human-readable reason |
| `line` | The zero-based line of `file` that failed, or `null` for an object-level failure |
| `epoch` | The epoch whose build rejected the transaction |
| `builder` | The builder that rejected it |

The report name starts with the commit ID, so listing `quarantine/` with that prefix finds
every report for one transaction. The fresh second KSUID means two builders racing on the
same transaction never collide: both reports are written, and only the winning builder's
epoch counts.

A rejection is not final across replays. After a [rollback](builder.md#rollback), a
builder re-reads the commit records in the restored window and evaluates each one again,
so a transaction rejected before may now apply, or the reverse, and each new rejection
gets a new report.

Producers check `status`, watch the quarantine folder, or watch the `quarantined` count in
build records (see [observability](observability.md)), fix the content, and write it again
in a new transaction. Garbage collection deletes reports after 30 days.
