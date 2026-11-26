# Garbage collection

Nothing in a Quarry index is ever modified, so nothing is ever freed by being overwritten.
Every epoch the [builder](builder.md) commits leaves behind objects that a later epoch no
longer needs: segments a merge replaced, tombstone files a newer delta superseded,
delete-versions files and state objects that were rewritten, objects a losing or crashed
builder abandoned, the commit records and parts of transactions that have long since been
applied, synonym sets no transaction still names, and the parts of transactions that were
never committed. Garbage collection is
the scheduled job that deletes them.

Deleting is the one dangerous thing in an immutable system. A query worker may still be
answering from an epoch that was superseded a few minutes ago; a rollback may be about to
restore an older epoch; a builder may be about to commit an epoch that references objects
it wrote half an hour ago. Garbage collection therefore deletes nothing on the strength of
one observation. It removes old epochs in two steps (first the log entry, then, after a
grace period, the data), it judges every age against the storage system's own timestamps,
and it protects anything a running job could still need by the largest limit any such job
could be running under. [The safety argument](#the-safety-argument) at the end shows why
no reader or builder can lose an object it still needs.

A collection run handles one index. It is the `gc(index_id)` entry point, run by
`quarry gc <index>` locally (see [run modes](run-modes.md)), and it returns one collection
record (see [observability](observability.md)). Remotely, the
[gc host](run-modes.md#the-gc-host), a Lambda function that a deployment runs on a
schedule, runs it for one index or for every index. A run deletes nothing for an index
that has no log entry.

## Clocks and ages

Every age below is the collector's clock minus a storage last-modified time, so the
collector never compares its clock with a builder's or a reader's. Its own skew from the
storage clock shifts every age by the same amount, and the margins it applies (the grace
period and `orphanSeconds`, both many minutes long) tolerate minutes of skew. In
particular, epoch N was **superseded** when log entry N + 1 was written, so the age of N's
supersession is the age of entry N + 1.

A collection run lists the commit log once, at its start, and measures every age against
the collector's clock as read at that moment. Its view of the index is the log as it stood
then, so every decision is made against one consistent snapshot, and an object written
after the snapshot never looks old enough to delete, however long the run takes.

## The collection steps

A run performs seven steps in order.

### Step 1: the retention set

From the log listing, the retention set is:

   * the newest epoch;
   * its parent (the epoch its manifest's `parentEpoch` names), if that entry exists;
   * every epoch superseded less than `rollbackSeconds` ago, among the newest 1,000
     entries.

`rollbackSeconds` is the newest epoch's value. The retention set is exactly the set of
epochs a [rollback](builder.md#rollback) may restore.

The cap of 1,000 entries, one listing page, keeps a cold reader's or builder's listing of
the whole log to one or two pages however busy the index is. A busy index trades rollback
horizon for cheap cold listings: an index that commits more than 1,000 epochs within
`rollbackSeconds` can roll back only across its newest 1,000. Readers stay safe either
way, because the grace period protects a removed epoch's objects for longer than any
reader can keep using it ([the safety argument](#the-safety-argument)).

### Step 2: log entries

For every epoch outside the retention set, write a fresh marker
`indexes/{indexId}/gc/{epoch}-{ksuid}.json` with create-if-absent, listing every object
key the epoch's manifest references, the epoch's committing builder, and the epoch's
effective settings, and then delete the epoch's log entry.

```json
{
   "epoch": 37,
   "builder": "build-5c90",
   "objects": [
      "segments/2Ia7Lk3oK0yJ6m1VnQx8pT5sRbE/dict/blocks.bin",
      "segments/2Ia7Lk3oK0yJ6m1VnQx8pT5sRbE/post/0000.bin",
      "tombstones/2Ib0Ab1cD2eF3gH4iJ5kL6mN7oP/2Ia7Lk3oK0yJ6m1VnQx8pT5sRbE.roar",
      "deletes/2Ib0Zz9yX8wV7uT6sR5qP4oN3mL.bin",
      "state/2Ib0Zz9yX8wV7uT6sR5qP4oN3mL.json",
      "shared/2Ia9Yk1mQ7cB3d5XwKr4fT8sLaD/dict-index.bin",
      "shared/2Ia9Yk1mQ7cB3d5XwKr4fT8sLaD/dict-blocks.bin",
      "synonyms/4f0a….json"
   ],
   "settings": { "refreshSeconds": 60, "maxMergeSeconds": 3600, "orphanSeconds": 7200, "maxTransactionSeconds": 86400 }
}
```

| Key | Meaning |
| --- | --- |
| `epoch` | The epoch number |
| `builder` | The epoch's manifest's `builder`, so builders can still tell whose claim committed the epoch after its entry is gone ([failed claims](builder.md#failed-claims)) |
| `objects` | Every object key the manifest references, relative to `indexes/{indexId}/`: every object of every segment it lists, and every one of the epoch's [objects outside segments](formats/manifest.md#objects-outside-segments) (its delete versions, state object, tombstone files, shared dictionary index and blocks, and synonym set) |
| `settings` | The epoch's effective values, defaults included, of the settings steps 3 and 6 use, so later runs can honor the epoch's limits after its manifest is gone |

Every run that deletes an epoch's log entry writes a new marker for it first, even if an
earlier run that stopped before the delete already wrote one, so the grace period always
runs from the newest marker for that epoch, never from an earlier run's. The marker is
written first so the epoch's objects are protected before the entry that referenced them
disappears.

Deleting the entry ends rollbacks to the epoch, and a pinned request for it fails with
NotFound on a worker without its manifest cached. **Planned, not built:** HTTP 410 Gone
for those requests ([pinned epochs](query.md#pinned-epochs)). Deleting the entry also
keeps the log short, so a cold listing of it is one or two pages.

### Step 3: data objects

List the durable tier's `indexes/{indexId}/segments/`, `shared/`, `tombstones/`,
`deletes/`, `state/`, and `synonyms/`. Delete every object that meets all four conditions:

   * **Unreferenced:** no log entry remaining after step 2 references it. An entry
     references exactly its segments' files and its
     [objects outside segments](formats/manifest.md#objects-outside-segments), the same
     set a marker records.
   * **Old:** it is older than `orphanSeconds`.
   * **Not marked:** no marker younger than the grace period lists it, and no stored
     write output of a stored-task job still
     [in progress](builder.md#jobs-in-progress) lists it.
   * **Superseded:** the newest log entry's last-modified time is later than the object's.

The **grace period** is `maxMergeSeconds` plus `refreshSeconds` plus 960 seconds.

The last condition is what makes a late commit harmless. An unreferenced object newer than
every log entry may belong to a builder that is still going to commit, perhaps one paused
past its deadline. Once a log entry newer than the object exists, the epoch number that
object's writer was building is taken, so the writer can only lose its commit, and nothing
will ever reference the object. (The newest entry is never deleted, so checking it is
enough.) An abandoned object newer than every entry waits for the index's next commit.

Delete each object from the serving tier first and the durable tier last. This step finds
candidates by listing the durable tier, so if a run stops between the two deletes, the
durable copy is still there for the next run to find and finish.

This step also removes objects abandoned by losing or crashed builders: no log entry ever
referenced them, no marker lists them, and once they are older than `orphanSeconds` and a
later epoch is committed, they meet every condition.

**Rebuild job folders.** List `indexes/{indexId}/rebuilds/` with delimiter `/`. Each
rolled-up prefix is one transaction's folder, `rebuilds/{commitKsuid}/`, or the merges'
folder, `rebuilds/merge/`, holding one [job folder](builder.md#the-job-folder) per epoch
a job was built on. Delete every object of a job folder `rebuilds/{commitKsuid}/{epoch}/`
or `rebuilds/merge/{epoch}/` when either holds:

   * **Built on an older epoch:** its epoch is older than the newest. Another epoch
     committed first, and the job, if its transaction is still pending or a merge is
     still due, continues in the newest epoch's folder. A merge job's epoch stops being
     the newest when the merge commits, or when another epoch commits first.
   * **Transaction handled:** its epoch is the newest, and the transaction is no longer
     pending against it: its commit record is in that epoch's `recent` or
     `futureDated`, or before its [window](builder.md#the-window). A merge job built on
     the newest epoch is always still in progress.

A job folder for an epoch newer than the run's snapshot of the log is never touched. No
age condition applies, because nothing references a job folder: once the job is applied,
its segments are referenced by the log entry that committed them, and once it is
superseded or rejected, its segments are unreferenced objects like any other, deleted by
the conditions above.

Then delete markers older than a day. A day outlasts every grace period (below), and keeps
each marker's `builder` available for as long as builders count failed claims.

**The serving tier.** Once a day, a run also lists the serving tier's
`indexes/{indexId}/`, completely and in any order (see [storage](storage.md#blobstore)),
and deletes every serving object that meets the same four conditions. This catches copies
that never had a durable twin to find, such as a mirror copy that a builder made after its
epoch had already been abandoned and collected. Builders check their deadline before every
mirror copy, so such copies are rare. The collector's host decides which run does this;
the entry point takes it as an option.

**Limits.** Every limit in this step (`orphanSeconds`, `maxMergeSeconds`, and
`refreshSeconds`) is the largest value of that setting across the newest epoch, every
other remaining log entry, and every marker younger than a day. Lowering a limit therefore
never shortens the protection of a build or rollback already running under the old one. A
day is enough, because the longest possible grace period is 21,600 plus 900 plus 960, or
23,460 seconds, well under 86,400.

### Step 4: claims and reports

Delete claims older than a day, and quarantine reports older than 30 days. Claims are kept
for a day because builders count the [failed claims](builder.md#failed-claims) of the last
24 hours to decide whether to suspend merges, halve a delta's batch, or reject a replace.

### Step 5: commit records and their parts

List `changes/{indexId}/commits/` and compute the **cut**, the earliest commit-record
timestamp any remaining epoch could still need: the minimum of W(*m*) for every remaining
log entry *m*, the start of its [window](builder.md#the-window), read from its state
object. A replace is a commit record like any other, so it needs no rule of its own.

Delete each commit record that meets both conditions:

   * its timestamp is before the cut;
   * it is older than `changeRetentionDays`.

Delete a commit record's parts with it: first each part the record lists, under
`changes/{indexId}/parts/{begin}/`, and the record itself last, so a run that stops
partway leaves the record for the next run to find and finish.

Nothing at or after the cut is deleted, however old it is. That covers every pending
commit record, since one pending against the newest epoch is in its window; the
collection record reports the backlog instead: the number of pending commit records and
the oldest one's age (`backlog`).

**Synonym sets producers stored.** List `changes/{indexId}/synonyms/`. When some set
there is older than `changeRetentionDays`, read the `synonyms` of every commit record
this step keeps, and delete each such set that none of them names. A set a stored commit
record names is kept however old it is, so a replay that re-reads the record still finds
it; the index tree's copy of a set an epoch names is a data object of step 3.

**Future-dated commit records.** A commit record named more than `skewToleranceSeconds`
ahead of its own last-modified time (see [the window](builder.md#the-window)) can sort
after the cut for as long as its name stays ahead of the watermark, so the rule above
might not delete it for a long time. Builders never read such a record again, so the
collector deletes it, with its parts, once it is older than `changeRetentionDays`.

**Late commit records.** Report every commit record whose upload started after its
producer's deadline (its last-modified time minus its name's timestamp exceeds
`lagSeconds` − `skewToleranceSeconds`) in the collection record's `lateCommits`, with
its delay. A builder may have skipped such a record. The report is best effort: storage
records when an upload started, not when it finished, so a record that started on time
and finished late is not caught, which is why the producer library enforces the deadline
itself ([naming and timing rules](producers.md#naming-and-timing-rules)). Its producer
writes a reported transaction again in a new transaction, and the version rule makes that
safe if the original was in fact applied. Each run reports every late record it still
sees, so consumers de-duplicate by key.

The cut is what keeps [rollback](builder.md#rollback) working. A rollback restores a
retained epoch's state, and the next build re-reads that epoch's window, so every commit
record it could need, and every part those records list, is at or after the cut. Delete
versions, kept while younger than `changeRetentionDays`, are sufficient for the same
reason.

### Step 6: orphaned parts

A transaction that is abandoned, or whose producer crashed before `commit()`, leaves a
parts folder that no commit record will ever name. Nothing tells such a folder from an
open transaction's but its age, and a transaction may stay open for
`maxTransactionSeconds` ([open transactions](producers.md#open-transactions)).

List `changes/{indexId}/parts/` with delimiter `/`. Each rolled-up prefix is one
transaction's parts folder, named by its begin KSUID *b*. Delete every part of a folder
that meets both conditions:

   * **Old:** its begin time, ts(*b*), is more than `maxTransactionSeconds` +
     `orphanSeconds` before the collector's clock.
   * **Never committed:** no commit record names *b* as its `begin`. A commit record
     that names *b* can apply only if its timestamp is at most `maxTransactionSeconds`
     after ts(*b*), so the collector reads just the commit records from step 5's listing
     whose timestamps lie from ts(*b*) − `skewToleranceSeconds` to ts(*b*) +
     `maxTransactionSeconds`.

As in step 3, each limit is the largest value of that setting across the newest epoch,
every other remaining log entry, and every marker younger than a day. A committed
transaction's parts are never deleted here; step 5 deletes them with their commit record.

A transaction still open past `maxTransactionSeconds` can no longer commit successfully:
the builder rejects a commit record whose commit time is more than
`maxTransactionSeconds` after its begin time. `orphanSeconds` gives a commit record
written just inside that limit time to land. One that lands after its parts were deleted
is rejected whole, naming the missing part, so it is never applied in part
([integrity](producers.md#integrity)).

### Step 7: local temporary files

With the file-system adapter (see [storage](storage.md)), the collector also deletes
temporary files (`.tmp-` plus random hex) more than an hour old, which a crash between
writing and linking can leave behind, and checksum sidecars (`{name}.crc`) more than an
hour old whose body is missing.

## The lifecycle-rule backstop

In S3, a lifecycle rule on `changes/` can back up steps 5 and 6, but only with an age far
beyond any plausible backlog, such as 90 days. A lifecycle rule cannot tell applied
transactions from pending ones, so a shorter rule could delete a change that no builder
has applied yet. The collector remains the only thing that deletes commit records and
parts in normal operation; the rule exists so that an index whose collector stopped
running does not keep its transactions forever.

## The safety argument

Each party that might still need an object, and what protects it:

   * **A query worker on a recent epoch.** A worker confirms its epoch at most once per
     `refreshSeconds`, and when it cannot list the log it keeps serving its cached epoch
     for at most 15 minutes past its refresh time, then fails the index's queries rather
     than risk a collected epoch (see [the reader protocol](query.md#reader-protocol)). So
     no worker uses an epoch superseded more than `refreshSeconds` plus 900 seconds ago,
     plus the duration of a query in flight. Every epoch superseded less than
     `rollbackSeconds` ago, among the newest 1,000, is in the retention set, and
     `rollbackSeconds` is at least `refreshSeconds` plus 960, so normally its log entry,
     and therefore every object it references, survives that long. Whether or not it does
     (the 1,000-entry cap can remove it sooner), the marker's grace period protects the
     same objects for `refreshSeconds` plus 960 seconds or more after the entry is
     deleted, which by itself outlasts any reader's use of the epoch.
   * **A request pinned to an epoch.** Paging requests that pin an epoch keep working
     while its log entry exists. Once the entry is gone, a worker without its manifest
     cached fails the request with NotFound, and so does a block read of collected
     objects. **Planned, not built:** the metadata check and HTTP 410 for these failures
     ([pinned epochs](query.md#pinned-epochs)). A pinned request can fail cleanly, but it
     can never read a mixture of epochs.
   * **A builder building on the newest epoch.** A delta reuses the newest epoch's
     segments, tombstones, and state, and a merge reads them. The newest epoch is always
     in the retention set, and it stays newest until another epoch is committed, at which
     point it becomes that epoch's parent and is still retained. Its objects are
     referenced by an entry the collector keeps.
   * **A builder's new, uncommitted objects.** Nothing references them until the commit,
     so their age and the superseded condition protect them. A builder must commit within
     its build limit of its claim or abandon the epoch, so at commit every object it wrote
     is younger than the larger build limit, and `orphanSeconds` is at least twice that. A
     builder paused past its deadline may commit later still, but its objects are deleted
     only once a log entry newer than them exists, and then its epoch number is taken and
     its commit fails. Because the collector judges age as of its log listing, an object
     written after the listing is never old enough to delete in that run, and in the next
     run the new log entry references it.
   * **A rollback.** A rollback may restore only an epoch in the retention set, reads its
     manifest only after claiming, confirms that every object exists before it commits,
     and must commit within `maxDeltaSeconds` of its claim. If the collector moves the
     epoch out of the retention set while the rollback runs, it first writes a fresh
     marker listing the epoch's objects, and nothing it lists is deleted for the grace
     period. The grace period is at least 60 plus 1 plus 960, or 1,021, seconds, longer
     than the largest possible `maxDeltaSeconds` (840), so the rollback commits, and its
     new log entry references the objects, before the marker expires. Work that begins
     after an epoch has left the retention set, such as a rollback to it, is refused, so
     the protection never has to cover it.
   * **Settings changing underneath.** Every limit the collector applies is the largest
     across the newest epoch, every remaining entry, and every marker younger than a day,
     so a lowered setting can only extend protection until no job could still be running
     under the old value.
   * **Transactions a build or a rollback replay will need.** Nothing at or after the cut
     is deleted, and the cut lies at or before the window of every remaining epoch, so
     every commit record any of them would re-read is still there, and so is every part
     it lists, since a committed transaction's parts are deleted only with its record.
   * **A transaction still being written.** Its parts are deleted only once its begin
     time is older than `maxTransactionSeconds` + `orphanSeconds` and no commit record
     that could apply names it. By then any commit it makes is rejected as open too long,
     or, if it lands after its parts are gone, as missing a part; either way it is
     rejected whole, never applied in part.

The collector never needs a lock against builders or readers, and two collectors running
at once are harmless: markers are created if absent under fresh names, deletes are
idempotent, and each run's decisions rest only on immutable log entries, immutable
markers, immutable state objects, and storage timestamps.
