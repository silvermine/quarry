# The builder

The builder turns committed [transactions](producers.md) into new versions of an index.
Think of the index as a bound notebook plus sticky notes. Producers never touch the
notebook; they drop change requests into the index's inbox, each a bundle of pages with a
cover sheet that lists them, and the cover sheet always goes in last. A builder wakes up
when a cover sheet arrives, reads every request since the last version, turns the
additions into a small new section (a delta segment), writes a strike-through list for the
entries that additions replaced or deletions removed (tombstones), and publishes the
result as the next numbered version of the index, called an epoch. Now and then a builder
rewrites everything into one fresh notebook (a merge).

Builders never talk to each other, and no queue, lock service, or database stands between
them. They coordinate only through storage, using one primitive: create-if-absent, a write
that succeeds only if the target does not exist yet. Exactly one writer can create a given
file, so exactly one builder can publish a given epoch. Everything else on this page
(claims, watermarks, versions, and deadlines) exists either to avoid wasted work or to
make a lost race, a crash, or a late file harmless.

This page covers the write model, the commit log, settings, the watermark, claims, the
version rule, the builder loop, merging, rollback, and how each failure is handled. The
manifest format and the builder's state object are in
[the manifest format](formats/manifest.md); garbage collection is in
[garbage collection](garbage-collection.md). Terms are defined in the
[glossary](glossary.md).

## The write model

Quarry uses the log-structured merge (LSM) model that underlies most modern storage
engines: never modify data in place; accumulate immutable sorted layers, and compact them
later. It applies the model at the granularity search engines have used for decades, the
segment.

   * **Transactions.** Producers change an index only through transactions, written
     through the library's producer API (see [producers](producers.md)). A transaction's
     operations go into immutable parts under `changes/{indexId}/parts/{beginKsuid}/`, and
     committing it writes one [commit record](producers.md#the-commit-record),
     `changes/{indexId}/commits/{commitKsuid}.json`, last. The commit record lists every
     part with its length, checksum, and operation count, and carries the transaction's
     filter deletes, settings, and synonym selection. The builder reads commit records in
     name order, which is commit order, and applies each transaction whole: all of it
     lands in one epoch, or, when it is rejected, none of it does.
   * **Segments.** A segment is a self-contained index over a set of documents, with its
     own term dictionary, postings, positions, fast values, vectors, document-store rows,
     permission index and groups, child map, and document ID map, over its own ordinal
     space (see [ordinals](formats/README.md#ordinals)). Segments are immutable and
     shared: an epoch that adds one delta segment references the existing base segment by
     identifier, so publishing an update never copies the base.
   * **Base and deltas.** An epoch has one base segment, built by a rebuild or a merge,
     plus zero or more delta segments, each built from a batch of transactions; a
     transaction too large for one delta epoch writes several. A base is split into
     several base segments when one would hold a vector matrix over 4 GB (see
     [step 5](#the-builder-loop)), or when a rebuild exceeds the builder's memory bound
     (see [bounded memory](#bounded-memory)). Queries search the base and every delta
     together, as one index. Ranking statistics in the manifest are unified across all of
     them, so relevance never depends on which segment a document landed in.
   * **Tombstones.** A replaced or deleted document stays in its segment, and a tombstone
     marks its ordinal as dead. A tombstone file holds one segment's dead ordinals as a
     bitmap (see [tombstones](formats/tombstones.md)), and the manifest maps each segment
     to its current tombstone file. When an epoch adds tombstones to a segment, it writes
     a new file for that segment holding the previous dead ordinals plus the new ones;
     segments it did not touch keep their previous file. An update is a tombstone on the
     old ordinal plus the new version in a delta segment. A delete is a tombstone alone,
     so a batch of only deletes publishes an epoch with no new segment.
   * **Document ID maps.** To tombstone the right ordinal, a builder must find where a
     document currently lives. Each segment's document ID map (see
     [document store](formats/document-store.md)) maps a document ID's hash to its ordinal
     and stored version; the builder searches every segment's map, skips tombstoned
     ordinals, and confirms the match against the stored ID.
   * **Delete versions.** A delete-versions file (see
     [document store](formats/document-store.md)) remembers recent ID deletes and filter
     deletes and their versions, so a delayed, older upsert cannot bring a deleted
     document back.
   * **The state object.** The builder's bookkeeping about commit records (the
     watermark, the commit records it has already handled near it, and the replace the
     base descends from) lives in a state object beside the manifest, which only builders
     and garbage collection read (see
     [the state object](formats/manifest.md#the-state-object)). Keeping it out of the
     manifest keeps the object every query worker reads small, however busy the index's
     inbox is.

### Durability order

Durability is structural: blocks first, log entry last. A builder writes every new object
to the durable tier, copies the objects that queries read to the serving tier and verifies
their checksums, and only then creates the commit-log entry that publishes them. A reader
that sees the entry can therefore read everything it references. Producers follow the same
order: every part first, the commit record last. A committed transaction is therefore
always in a committed epoch, still pending in the change folder, or rejected with a
quarantine report; there is no window in which it silently vanishes.

```text
producer ──► changes/{indexId}/parts/{beginKsuid}/00001.jsonl, 00002.jsonl, …
         ──► changes/{indexId}/commits/{commitKsuid}.json  (last)
                   │  (notification or poll is only a hint)
                   ▼
builder: list log ─► list pending commit records ─► claim epoch N + 1
                   │
                   ▼
         read the parts each commit record lists, by key, and verify them
                   │
                   ▼
         write segments and the epoch's other new objects (durable tier)
                   │
                   ▼
         copy what queries read to serving tier, verify checksums
                   │
                   ▼
         create log/{N+1}.json if absent ── exists? ──► abandon, start over
                   │
                   ▼
         readers list the log once per refresh interval and see epoch N + 1
```

## The commit log

An index's commit log is the folder `indexes/{indexId}/log/`. Entry `log/{epoch}.json` is
epoch N's manifest itself, written once with create-if-absent and never changed (see
[the manifest format](formats/manifest.md)). `{epoch}` is written as 12 zero-padded
decimal digits, so key order is numeric order. Epochs are numbered from 1 per index.

   * **The newest entry is the live epoch.** There is no separate head pointer. Readers
     list the log after the entry they hold, at most once per refresh interval, and take
     the newest (see [the reader protocol](query.md#reader-protocol)).
   * **Publishing is creating entry N + 1.** Exactly one writer can create it. A
     concurrent writer's attempt reports that the entry exists, and that builder's work
     starts over on top of the winner.
   * **Entries are permanent until collected.** Garbage collection deletes the entries of
     epochs outside the retention set, which never holds more than the newest 1,000
     entries, so a cold listing of the whole log is one or two pages (see
     [the retention set](garbage-collection.md#step-1-the-retention-set)). Rollback
     commits a copy of an earlier manifest as a new entry, so epoch numbers only ever
     grow.

Every write a builder makes goes through create with confirmation (see
[storage](storage.md#create-with-confirmation)): a create whose response was lost reports
`exists` on retry, so the writer compares the stored checksum with its own body's, and a
match counts as its own successful create.

**Why no head pointer.** A mutable head file advanced by compare-and-swap would work on
S3, but a local disk has no compare-and-swap on content, and a mutable pointer is the one
object caches must never hold. Time-sortable names for commits would not work either: two
writers mint two different names and both succeed, so the names give ordering but not
mutual exclusion. Sequential numbers created if absent give exactly one winner on every
backend that can create a file exclusively.

### Epoch kinds

Every manifest records its `kind`:

| Kind | Built from | Segments | State object |
| --- | --- | --- | --- |
| `rebuild` | A [replace](producers.md#replace) | One new base; all previous segments dropped | New: watermark, `recent`, `futureDated`, and `settingsThrough` updated as for a delta; `lastRebuild` = the replace's commit ID |
| `delta` | A batch of pending transactions | The previous segments, plus at most one new delta segment (several for a transaction over the epoch caps), with new tombstone files for touched segments | New: watermark, `recent`, `futureDated`, and `settingsThrough` updated |
| `merge` | The previous epoch's segments | One new base with tombstoned documents removed | The previous epoch's, reused unchanged |
| `rollback` | A copy of an earlier epoch's manifest | The earlier epoch's | New: a copy of the earlier epoch's, with `rebuildFloor` raised |
| `advance` | A batch whose transactions changed no segments or tombstones, or a rejected replace | The previous epoch's segments and tombstones, reused | New: watermark, `recent`, `futureDated`, and `settingsThrough` updated |

An `advance` epoch moves the watermark past transactions that were all stale, rejected,
deletes of unknown documents, or settings-only (a commit record with no parts and no
filter deletes). It writes a new delete-versions file if it recorded any deletes. A
rejected replace also commits an advance, which records it in `recent` like any other
rejected transaction. Committing an advance epoch, rather than nothing, is what keeps
those commit records from being re-read forever.

## Settings

An index's settings live in its manifest (`settings` holds only the values that differ
from the defaults). They change through the `settings` of a transaction's
[commit record](producers.md#the-commit-record), which `Transaction::set_settings` and
the `Producer::set_settings` shortcut write; a replace changes them the same way. A new
index starts from the defaults.

| Setting | Default | Allowed | Meaning |
| --- | --- | --- | --- |
| `refreshSeconds` | 60 | 1–900 | How often query workers re-list the commit log |
| `lagSeconds` | 300 | 120–3600, and at least `skewToleranceSeconds` + 60 | How far the [window](#the-window) reaches behind the watermark. May grow through any transaction; shrinking it requires a replace |
| `skewToleranceSeconds` | 60 | 0–300 | How far a producer's clock may be from true time, and how far a commit record's name may be ahead of its storage last-modified time |
| `rollbackSeconds` | 3600 | At least `refreshSeconds` + 960; at most 604800 | How long a superseded epoch stays restorable. The floor covers the longest time a reader can keep using a superseded epoch |
| `maxDeltaSeconds` | 600 | 60–840 | A delta within the epoch caps, an advance, or a rollback must commit within this long of claiming, which fits a 15-minute function host |
| `maxMergeSeconds` | 3600 | 60–21600 | A merge, a rebuild, or a delta of a transaction over the epoch caps must commit within this long of claiming |
| `orphanSeconds` | 7200 | At least twice the larger of `maxDeltaSeconds` and `maxMergeSeconds` | Age at which unreferenced objects may be deleted |
| `maxTransactionSeconds` | 86400 | 600–604800 | How long a transaction may stay open: a commit record whose commit time is more than this after its begin time is rejected, and the parts of a transaction never committed may be deleted once its begin time is older than this plus `orphanSeconds` |
| `changeRetentionDays` | 7 | A whole number of days whose length in seconds is at least max(`rollbackSeconds`, `maxTransactionSeconds`) + `lagSeconds` | How long applied commit records, their parts, and delete versions are kept |
| `maxOpsPerEpoch` | 50000 | 1000–1000000 | Operation cap for the transactions one delta epoch batches; it never splits a transaction |
| `maxBytesPerEpoch` | 268435456 | 16777216–4294967296 | Part byte cap for the transactions one delta epoch batches (256 MB by default; 16 MB to 4 GB); it never splits a transaction |
| `mergeDeltaCount` | 8 | 2–64 | Merge when the epoch has more delta segments than this |
| `mergeDeltaBytesRatio` | 0.25 | 0.05–2 | Merge when delta bytes exceed this fraction of base bytes |
| `mergeTombstoneRatio` | 0.2 | 0.05–0.9 | Merge when tombstoned documents exceed this fraction of all documents |
| `mergeFailureLimit` | 3 | 1–10 | [Failed claims](#failed-claims) tolerated: merge claims in 24 hours before merges are suspended, attempts at one delta epoch before its batch is halved, and attempts at one replace before it is rejected |

Integer settings take integers; the three ratios take any number in their range. With the
defaults, `changeRetentionDays` must be at least 2 (86,400 + 300 seconds); with
`rollbackSeconds` or `maxTransactionSeconds` at its maximum of 604,800, it must be at
least 8.

The reasons behind the constraints:

   * **`lagSeconds` ≥ `skewToleranceSeconds` + 60.** A producer must finish writing each
     commit record within `lagSeconds` − `skewToleranceSeconds` of naming it (see
     [the producer guarantee](#the-producer-guarantee)). The constraint leaves every
     producer at least 60 seconds.
   * **`rollbackSeconds` ≥ `refreshSeconds` + 960.** A query worker confirms its epoch at
     most once per refresh interval, and when the log cannot be listed it keeps serving
     its cached epoch for up to 15 minutes (900 seconds) past its refresh time (see
     [the reader protocol](query.md#reader-protocol)). The remaining 60 seconds cover
     queries in flight. An epoch superseded less than that long ago may still be in use,
     so its log entry should survive.
   * **`maxDeltaSeconds` ≤ 840.** A delta must fit, with time to spare for the commit, in
     a function host with a 15-minute limit.
   * **`orphanSeconds` ≥ twice the larger build limit.** A builder must commit within its
     build limit or abandon, so every object an in-progress build has written is younger
     than its build limit. Doubling it gives a wide margin before garbage collection may
     treat an unreferenced object as abandoned.
   * **`maxTransactionSeconds` bounds open transactions.** Nothing references the parts
     of a transaction that was abandoned or whose producer crashed, and garbage
     collection can tell them from an open transaction's parts only by age. A transaction
     has `maxTransactionSeconds` to commit, and its commit record has `orphanSeconds` more
     to land before collection may delete its parts. A commit record that lands later
     still is rejected, naming the missing part; it is never applied in part.
   * **`changeRetentionDays` × 86,400 ≥ max(`rollbackSeconds`,
     `maxTransactionSeconds`) + `lagSeconds`.** A rollback restores an older watermark,
     and the next build re-applies every transaction in the restored window. A transaction
     may commit up to `maxTransactionSeconds` after it began, and its upserts, versioned
     by default at its begin time, must still meet every delete recorded since. Garbage
     collection never deletes a commit record or its parts inside a remaining epoch's
     window, and the retention period keeps delete versions long enough for both.
   * **`lagSeconds` only grows through an ordinary transaction.** A shorter window could
     skip a commit record a producer is still writing under the old, longer promise. A
     replace carries the index's whole content from the source, which already reflects
     any earlier transaction a shorter window could skip, so it may shrink the window.

### Settings-change validation

A settings change is validated as a whole. The builder starts from the current effective
settings, applies every value the change names, and checks every row of the table above
against the resulting set, including the cross-setting constraints. If any value is
unknown, of the wrong type, or out of range, or any constraint fails, the builder rejects
the whole transaction, replace or not (see [quarantine](producers.md#quarantine)). A
change takes effect from the epoch after the one that applies it, so the epoch that
applies a change was built entirely under the old values.

A replace carries the current settings forward and applies only the values its commit
record names.

### Settings order

A transaction's settings, and its [synonym set](synonyms.md) selection, apply only when
its commit record's name sorts after the state object's `settingsThrough`, the last commit
record whose settings were applied. Every epoch that applies transactions, a delta or a
rebuild, sets `settingsThrough` to the greatest commit record it applied whose settings it
applied. A commit record whose name sorts at or before `settingsThrough` has its settings
skipped (and counted as `settingsSkipped` in the build record); its operations still go
through the version rule as usual.

This keeps settings changes in commit order, like everything else, and makes replays
safe. After a rollback, `settingsThrough` moves back with the restored settings, so the
replay re-applies exactly the settings changes made since.

## The watermark

Commit records are named with KSUIDs (see [identifiers](formats/README.md#identifiers))
minted at commit time, so listing `changes/{indexId}/commits/` returns them in name order,
which is commit order by the producers' clocks. The state object's `watermark` is the
greatest commit record the index has applied. But a producer can name a commit record,
stall, and finish writing it after a builder has listed later ones, so a builder cannot
simply list after the watermark. It re-lists a window behind the watermark and remembers
what it has already handled in that window.

Parts play no role here. They are written before their commit record, while the
transaction is open, and a builder reads them only by the keys a commit record lists; it
never lists a parts folder.

### The window

Every rule about which commit records a builder reads, remembers, or keeps uses one
predicate. Write ts(*x*) for the timestamp of KSUID *x*, in seconds. For a manifest *m*,
with its own effective `lagSeconds` *L* and `skewToleranceSeconds` *S*, the window start
is:

```text
W(m) = ts(watermark of m) − L − S
```

A commit record *c* is **in-window** for *m* when ts(*c*) ≥ W(*m*).
[The producer guarantee](#the-producer-guarantee) below explains why the window reaches
back *L* + *S*.

### The rules

   * **Pending.** A commit record is pending against manifest *m* when it is in-window
     for *m* and in neither `recent` nor `futureDated`.
   * **Listing.** A builder finds pending commit records by listing
     `changes/{indexId}/commits/`, starting after the greatest possible KSUID with
     timestamp W(*m*) − 1 (that timestamp followed by 16 bytes of `0xFF`), and following
     `next_start_after` until the listing is complete.
   * **Future-dated commit records.** A commit record *c* is future-dated when ts(*c*) is
     more than *S* ahead of its own storage last-modified time, which the listing
     returns. The check uses storage time, not the builder's clock, so every builder
     reaches the same answer. A future-dated commit record's transaction is rejected, and
     the record is recorded in `futureDated` instead of `recent`. It never becomes the
     watermark, and it is never pending again.
   * **The watermark.** The new watermark is the greatest of the previous watermark and
     every commit record the epoch took that was not future-dated.
   * **Remembered commit records.** After each epoch, the `recent` list in the new
     manifest *m*′'s state object holds exactly the commit records whose transactions
     *m*′ or an earlier epoch applied, rejected for any reason but future dating, or
     found stale, that are in-window for *m*′. Its `futureDated` holds exactly the
     future-dated commit records seen so far that are in-window for *m*′. Both lists
     therefore shed names as the watermark advances, and neither grows without bound.

Because a delta reads pending commit records in name order and stops at a cap, every
pending commit record it leaves behind sorts after the new watermark, so it stays pending
for the next epoch.

**Why the watermark needs no advance limit.** The future-dated check bounds every
watermark by storage time. A commit record *w* that became the watermark passed the
check, so ts(*w*) ≤ LM(*w*) + *S*, where LM is the storage last-modified time, and LM(*w*)
is earlier than the listing that returned *w*. No producer's clock, however fast, can push
the watermark more than *S* ahead of storage time.

### The producer guarantee

With every producer's clock within *S* of true time, a commit record whose upload
completes within *L* − *S* of its naming (in true elapsed time) is never skipped. The
argument, taking storage time as true time:

```text
c is named at true time t, so ts(c) ≥ t − S, and is visible by v ≤ t + L − S.
A builder that lists before v chooses its new watermark w from records it listed,
   so LM(w) < v, and w passed the future-dated check, so ts(w) ≤ LM(w) + S < v + S.
Then W = ts(w) − L − S < v − L ≤ t − S ≤ ts(c).
So c is in-window for every manifest whose watermark was chosen before c was visible,
   and no builder has handled it, so it is pending for the first builder that lists it.
That builder applies it, or leaves it behind a cap, still pending.
```

Producers enforce the bound themselves: the library mints the commit KSUID immediately
before writing the commit record, and stops retrying at a client-side deadline (see
[naming and timing rules](producers.md#naming-and-timing-rules)). The bound covers only
the commit record. Parts are written before it, while the transaction is open, and only
`maxTransactionSeconds` bounds them. Storage records when an upload started, not when it
completed, so neither builders nor the collector can detect a late completion afterward.
Garbage collection reports commit records whose upload *started* after the producer's
deadline, as a best-effort signal (see
[garbage collection](garbage-collection.md#step-5-commit-records-and-their-parts)).

## Claims

A claim reserves the right to build epoch N. It is the object
`indexes/{indexId}/claims/{epoch}-{attempt}.json`, where `{epoch}` is 12 zero-padded
digits and `{attempt}` is 3 zero-padded digits, numbered from `000`:

```json
{ "builder": "build-7f3a", "nonce": "9b2e41c07d5a3f68", "kind": "delta" }
```

| Key | Meaning |
| --- | --- |
| `builder` | The claiming builder's identifier, unique to one builder invocation; the committed manifest's `builder` repeats it |
| `nonce` | Random hexadecimal, so two builders' claims never have the same bytes and create with confirmation can never mistake another builder's claim for its own |
| `kind` | The kind of epoch being built: `delta`, `merge`, `rebuild`, or `rollback`. A delta claim may commit an `advance` epoch, and so may a rebuild claim, for a rejected replace |
| `rebuild` | For a rebuild claim, the commit ID of the replace it applies or rejects |
| `transaction` | For a delta claim of a [transaction over the epoch caps](#the-builder-loop), its commit ID; absent otherwise |
| `maxTransactions` | For a delta attempt with a [halved batch](#the-builder-loop), the most transactions it takes; absent otherwise |
| `first` | With `maxTransactions`, the first pending commit record when the attempt claimed |

**Leases.** A claim's age is the builder's clock minus the claim's storage last-modified
time. Every age a builder uses has this form, local clock minus storage time, so no
builder ever compares its clock with another builder's. A claim's lease is its kind's
build limit plus 300 seconds:

| Claim kind | Build limit | Lease |
| --- | --- | --- |
| `delta` without `transaction`, `rollback` | `maxDeltaSeconds` | `maxDeltaSeconds` + 300 |
| `delta` with `transaction`, `merge`, `rebuild` | `maxMergeSeconds` | `maxMergeSeconds` + 300 |

The extra 300 seconds absorb skew between a builder's clock and the storage clock, and the
time a commit takes. A builder that holds a claim gives up at its build limit (see step 8
of [the builder loop](#the-builder-loop)), so by the time another builder may take over,
the first has stopped.

**Claiming.** To claim epoch N, a builder lists the claims with prefix `{epoch}-`:

   * If there are none, it creates attempt `000`.
   * If the newest attempt is younger than its lease, another builder is working, so it
     exits, except as step 4 allows a merge- or rebuild-capable host to wait for a delta.
   * Otherwise it creates the next attempt.
   * Every create uses create with confirmation. If another builder's claim already exists
     at that name, it exits.

A builder that finds attempt `999` expired does not claim; it reports the failure in its
build record and exits, because a thousand failed attempts at one epoch need an operator.

A claim avoids duplicate work; it is not what makes commits safe. A builder whose lease
expired can still finish, and it simply loses at commit.

**Deadlines.** A builder's deadline is its build limit, measured from its claim's
last-modified time. Every retry it makes, including the retries inside create with
confirmation, stops at the deadline, and it checks the deadline before every copy to the
serving tier and before the commit. Committing within the deadline keeps every object the
builder wrote younger than `orphanSeconds` until the commit. A builder paused past its
deadline (a frozen process, say) is still safe: garbage collection deletes an unreferenced
object only once some later log entry exists, so by then the paused builder's epoch number
is taken and it can only lose (see
[data objects](garbage-collection.md#step-3-data-objects)).

### Failed claims

A claim counts as **failed** only when a later attempt exists for its epoch, or when its
epoch's log entry, or a garbage-collection marker for that epoch, names a different
builder. A claim with neither may belong to a builder that is about to commit, so it is
never counted. Failed claims drive three rules, each limited by `mergeFailureLimit` and
each counted over claims less than 24 hours old: merge suspension and replace rejection
(step 3 of [the builder loop](#the-builder-loop)), and batch halving for deltas (step 5).

## The version rule

The highest version wins, whatever order transactions are applied in. Every operation in
a part carries an explicit `version` (the library writes the default, the transaction's
begin time, when the caller gives none; see [versions](producers.md#versions)), and so
does every filter delete, so the builder never applies a default of its own.

The builder decides each operation by comparing its version with the document's stored
version: the version in its live ID-map entry (see
[the document ID map](formats/document-store.md)), or else its version in the epoch's
delete versions. An operation applies only when its version is strictly greater than the
stored version, so a duplicate transaction or a replayed one applies nothing. A
transaction holds at most one operation per document. Among operations on the same
document in the transactions of one batch, the highest version wins. At equal versions a
delete beats an upsert, and between two upserts the later commit wins: the one whose
commit record has the greatest name. Then:

   * An applied upsert tombstones the document's old ordinal, if it has one, and adds the
     new version to the delta segment.
   * An applied delete tombstones the old ordinal and records the delete's version.
   * A delete of an unknown document records its version, so a delayed older upsert cannot
     resurrect it.
   * Operations that lose are counted as stale and skipped.

**Deletes before upserts.** Within one transaction, every delete (its ID deletes, its
filter deletes, and a replace's implicit delete of everything) is evaluated against the
index as it was before the transaction, including the effects of earlier transactions in
the same batch; then the transaction's upserts apply. A transaction's deletes never remove
its own upserts (see [deletes before upserts](producers.md#deletes-before-upserts)).

**Filter deletes.** A [filter delete](producers.md#filter-deletes) at version *v* removes
every document that matches its filters and whose stored version is less than *v*;
documents at or above *v* are untouched. The filters are evaluated on the documents' fast
keyword values, as query filters are. The builder then remembers the filter delete, as it
remembers an ID delete's version: an upsert in a later-applied transaction whose own
document matches the filters, and whose version is less than *v*, is stale and skipped.
The rule is the same whichever is applied first, so the highest version wins either way:
an older upsert applied before the filter delete is removed by it, and one applied after
is skipped. Unlike an ID delete, a filter delete does not win a tie: it removes only
versions less than its own, so an upsert at exactly *v* applies. A replace's implicit
delete is a filter delete that matches every document at the replace version.

**Where deletes are remembered.** Both kinds live in the epoch's delete-versions file (see
[delete versions](formats/document-store.md#delete-versions-bsdv)): an ID delete as its
document ID, version, and deletion time, and a filter delete as its filters, version, and
deletion time, the deletion time taken from the builder's clock. Every epoch whose
remembered deletes changed writes a new file that keeps only entries younger than
`changeRetentionDays`, whichever kind they are. A rebuild always writes one: it carries
the parent's entries forward and adds the replace's own deletes. Other epochs, such as
merges, carry the parent's file over unchanged, and a rollback keeps the file of the
epoch it restores. The retention period covers every
transaction that may still be applied (see [settings](#settings)), so a filter delete is
remembered as long as an upsert it must stop can arrive.

**The producer contract for equal versions.** A producer must never send two different
bodies for one document with the same version. The library rejects the same document ID
twice in one transaction, and the tie-break above is the deterministic rule within one
batch only. Across batches, an upsert whose version equals the stored one is stale and
skipped, so if a producer does send two different bodies at one version, which body
survives is unspecified: it can depend on how the builder happened to batch the
transactions. A producer that changes a document gives the change a higher version.

**Why strictly greater, and why a delete wins at equal versions.** Strictly greater makes
every operation idempotent: applying the same transaction twice, applying a producer's
second copy of it, or replaying transactions after a rollback can never change a document
twice or overwrite a newer one. A delete wins a tie because the two possible mistakes are
not symmetric: a document wrongly kept may expose content its owner removed, while a
document wrongly deleted is restored by the producer's next upsert with a higher version.

## The builder loop

One builder invocation builds one index, and may commit several epochs before it exits.

   1. **Read the log.** List `log/` on the durable tier, following `next_start_after`
      until the listing is complete, and read the newest entry, epoch N, and its state
      object. An empty log means the index does not exist yet; then only a replace can
      create it, as epoch 1, and any other transaction pending before the first replace is
      rejected, since there is no schema to validate it against.

   2. **List the pending transactions.** List the pending commit records (see
      [the watermark](#the-watermark)) and read each one. Commit records are small, and
      they hold everything the next two steps need: each transaction's kind, and the
      operation counts and byte lengths of its parts.

   3. **Choose the work.** In this order:

      * **A replace first in line.** If the first pending transaction is a replace, the
        next epoch is a rebuild of it. If `mergeFailureLimit` or more rebuild claims
        naming it have [failed](#failed-claims), or, in a stored-task mode, any task of
        its job has `mergeFailureLimit` [failed attempts](#attempts-and-rejection), the
        builder rejects it instead of building it (step 5). While a stored-task job is
        [in progress](#jobs-in-progress), the builder continues it and starts no merge.
      * **A due merge.** Otherwise, if a merge trigger holds, the next epoch is a merge,
        even when transactions are pending, so sustained writes cannot starve merges.
        While a merge's stored-task job is in progress, the builder continues it and
        starts no delta.
      * **Pending transactions.** Otherwise, if transactions are pending, the next epoch
        is a delta: of a batch of them, or, when the first one alone exceeds the epoch
        caps, of that transaction alone (step 5). If no merge is due and nothing is
        pending, exit.

      The merge triggers, evaluated on epoch N:

      * the epoch has more than `mergeDeltaCount` delta segments;
      * the delta segments' bytes (from the manifest's object tables) exceed
        `mergeDeltaBytesRatio` times the base segments' bytes;
      * the tombstoned documents exceed `mergeTombstoneRatio` times all documents (the sum
        of the segments' `docCount`).

      * **Merge suspension.** When `mergeFailureLimit` or more merge claims, for any
        epoch, have [failed](#failed-claims) within the last 24 hours, or when a task of
        the merge job on epoch N has `mergeFailureLimit`
        [failed attempts](#attempts-and-rejection), merges are suspended. While they are,
        deltas proceed, the build records report the stuck merge (`merge.triggered`), and
        no merge is attempted until those claims age out, the next epoch starts a new
        merge job, or an operator runs one. A merge whose claims always fail therefore
        blocks deltas at most `mergeFailureLimit` times a day.

   4. **Check the host, then claim.** A host declares which kinds it can run and how much
      time it has left.

      * **A host that cannot run the chosen kind** within that kind's build limit runs a
        delta instead when one is possible (transactions within the caps are pending
        before any replace or transaction over the caps), and otherwise exits; a host that
        can, such as a container task started by the scheduled sweep, runs the merge, the
        rebuild, or the delta of a transaction over the caps. Checking before claiming
        means a function host never takes a merge claim it cannot finish, which would
        count toward merge suspension.
      * **Back-pressure.** A host that cannot run merges refuses to build a delta once
        epoch N has 2 × `mergeDeltaCount` or more delta segments, and exits with outcome
        `backPressure`. Freshness then degrades until a merge-capable host runs the merge,
        rather than the deltas piling up without bound.
      * **Waiting for a delta.** A merge- or rebuild-capable host that finds a delta claim
        held for epoch N + 1 waits for it instead of exiting: it polls the log and the
        claims at most every 30 seconds, for at most `maxDeltaSeconds` + 300 seconds (the
        delta's lease), and then returns to step 1. Without this, function hosts running
        back-to-back deltas could keep a due merge from ever finding the next epoch
        unclaimed.

      Then claim epoch N + 1, recording the kind (see [claims](#claims)). If the claim
      fails, exit. A rebuild or merge in the `serial` or `parallel` mode, and a delta of
      a transaction over the caps, run their stored tasks first and claim only to commit
      (see [rebuild modes](#rebuild-modes)).

   5. **Build the epoch's content.**

      * **Reading a transaction.** For every transaction an epoch takes, in commit order,
        the builder checks the commit record: its `format` is one it knows, its schema is
        the epoch's (`schemaHash` equals the manifest's, or a replace carries its own
        `schema`), its commit time (the commit KSUID's timestamp) is at most
        `maxTransactionSeconds` after its begin time (the begin KSUID's timestamp), its
        settings pass [validation](#settings-change-validation), and its `synonyms`, when
        it names a set, names one that parses, found at
        `indexes/{indexId}/synonyms/{sha256}.json` or else at
        `changes/{indexId}/synonyms/{sha256}.json`
        ([synonyms](synonyms.md#configuring-an-index)). It then reads each part the
        record lists, by key, from `changes/{indexId}/parts/{begin}/`, verifying
        its length and checksum, that it holds the operation count its entry states, and
        that every line passes [validation](producers.md#validation). Any failure rejects
        the whole transaction: the builder writes a quarantine report (see
        [quarantine](producers.md#quarantine)), naming the part when one is at fault,
        applies none of it, and treats it as applied. A missing or truncated part rejects
        the transaction the same way.
      * **Rebuild (a replace):** read the replace as above, against its own schema. Its
        deletes are evaluated against epoch N: its implicit filter delete at the replace
        version removes every document whose version is less than the replace version,
        and its ID deletes and other filter deletes apply as in a delta. The documents
        left, the survivors, are those that other transactions wrote with versions at or
        above the replace version; the builder reads them back from their segments'
        [source rows](formats/document-store.md#source-rows), as a merge does, and
        analyzes them under the replace's schema. A survivor that does not validate
        against a new schema is dropped: the rebuild leaves it out of the new base, as if
        it had never survived, and lists its ID in the build record's `droppedSurvivors`,
        so its producer can send it again under the new schema. **Planned, not built:**
        also listing it in the new state object's `dropped`, which the replace's
        [status](producers.md#status) would report. The replace's upserts then apply by
        the version rule, against the remaining survivors and the carried-forward delete
        versions, so no document is left in whose version is not greater than its delete
        version. The builder builds the base segments from the result, streaming the
        parts and the survivors as [bounded memory](#bounded-memory) describes, in the
        configured [rebuild mode](#rebuild-modes). The epoch sets `kind` = `rebuild`, the
        replace's schema and analysis fingerprints, the settings described in
        [settings](#settings), and a new state object with the watermark, `recent`,
        `futureDated`, and `settingsThrough` updated as for a delta, and `lastRebuild` =
        the replace's commit ID. It carries the
        previous epoch's delete versions forward
        and adds the replace's own, so a delayed upsert of a document deleted before the
        replace, or older than the replace version, cannot bring it back. Operation caps
        do not apply.
      * **Rejecting a replace:** a replace that fails the checks above, or that has failed
        to build too often (step 3), is rejected like any transaction: the builder writes
        a quarantine report naming it, and the failing part when there is one, and
        commits an `advance` epoch that records it in `recent`, so it is never retried.
      * **Merge:** combine the epoch's segments into base segments, dropping tombstoned
        documents and recomputing the vector partitions (which also rebalances them as the
        corpus drifts); reuse the previous state object and delete versions unchanged. A
        merge reads each live document back from its segment's
        [source rows](formats/document-store.md#source-rows) and builds the new base with
        the same segment writer as a rebuild, so every impact and statistic is computed
        from scratch. Vector rows are copied, not recomputed: a row's sign signature and
        int8 rescore components depend only on its own vector, so the copy is exact, and
        only the partitioning is redone. It runs in the configured
        [rebuild mode](#rebuild-modes), as a rebuild does.
      * **Delta:** take pending transactions in commit order, always at least one whole
        transaction, adding transactions while the totals of their parts' `operations`
        and `bytes`, from the commit records, stay within `maxOpsPerEpoch` and
        `maxBytesPerEpoch`. A batch stops before a replace and before a transaction over
        the caps, each of which is built alone. The caps never split a transaction: a
        transaction lands wholly in one epoch. Read each transaction as above, then apply
        it, its deletes first and then its upserts, by the version rule. Settings changes
        from the batch's commit records are validated, applied in
        [commit order](#settings-order), and recorded in the new manifest.
      * **A transaction over the caps:** when the first pending transaction alone exceeds
        `maxOpsPerEpoch` or `maxBytesPerEpoch`, the epoch is a delta of that transaction
        alone. It is built with the stored tasks of the `parallel`
        [rebuild mode](#rebuild-modes): its deletes are evaluated against epoch N, and its
        winning upserts are written as new delta segments, each within the same bound a
        rebuild's base segments use. It must commit within `maxMergeSeconds` of claiming,
        so it runs only on a host that can run merges (step 4), and its claim is a delta
        claim naming the transaction (see [claims](#claims)).
      * **Halving a poison batch:** a delta batch can fail every time, for example because
        one transaction exhausts memory. When `mergeFailureLimit` or more delta attempts
        at epoch N + 1 have [failed](#failed-claims), the next attempt halves its batch:
        it records in its claim `maxTransactions`, half the previous failed attempt's
        `maxTransactions` (or, when that attempt had none, half the number of
        transactions the batch would take), rounded down, and at least 1, plus `first`,
        the first pending commit record. Halving halves the number of transactions, never
        a transaction. When `mergeFailureLimit` attempts with `maxTransactions` 1 and the
        same `first` have failed, the next attempt rejects that transaction with reason
        `build failure` and treats it as applied, so the index moves on. The same holds
        for a transaction over the caps, whose attempts are delta claims naming it, and
        which is also rejected once any of its stored tasks has `mergeFailureLimit`
        [failed attempts](#attempts-and-rejection). The next epoch starts again with full
        caps.

      * For every kind, the builder recomputes the manifest's statistics from the segment
        entries, as [the manifest format](formats/manifest.md) specifies.
      * **Common words.** A base segment, from a rebuild or a merge, chooses the common
        words of each [pair variant](ranking.md#pair-terms) from its own documents, so
        the list follows the corpus as it drifts, and indexes its pair terms with them. A
        delta reuses the epoch's first base segment's list, so its pair terms line up with
        the base's. Each segment records the list it used in its entry's `pairWords`.
      * **Segment size.** Every object is written with a single create, and the formats
        keep objects far below S3's 5 GB single-upload limit (see
        [storage](storage.md#s3-adapter)). The one structure that could approach it is a
        vector matrix, so a rebuild or merge whose base would hold a single vector matrix
        over 4 GB writes the base as several base segments, each under the limit. A delta
        within the caps never needs to split: its matrices are smaller than its parts,
        which `maxBytesPerEpoch` caps at 4 GB. A transaction over the caps writes several
        delta segments under the same bound as a rebuild.
      * **Term-key salt.** Term keys hash each key input with the index-wide salt (see
        [term keys](formats/README.md#term-keys)), and a builder can detect a collision
        only among the key inputs of the segment it is writing, since other segments store
        only hashes. A rebuild, which holds every token of the index, uses the smallest
        salt, counting from 0, under which the new base has no collision. A delta or merge
        never changes the salt, because its keys must line up with the other segments'. A
        delta that finds a collision among its own key inputs commits anyway, and so does
        any undetectable collision with another segment: the two tokens share one posting
        list in that segment, so a query for either also matches the other's documents
        there. The build record reports the collisions found (`termKeyCollisions`), so the
        deployment can commit a replace. A collision is a relevance blemish, never
        a safety problem: permissions never use term keys, engine variants such as indexed
        keywords are only prefilters, and every candidate is still checked against its
        segment's permission index and its own fast values. It is also rare: about *n*(*n*
        − 1) / 2⁶⁵ for a segment of *n* distinct key inputs, which as arithmetic is about
        2.4 × 10⁻⁷ for 3,000,000 inputs, and about *d* · *n* / 2⁶⁴ for a delta of *d* new
        inputs against *n* existing ones, about 1.6 × 10⁻⁹ for 10,000 against 3,000,000.
      * **Shared dictionary.** A rebuild or merge then merges its new segments'
        dictionaries, term by term, into the epoch's
        [shared dictionary](formats/lexical.md#shared-dictionary-bssd), two more objects
        under `shared/{ksuid}/`, a folder named by a fresh KSUID, that step 7 writes and
        mirrors with the rest. It reads each
        segment's dictionary from the epoch's unwritten objects, or from storage for the
        segments that stored rebuild tasks already wrote, in runs of whole blocks, with
        the next run's read started while the current one is merged.

   6. **Apply the version rule.** Decide every operation by
      [the version rule](#the-version-rule): tombstone replaced and deleted ordinals, add
      applied upserts to the delta segment, record delete versions, and count losers as
      stale.

   7. **Write and mirror.** The epoch's objects are its segments' files and its
      [objects outside segments](formats/manifest.md#objects-outside-segments), one list
      that this step, the manifest's `objects` table, and garbage collection share. Write
      the new ones to the durable tier with create with confirmation: the new segment
      objects, tombstone files under `tombstones/{ksuid}/{segmentId}.roar`, a new
      delete-versions file under `deletes/{ksuid}.bin` whenever recorded deletes changed,
      a new state object under `state/{ksuid}.json` whenever the state changed, for a
      rebuild or merge the shared dictionary under `shared/{ksuid}/`, and a synonym set
      the epoch is the first to name, copied from `changes/{indexId}/synonyms/` to
      `synonyms/{sha256}.json` unless the index tree already holds it. An epoch whose
      transactions neither set nor clear the synonym selection names its parent's set,
      carrying the `synonyms` hash and the set's `objects` entry forward. Each object
      but the synonym set, which its content names, is named by a fresh KSUID (the
      segment identifier, or the tombstone folder, delete-versions, state, and shared
      dictionary names), so no two attempts at an epoch ever share a name, and a losing
      attempt's objects never collide with a winner's. A create that still reports
      `exists` after confirmation, meaning the name holds bytes this attempt did not
      write, abandons the epoch, as in step 8. The delete-versions file keeps only entries
      younger than `changeRetentionDays`. Then, checking the deadline before each copy,
      copy to the serving tier every new segment object except the source rows under
      `src/`, and every object of the list marked for the serving tier that the parent
      epoch does not name (new tombstone files, a new shared dictionary, and a synonym set
      the epoch is the first to name), and verify that each copy's checksum matches the
      durable original; a mismatch abandons the epoch. Source rows, delete-versions
      files, and state objects stay on the durable tier only, because only builders and
      the collector read them. Any epoch other than a rebuild or merge names its parent's
      [shared dictionary](formats/lexical.md#shared-dictionary-bssd) unchanged.

   8. **Commit.** If the deadline has passed (more than the kind's build limit since the
      claim's last-modified time), abandon the epoch. Otherwise create `log/{N+1}.json`
      with create with confirmation. If the batch changed no segments or tombstones, the
      entry is an `advance` epoch that reuses epoch N's segments and tombstones. If
      another manifest already holds that number, another builder committed first: abandon
      this epoch's objects, which garbage collection removes once they are older than
      `orphanSeconds`, and return to step 1. An epoch abandoned in step 7 is handled the
      same way. Abandoned work is never patched onto the
      winner, because the winner may have applied the same transactions or changed the
      documents this build touched.

   9. **Repeat.** Return to step 1, so one invocation keeps building while pending
      transactions or due merges remain.

Every attempted or committed epoch produces one build record (see
[observability](observability.md)) with an outcome of `committed`, `nothingPending`,
`claimHeld`, `commitLost`, `abandonedTimeout`, `backPressure`, `inProgress` (a stored-task
job stopped with tasks left; see [rebuild modes](#rebuild-modes)), or `failed`.

### Where builds run

Commit-record notifications (storage events on `changes/{indexId}/commits/`, a
file-system watcher, or a poller) wake builders, and a slow scheduled sweep wakes every
index in every mode (see [run modes](run-modes.md)). Parts being written wake nothing.
Notifications are only hints; a builder always lists the window behind the watermark, so a
lost notification delays a build and a duplicated one wastes an invocation, but neither
loses or repeats a transaction. Deltas within the epoch caps fit a function host. Merges,
rebuilds, and transactions over the caps run on a host that can hold one for
`maxMergeSeconds`, such as a container task the sweep starts, or as stored tasks on a
function host whose coordinator yields between stages (see
[rebuild modes](#rebuild-modes)).

### Bounded memory

A rebuild never holds its whole replace in memory. A large replace would need more memory
than a function host has, and its parts are already split into files that can be read one
at a time. So a builder streams the parts in order, a few read ahead, together with the
survivors, in a fixed number of passes:

```text
pass 1   winners: for each document ID, the operation or survivor that wins by the
            version rule
pass 2   statistics: over the winning upserts that survive the delete versions, count the
            batch's document count, child count, each text variant's total length and
            non-empty units, and each term's document frequency; then choose each pair
            variant's common words from those frequencies
pass 3   pair statistics (only when the schema has a pair variant): count each pair term's
            document frequency and each pair variant's lengths, using those common words
pass 4   write: collect winning documents in order until they reach max_segment_units
            units (documents plus children), write them as one base segment, and repeat
```

   * **Survivors stream too.** The survivors are read from epoch N's source rows one
     segment at a time, as a merge reads them, and take part in every pass as upserts at
     their stored versions.
   * **One set of statistics.** Every base segment of the rebuild computes its BM25
     impacts from the whole batch's statistics, not its own, the way a delta uses its
     parent's, so a document scores the same whichever segment it lands in. Every segment
     records the same common words.
   * **Bit-for-bit only within a segment.** Each segment still quantizes impacts against
     its own largest score, so the same document's score can differ from a one-segment
     build by up to the quantization step. Ranking statistics are unified; quantization
     is per segment, as it already is between a base and its deltas.
   * **The bound is a host setting.** `max_segment_units` is a builder option, not an
     index setting, because it depends on the host's memory rather than on the index. A
     builder with more memory writes fewer, larger segments of the same index. Units only
     approximate what a write holds: its memory follows the segment's token occurrences
     and distinct terms, so a corpus of long passages, or one with a large vocabulary,
     needs a lower bound than one of short passages on the same host. The write keeps
     occurrences in a few flat arrays and no object per term, so a large vocabulary costs
     little beyond the occurrences themselves.
   * **Collisions restart the write.** A term-key collision found while writing any
     segment restarts pass 4 with the next salt, since all of an epoch's segments share
     one salt; passes 1 to 3 do not depend on the salt.
   * **Transactions over the caps stream the same way.** A delta of a transaction over the
     epoch caps streams its parts through the winners and write passes and writes delta
     segments under the same bound; like any delta, it scores with its parent's
     statistics and the base's common words, so it needs no statistics passes.
   * **What it costs.** The parts are read three or four times. Rebuilds are rare, and a
     part is read sequentially, so the extra reads cost far less than the memory they
     save. The statistics hold one count per distinct term, which grows with the
     vocabulary, not with the batch.
   * **Merges stream the same way.** A merge reads its input segments' live source rows
     one segment at a time instead of a replace's parts, runs the statistics passes over
     them, and writes base segments under the same bound, so merging a base that was
     split for memory never rebuilds it as one oversized segment. A merge keeps the
     epoch's salt.

### Rebuild modes

A function host limits how long one invocation runs, and a rebuild of a large index takes
longer than that: each slice of `max_segment_units` units takes about the same time to
write whatever the index's size, so a rebuild's time grows with its number of slices, and
so does a merge's. A replace is how a rebuild is requested, and the builder option
`rebuild_mode` picks how its rebuild, and every merge, fits the host:

| Mode | How the rebuild runs | Use it when |
| --- | --- | --- |
| `single` | The four passes in one invocation, holding nothing between passes but the counts (the default) | The host has no time limit, or the index rebuilds well within one |
| `serial` | Stored tasks, one at a time; an invocation starts tasks until `rebuild_budget_millis` has passed, then returns `inProgress`, and the next invocation continues | The host has a time limit and the rebuild can take as many invocations as it needs |
| `parallel` | Stored tasks, every task of a stage at once, through the host's `run_rebuild_tasks` hook, a method of its `BuilderHost` (each task runs as `Engine::run_rebuild_task` on any worker); without that hook, counting tasks run a few at a time in the builder itself and write tasks one at a time, since each holds a slice in memory. The `quarry` command's `--rebuild-workers` option runs that many tasks at once | The rebuild should finish quickly, and the host can run many workers |

Every mode builds the same index: the same documents in the same segments, at the same
ordinals, scored with the same statistics, so a deployment can change modes between
rebuilds, or in the middle of one. A merge in any mode writes the segments one pass over
epoch N's segments would: the same documents in each, and, given the same segment
identifiers, which are fresh KSUIDs and also seed the vector partitioning, the same
bytes.

A delta of a transaction over the epoch caps uses the same stored tasks, always as in
`parallel` mode, and skips the statistics and pairs stages (see
[bounded memory](#bounded-memory)): its write tasks write delta segments, and its commit
commits a delta epoch.

A merge uses the same stored tasks without the scan stage, because it takes every live
document of epoch N and has no version rule to apply. Its statistics tasks, one per
segment of epoch N, also list each live document's ordinal and units, and the plan cuts
slices from those lists. Its write tasks write base segments at epoch N's salt, and its
commit commits a merge epoch, carrying the parent's state object and delete versions. A
host that cannot merge in one process runs the tasks of a merge in `single` mode as in
`parallel` mode.

```text
scan        one task per 64 parts: list every operation's ID, version, kind, position,
               and units; for a rebuild, one task per segment of epoch N also lists
               the survivors; a merge has no scan
plan        once every scan is stored: pick each document's winning upsert (the version
               rule, then the delete versions), and cut slices where the running unit
               count reaches max_segment_units, in part and operation order; for a
               merge, once every statistics task is stored, cut every live document,
               in segment and ordinal order
statistics  one task per 64 parts, and per segment's survivors: count the range's winning
               documents (pass 2); for a merge, one task per segment of epoch N counts
               and lists its live documents
pairs       only with a pair variant: once the summed statistics choose the common words,
               one task per 64 parts, and per segment's survivors, counts the range's
               pair terms (pass 3)
write       once every count is stored and summed: one task per slice writes its
               segment with the summed counts and the current salt, to both tiers
commit      once every slice is written: claim the epoch and commit it, adopting the
               slices' segments as they are; garbage collection deletes the job's folder
```

   * **Tasks are idempotent.** A task's output is a function of the transaction, of the
     epoch it is built on, and of earlier stages' outputs, stored with create-if-absent in
     the job's folder ([the job folder](#the-job-folder)). A task that runs twice, on two
     workers, or again after a crash, changes nothing; when two write tasks race, the
     first stored output wins and the other's segment is never referenced.
   * **Counts sum.** Each counting task stores its range's counts, and the builder sums
     them. Sums do not depend on order, so the summed counts are the counts a single pass
     would make.
   * **No claim until the end.** Tasks run before any claim, because computing an output
     twice is harmless. Only the commit claims the epoch, so a rebuild of any length never
     holds a claim past its deadline. While a job is
     [in progress](#jobs-in-progress), the builder starts no other epoch for the index;
     later transactions wait behind it in commit order, as they must. The job reads the
     survivors, the delete versions, and the documents its deletes match from epoch N, so
     it commits only as epoch N + 1; if another epoch commits first, such as a rollback,
     the job starts over on the new epoch, in a new folder.
   * **Writes go to both tiers.** A write task copies its own segment's objects to the
     serving tier, so the commit copies nothing, however large the index.
   * **Collisions.** A write task that finds a term-key collision stores that fact instead
     of a segment; every slice is then written again with the next salt.
   * **Garbage collection keeps job segments.** A long serial rebuild can outlast
     `orphanSeconds`, so collection never deletes a segment object a stored write output
     of a job in progress lists, and deletes a job's folder only once the job is applied,
     superseded, or rejected ([data objects](garbage-collection.md#step-3-data-objects)).
   * **Every invocation advances.** An invocation runs at least one task that no other
     runner holds, so a serial rebuild never stalls, as long as one task fits within the
     host's limit; the budget leaves room for the longest task, a slice's write.
   * **Merges span invocations too.** A merge's tasks resume across invocations like a
     rebuild's, so a host with a time limit can merge an index of any size, as long as
     one slice's write fits within that limit.

#### The job folder

A job's stored outputs live under one folder per transaction and base epoch:
`indexes/{indexId}/rebuilds/{commitKsuid}/{epoch}/`, where `{commitKsuid}` is the
transaction's commit ID and `{epoch}` is epoch N, the epoch the job builds on, in the
12-digit form of the commit log. A merge has no transaction, so its job's folder is
`indexes/{indexId}/rebuilds/merge/{epoch}/`, named by the epoch it merges; `merge` can
never be a commit ID, so the two never meet. A job that starts over on a new epoch writes
a new folder, so no output computed against one epoch is ever read against another. The
folder holds, durable tier only:

```text
scan/{nnnnnn}.json           a scan task's operations, or one segment's survivors
plan.json                    the plan: the winners and the slices
statistics/{nnnnnn}.json     a statistics task's counts, and for a merge its live documents
pair-words.json              the common words chosen from the summed statistics
pairs/{nnnnnn}.json          a pairs task's counts
counts.json                  the summed counts the write tasks use
write/{salt}/{nnnnnn}.json   a write task's result for one slice at one salt
attempts/{task}/{nnn}.json   one task attempt; {task} is the task's output key less .json
```

`{nnnnnn}` is the task's number within its stage, 6 zero-padded digits from `000000`.
Each counting stage (scan, statistics, and pairs) has one task per 64 parts, task *i*
covering parts 64*i* + 1 to 64*i* + 64 (or to the last part), and, for a rebuild, one
more per segment of epoch N, numbered after those, for the survivors of the segment at
that position in epoch N's `segments`. A merge has no parts, so its statistics and pairs
task *i* covers the segment at position *i*. Write task *j* writes slice *j*. `{salt}` is
the term-key salt in decimal, and `{nnn}` an attempt number, 3 zero-padded digits from
`000`. Every object is JSON, written once with create with confirmation:

| Output | Contents |
| --- | --- |
| Scan | One array per operation in the range, in part and operation order: `[id, version, isUpsert, part, index, units]`, with `version` as a decimal string, `part` and `index` the operation's part number and zero-based line, and `units` the upsert's document plus its children (0 for a delete). A survivor task lists its segment's survivors the same way, as upserts in ordinal order, with `part` the number of parts plus 1 plus the segment's position and `index` the survivor's segment-local ordinal, so survivors sort after every operation, segment by segment |
| Plan | `documentCount`, the winning documents; `winners`, each part number's winning line indexes, ascending, empty for a merge, whose every live document wins; and `slices`, each with `ordBase` and the `[part, index]` positions `start` (first winner) and `end` (after the last), a merge's segment at position *i* standing as part *i* + 1 and its documents' ordinals as indexes |
| Statistics, pairs | The range's corpus counts: document and child counts, each text variant's total length and non-empty units, and each term's document frequency (pair terms only, for pairs); for a merge's statistics, also `live`, each live document of the segment as `[ordinal, units]`, in ordinal order |
| Pair words | The common words of each pair variant, keyed by field variant, each list sorted |
| Counts | The sum of every statistics and pairs output, in the same form |
| Write | `{ "collision": true }` when the slice found a term-key collision at that salt; otherwise `collision` false, `entry`, the segment entry, `keys`, every object key the segment wrote, and `termKeyCollisions` |
| Attempt | `builder`, the runner's identifier; `nonce`, random hexadecimal, as in a claim; and `limitSeconds`, the time the runner had left when it started, at most `maxMergeSeconds` |

The plan picks winners by the version rule over every scan output, in part and index
order, then drops those the delete versions remove, then cuts slices where the running
unit count reaches `max_segment_units`; a single-invocation rebuild orders its documents
the same way, which is what makes every mode build the same segments. Job
outputs are internal to the builder: a job is always resumed by the implementation that
started it, so their exact JSON is not part of the index format.

#### Attempts and rejection

Before a runner starts a task, it creates the task's next attempt marker, as a builder
creates a claim: it lists `attempts/{task}/`, and if there is none it creates `000`, if
the newest is younger than its lease it leaves the task to the runner holding it, and
otherwise it creates the next number; a marker another runner created first means that
runner holds the task. An attempt's lease is its `limitSeconds` plus 300 seconds, so it
outlives every runner that respects its own deadline.

An attempt has **failed** once its lease has passed and the task still has no output.
When any task of a job has `mergeFailureLimit` failed attempts, the job is rejected: the
next builder to take it claims epoch N + 1, writes a quarantine report with reason
`build failure`, and commits an `advance` epoch that records the transaction in `recent`,
as for a replace whose rebuild claims fail (step 3) or a transaction over the caps whose
attempts fail (step 5). A merge has no transaction to reject: once a task of the merge job
on epoch N has `mergeFailureLimit` failed attempts, merges are suspended (step 3) and
deltas proceed; the next epoch they commit starts a new merge job in a new folder. A task
that always runs out of memory or time therefore stops blocking the index after
`mergeFailureLimit` tries, and is reported, instead of freezing it.

#### Jobs in progress

A job is **in progress** while its folder for the newest epoch N holds any object and its
transaction is still pending against epoch N, neither applied nor rejected. No claim marks
it, so a builder learns of it from the folder: in step 3, when the first pending
transaction is a replace or a transaction over the caps, it lists
`rebuilds/{commitKsuid}/{epoch}/` with a limit of one key. While the job is in progress,
the builder starts no delta and no merge; it continues the job, or exits when its host
cannot run the job's tasks.

A merge job is in progress while its folder for the newest epoch N holds any object and
merges are not suspended. A builder that finds a merge due lists
`rebuilds/merge/{epoch}/`, which also tells it whether a task has failed too often. While
the merge job is in progress, the builder starts no delta, unless a replace is first in
line, whose rebuild replaces every segment anyway; it continues the job, or exits when its
host cannot run the job's tasks.

#### Resuming across invocations

A coordinator, the invocation driving a job, keeps nothing between invocations: each one
reconstructs the job from its folder. It finds the earliest stage whose outputs are
incomplete, checking each task's output with `head` and taking a stage it found complete
as complete for the rest of the invocation, since outputs are never removed while the job
is in progress. Between stages it does the cheap steps the finished stages allow (the
plan, the pair words, the summed counts, and the next salt after a collision), each
stored with create with confirmation, so two coordinators that race agree on the stored
result. It then runs the stage's tasks that have no output and no attempt within its
lease:

   * **`serial`** runs them one at a time, in task order, starting tasks until
     `rebuild_budget_millis` has passed since the invocation began.
   * **`parallel`** hands every one of them to the host's `run_rebuild_tasks` hook, which
     runs each as `Engine::run_rebuild_task` on any worker and returns once each has
     stored its output or failed, or once the coordinator's budget has passed; the
     coordinator then lists the stage again. Without the hook, the coordinator runs
     counting tasks a few at a time and write tasks one at a time itself.

In either mode, when the budget passes with tasks left, or when every remaining task is
held by another runner, the invocation stops and returns the build record outcome
`inProgress`. The next invocation, which the host may start at once and the scheduled
sweep always starts eventually, resumes from the folder. Once every slice's write output
is stored at one salt, the coordinator claims epoch N + 1 and commits it, adopting the
slices' segments as they are; the folder stays until garbage collection deletes it.

#### Options

`rebuild_mode`, `rebuild_budget_millis`, and `max_segment_units` are builder options, set
by the host, not index settings:

| Option | Default | Meaning |
| --- | --- | --- |
| `rebuild_mode` | `single` | How a rebuild fits the host (the table above) |
| `rebuild_budget_millis` | The host's remaining time when the invocation starts, minus 300,000; unlimited on a host with no time limit | How long a coordinator keeps starting tasks. The reserve covers the longest task, a slice's write, so the invocation ends within its host's limit |
| `max_segment_units` | 500,000 | The units (documents plus children) a write holds before it cuts a segment ([bounded memory](#bounded-memory)) |

## Merging

Delta segments pile up. Every delta a query must consult adds a dictionary lookup per
query term, and tombstoned documents waste space and scan time. Merging (compaction, in
LSM terms) takes the base plus its accumulated deltas, writes one fresh base with the
tombstoned documents actually removed, and commits it as the next epoch. Readers never
notice: they keep using the old epoch until the new log entry appears, then new queries
use the merged one.

The policy has three triggers, each a [setting](#settings):

   * **Delta count** (`mergeDeltaCount`) keeps the number of live segments to a handful,
     since per-term dictionary lookups multiply by segment count.
   * **Delta bytes relative to the base** (`mergeDeltaBytesRatio`) keeps the deltas from
     becoming a second index.
   * **Tombstone ratio** (`mergeTombstoneRatio`) reclaims space and scan time once a
     meaningful fraction of documents is dead.

A merge is just the builder's next epoch: its input is the current epoch's live documents,
read back from the segments' source rows, instead of transactions, and it claims and
commits exactly like a delta, so it reuses the builder wholesale, inherits the durability
order, and never races a delta. It runs in the configured
[rebuild mode](#rebuild-modes): in one invocation, or as stored tasks that resume across
invocations and claim the epoch only to commit, so an index too large to merge within one
function invocation still merges on a function host. Every mode writes the same
segments. It recomputes vector partitions with fresh k-means (see
[vectors](formats/vectors.md)), which rebalances them as the corpus drifts, and recomputes
the statistics, which also removes the approximation that tombstoned documents leave in
the field-length averages. And it writes a new shared dictionary that covers every
segment again, so the deltas' lookups fold back into one read per term. A merge takes
priority over pending deltas so sustained writes cannot postpone it forever; a
merge-capable host waits out a held delta claim rather than giving up; and merge
suspension keeps a merge that keeps failing from blocking deltas.

After a merge publishes, the superseded epochs enter garbage collection. They are deleted
only after a safety window long enough that no in-flight query or lagging reader could
still hold their manifest, and the epochs retained for `rollbackSeconds` make undoing a
bad merge a single rollback commit. The whole lifecycle has no cluster choreography: it is
workers writing files and creating log entries.

## Rollback

A rollback is a builder job, started by an operator, that restores an earlier epoch M. It
claims epoch N + 1 with kind `rollback`, then commits a copy of M's manifest with these
keys replaced: `epoch` = N + 1, `parentEpoch` = N, `kind` = `rollback`, `builder` = the
rolling-back builder's identifier, `createdAt` = the rolling-back builder's clock, and
`state` = a new state object.

   * **A held claim stops it.** If epoch N + 1 already has a live claim, such as a merge
     in progress, the rollback reports `claimHeld` and exits without claiming. The
     operator retries after that claim's lease, which for a merge is up to
     `maxMergeSeconds` + 300 seconds.
   * **M must be in the retention set** (see
     [garbage collection](garbage-collection.md#step-1-the-retention-set)). The builder
     reads M's manifest and state object only after claiming, and confirms that every
     object M references still exists on both tiers before it commits. Its claim's build
     limit, `maxDeltaSeconds`, therefore bounds the time from that read to the commit, and
     garbage collection's grace period, which is longer, guarantees the objects survive
     until the commit.
   * **No build work.** A rollback only reads a manifest and writes a state object and a
     log entry, so its claim uses `maxDeltaSeconds`.
   * **State.** The new state object is a copy of M's, keeping its watermark, `recent`,
     `futureDated`, `lastRebuild`, and `settingsThrough`, with `rebuildFloor` set to the
     greatest of N's `lastRebuild`, N's `rebuildFloor`, and M's `rebuildFloor`, so a
     rolled-back replace is never re-applied: when the replay reaches a replace whose
     commit ID is at or below `rebuildFloor`, the builder rejects it with reason
     `rolled back` instead of applying it, and its producer commits it again if it is
     still wanted. `rebuildFloor` defaults to `lastRebuild`.
   * **Delete versions.** The rollback keeps M's delete-versions file, with M's remembered
     ID deletes and filter deletes; the replay records again every delete it re-applies.
   * **Replay.** Because the watermark moves back, the next build re-applies every
     transaction in M's window that M had not handled, with whatever builder fix prompted
     the rollback; the version rule makes that replay safe, and
     [settings order](#settings-order) re-applies exactly the settings changes since M. A
     replay re-evaluates every transaction it reads, so a transaction rejected before may
     now apply, or the reverse, and each new rejection gets a new report. Garbage
     collection keeps every commit record, and the parts it lists, in a remaining epoch's
     window (see
     [garbage collection](garbage-collection.md#step-5-commit-records-and-their-parts)),
     so the transactions a replay needs still exist.

Rollback is cheap because old epochs remain readable until garbage collection: restoring
one is a single new log entry that references segments already in storage.

## Failure scenarios

**Two builders race for the same epoch.** Two notifications wake two builders, and both
read epoch N. Both list claims for N + 1; one creates attempt `000`, and the other's
create reports `exists` with a different checksum (the nonces differ), so it exits
([claims](#claims)). If the race happens later, after a lease expired, both may build;
then the commit decides. Exactly one create of `log/{N+1}.json` succeeds, and the loser
abandons its objects and starts over from epoch N + 1 (step 8). Its objects have fresh
KSUID names, so they never collide with the winner's, and garbage collection removes them
once they are older than `orphanSeconds`.

**A builder crashes after writing segments but before committing.** No log entry
references its objects, so readers never see them, and its transactions are still pending
because the watermark did not move. Its claim's lease expires after the build limit plus
300 seconds; the next builder creates the next attempt and builds the same epoch from the
same pending transactions, writing under fresh KSUIDs (step 7). The crashed builder's
objects are unreferenced, and once the next attempt commits and they are older than
`orphanSeconds`, garbage collection deletes them
([data objects](garbage-collection.md#step-3-data-objects)).

**A builder is paused past its deadline.** A builder checks its deadline, then its process
freezes for an hour before it creates `log/{N+1}.json`. Meanwhile its lease expires and
another builder commits epoch N + 1. Garbage collection may now delete the paused
builder's objects, because a later log entry exists and they are older than
`orphanSeconds`. When the paused builder wakes, its create reports `exists`, so it loses
and never publishes a manifest whose objects are gone. If nobody committed epoch N + 1
meanwhile, no log entry is later than its objects, so garbage collection keeps them, and
its late commit is valid.

**A `put_if_absent` response is lost.** The write succeeded, but the writer saw a timeout,
and its retry reports `exists`. Create with confirmation compares the stored checksum with
the writer's own body: a match means the writer created it, and it carries on
([storage](storage.md#create-with-confirmation)). This holds for claims (the nonce makes
every claim's bytes unique), segment objects, tombstones, delete versions, state objects,
and the log entry itself, so a builder never mistakes its own commit for a lost race. The
producer library handles the same failure the same way, for each part and for the commit
record, retrying only the same key; a retried commit can therefore never apply a
transaction twice ([retrying a write](producers.md#retrying-a-write)).

**A producer stalls while committing.** The library mints a commit ID at time *t*, stalls,
and the commit record appears later, after a builder has advanced the watermark past later
ones. As long as the upload completes within `lagSeconds` − `skewToleranceSeconds` of *t*,
the commit record is still in-window and not in `recent`, so the next build applies the
transaction, and the version rule keeps it from overwriting newer versions of the same
documents ([the producer guarantee](#the-producer-guarantee)). When the library cannot
confirm the commit record by that deadline, `commit()` returns an error, and the caller
writes the same changes again in a new transaction. If the first commit record lands
anyway, it is either applied or skipped; with explicit versions, the second copy is
harmless either way.

**A producer stalls mid-transaction.** Parts have no deadline: a builder never looks for
them until a commit record lists them, so a transaction may stay open, writing parts as
slowly as it likes, for up to `maxTransactionSeconds`. Its changes become visible all at
once, in the epoch that applies its commit record.

**A transaction is left open too long.** A producer begins a transaction, writes parts,
and commits it two days later on an index with `maxTransactionSeconds` 86400. The builder
rejects it (step 5): by then garbage collection may have started deleting its parts as
abandoned, and delete versions recorded since it began may be gone, so applying it could
lose part of it or resurrect documents deleted while it was open. Its producer writes the
changes again in a new transaction. A transaction never committed at all leaves only
parts, which nothing references, and collection deletes them once its begin time is older
than `maxTransactionSeconds` + `orphanSeconds`.

**A slow producer near the window edge.** With the defaults (`lagSeconds` 300,
`skewToleranceSeconds` 60), a producer whose clock runs 60 seconds slow names a commit
record whose timestamp is *t* − 60 at true time *t*, and its upload completes at
*t* + 239. Meanwhile a producer whose clock runs 60 seconds fast writes a commit record
that a builder takes as the new watermark at *t* + 238; that record's timestamp is at most
its storage time plus 60, so at most *t* + 298. The window therefore starts no later than
*t* + 298 − 300 − 60 = *t* − 62, before the slow record's timestamp of *t* − 60, so the
slow record is still pending. The producer's deadline is what keeps that margin: a commit
record not complete by *t* + 240 makes `commit()` return an error, and its changes are
written again.

**A producer has a fast clock.** Its commit records are named in the future. A commit
record named more than `skewToleranceSeconds` ahead of its own storage last-modified time
is rejected and recorded in `futureDated`, and never pending again, so the producer sees
the report and must fix its clock and write the changes again. Garbage collection deletes
such a commit record, with its parts, once its storage age exceeds `changeRetentionDays`.
A commit record ahead by less than that is applied normally and may become the watermark,
but the window reaches back the extra `skewToleranceSeconds` to cover exactly that, so
other producers' commit records are not stranded
([the producer guarantee](#the-producer-guarantee)).

**A transaction too large for a function host.** A producer commits one transaction
holding more operations than `maxOpsPerEpoch`. The caps never split it, so a function
host that finds it first in line cannot build it, and builds nothing for the index, since
every later transaction waits behind it. A merge-capable host, such as the container task
the sweep starts, builds it alone into new delta segments, through the stored tasks,
within `maxMergeSeconds` (step 5), and function hosts resume deltas after it.

**A poison transaction.** One transaction makes every delta that includes it fail, for
example by exhausting memory. Each failed attempt's claim expires and the next attempt
takes the same batch. After `mergeFailureLimit` failed attempts, attempts halve the number
of transactions in their batch until the poison transaction is alone in it, and after
`mergeFailureLimit` failed attempts at that one transaction, the builder rejects it with
reason `build failure` and moves on (step 5). The producer sees the report, fixes the
content, and writes it again in a new transaction. A replace that always fails is handled
the same way: after `mergeFailureLimit` failed rebuild claims, the builder rejects it
(step 3).

**A merge always fails.** For example, it runs out of memory or time on every host. Each
failed attempt's claim expires, and the next builder would otherwise try the merge again
ahead of pending deltas, so deltas would stall. After `mergeFailureLimit` merge claims
fail within 24 hours, merges are suspended: deltas proceed, build records report the stuck
merge, and no merge is attempted until those claims age out or an operator runs one (step
3). Deltas are blocked at most `mergeFailureLimit` times a day, each for at most a merge
lease. A merge run as stored tasks fails in a task instead, before any claim: once one
task has `mergeFailureLimit` failed attempts, merges are suspended the same way, until the
next epoch starts a new merge job. Hosts that cannot merge at all stop building deltas
once the epoch has 2 × `mergeDeltaCount` delta segments (back-pressure), so while merges
stay suspended, only merge-capable hosts keep the index fresh.

**Deltas keep a merge waiting.** Function hosts woken by a steady stream of transactions
claim one delta epoch after another. A merge-capable host that finds a delta claim held
waits for that delta to commit, then claims the next epoch for the merge, which takes
priority over pending transactions (steps 3 and 4).
