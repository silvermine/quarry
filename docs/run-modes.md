# Run modes

Quarry's engine never talks to a cloud service directly. Everything it stores and reads
goes through the [`BlobStore` interface](storage.md#blobstore), and everything that wakes
a builder is a [change source](storage.md#changesource). Swap those
implementations and the same engine code runs three ways: entirely on a laptop, with two
directories standing in for the two storage tiers; on a laptop against real S3 buckets, to
exercise real cloud storage from a debugger; and in the cloud, where AWS Lambda functions
host queries and builds and storage events wake the builders.

Because the coordination protocol needs nothing but create-if-absent writes and ordered
listings, no mode needs an emulator, a queue, or a lock service, and every mode runs the
same commit protocol. That is the point: what is tested locally is what runs remotely.

## The three modes

| Mode | Record `mode` value | Storage | What wakes builders | Used for |
| --- | --- | --- | --- | --- |
| Local | `local` | Two directories, `durable/` and `serving/`, through the file-system adapter | File-system watcher, plus the scheduled sweep | Development and unit tests. **Planned, not built:** [read-budget tests](testing.md#read-budget-tests) in continuous integration |
| Local against remote | `local-remote` | Real S3 buckets (development buckets only), through the S3 adapter | Poller, plus the scheduled sweep | Testing real S3 semantics from a debugger |
| Remote | `remote` | S3 Standard (durable) and S3 Express One Zone (serving), through the S3 adapter | S3 event notifications, plus the scheduled sweep | Production |

The durable tier holds everything: transactions' parts and commit records, the commit
log, claims, segments, and tombstones. The serving tier holds only what queries read:
segments, tombstones, shared dictionaries, and synonym sets
([storage](storage.md#which-tier-holds-what)). The builder
copies those objects across, and verifies each checksum, before it commits; that copy is
the only orchestration difference between the tiers. Locally it is a copy between two
directories, which keeps the remote mode's "mirror before commit" ordering under test.
Every protocol listing happens on the durable tier, because S3 directory buckets do not
list in key order; the serving tier is listed only by garbage collection's daily sweep,
which needs no order.

**Local.** Both tiers are directories on one machine, served by the file-system adapter
in the `quarry` crate's `storage` module, which provides the same atomic create-if-absent
as S3 through `link(2)` ([file-system adapter](storage.md#file-system-adapter)). Every
process that shares the directories must run on the same machine.

**Local against remote.** The local hosts below run with the S3 adapter of the `quarry`
crate's `s3` feature and the poller. This mode exists to test real S3 behavior
(conditional writes, listing, checksums, and storage time) without deploying. It is
guarded by an allow list (below).

**Remote.** The Lambda hosts from the `quarry-lambda` crate run with the S3 adapter. The
durable tier is a general-purpose bucket and the serving tier is a directory bucket in the
same region as the query workers.

**Query workers on a function host.** One search function serves every index, and an
instance's memory cannot hold them all. A function host usually gives each instance
ephemeral local storage that lasts across its invocations, so the search host wraps its
serving tier in a disk cache with a folder there, a `max_bytes` that leaves room for
anything else using that storage, and, when segment metadata or other small reads are
larger than 4 MiB, a larger `max_object_bytes`. When the function serves many indexes
with uneven traffic, such as one index per language, it also counts queries per index
with an `IndexHeat` whose `hot_count` is the number of indexes whose data should stay in
memory, and gives it to the engine and the local replica, so a rarely searched index does
not evict a popular one's
([sharing one worker](query.md#sharing-one-worker-across-many-indexes)). All are
optional, and none changes results
([caches](query.md#caches-cold-workers-and-warm-workers)). A deployment that knows which
indexes are busiest where it runs, such as each region's most searched languages, lists
them in `WARM_INDEXES`, so each new instance copies them to its local replica after its
first responses ([warming a new worker](query.md#warming-a-new-worker)).

## Change sources

Every change source calls the build host with an index identifier. Only commit records
wake builders: each source watches `changes/{indexId}/commits/`, and the parts a
transaction writes while it is open trigger nothing (see
[producers](producers.md#the-commit-record)). The builder treats every wake-up as a hint
and always lists the window behind the watermark, so none of these sources affects
correctness: a dropped wake-up delays a build, and a duplicated one wastes an invocation.

| Source | How it wakes builders | Mode |
| --- | --- | --- |
| S3 event notifications | `s3:ObjectCreated:*` events on the durable bucket's `changes/` prefix, filtered to the suffix `.json` so that parts (`.jsonl`) send none. The handler wakes the index named by the key's second path segment when the third is `commits`, and ignores any other key | Remote |
| File-system watcher | A watch of every `{durable root}/changes/{indexId}/commits/` directory, debounced by 200 ms, so a burst of commits becomes one wake-up per index | Local |
| Poller | Lists `changes/` with delimiter `/` to enumerate indexes, then lists each index's `commits/` folder and wakes each index that has commit records after its watermark; every 5 seconds by default | Local against remote |
| Scheduled sweep | Wakes every index on a slow timer, every 10 minutes by default | All modes |

**The file-system watcher.** On macOS the watcher uses FSEvents, which watches a tree
recursively, and it ignores every event outside a `commits/` directory. On Linux it uses
inotify, which watches one directory at a time, so the watcher watches `changes/` for new
index directories, each index directory for its `commits/` directory, and each
`commits/` directory for new commit records; it never watches a parts folder. After
adding a watch on a new directory, it lists that directory, which catches any commit
record written before the watch existed.

**The scheduled sweep** is the safety net in every mode. It also gives merges, rebuilds,
and transactions over the epoch caps a home: a sweep can start a host with more time than
a function allows (below).

## Hosts

The core exposes six entry points, and a host is a thin wrapper that calls them:

| Entry point | Does | Returns |
| --- | --- | --- |
| `search(index_id, request)` | Runs one query ([query](query.md)) | Hits and read counts. **Planned, not built:** a query record |
| `get(index_id, ids, epoch, claims)` | Reads documents by ID ([get by ID](query.md#get-by-id)) | Each visible document's stored fields and version |
| `build(index_id)` | Runs the [builder loop](builder.md#the-builder-loop) until no transaction is pending and no merge is due | One build record per epoch it committed or attempted |
| `run_rebuild_task(task)` | Runs one stored task of a rebuild or of a transaction over the epoch caps, and stores its output ([rebuild modes](builder.md#rebuild-modes)) | Nothing; the output is in storage |
| `gc(index_id)` | Runs [garbage collection](garbage-collection.md) for one index | A collection record |
| `rollback(index_id, epoch)` | Commits a [rollback](builder.md#rollback) to an epoch in the retention set | A build record with kind `rollback` |

**Planned, not built:** each host passing the records to a
[`MetricsSink`](observability.md#sinks). Today the `quarry` command prints each record as
JSON, and the Lambda build host logs and returns its records.

Producers sit outside all of this: they commit transactions through the library's producer
API, which writes parts and commit records through the same `BlobStore` interface
([producers](producers.md)), so a local test harness and a production ingest service are
the same kind of program.

| Entry point | Local host (`quarry` command-line tool) | Remote host (`quarry-lambda`) |
| --- | --- | --- |
| `search` | `quarry query`, which runs one query from the command line. **Planned, not built:** `quarry serve`, an HTTP development server | A Lambda function invoked with a [query event](#the-query-host). It does not read a function URL's HTTP event, so any HTTP front end is the deployment's own, and invokes the function |
| `get` | `quarry get <index> <id>…`. **Planned, not built:** `quarry serve` | The same function as `search` |
| `build` | `quarry build <index>`, which builds one index once, or `quarry build --watch`, which runs the file-system watcher (or, against remote storage, the poller) plus the sweep and builds every index it is woken for | A Lambda function triggered by commit-record notifications and the scheduled sweep, for deltas within the epoch caps. A replace's rebuild, a merge, and a transaction over the epoch caps, which can take longer than one invocation, run as stored tasks in the `serial` or `parallel` [rebuild mode](builder.md#rebuild-modes) on the same functions: an invocation that returns `inProgress` or fails with [`QuarryYield`](#the-build-host) is started again at once by whatever runs the function, and the sweep resumes any job left behind |
| `run_rebuild_task` | `quarry build --rebuild-mode parallel --rebuild-workers <n>`, which runs that many tasks at once in child processes | A function that the build function's `run_rebuild_tasks` hook invokes once per task, so a stage's tasks run on many instances at once |
| `gc` | `quarry gc <index>`, which also sweeps the serving tier | **Planned, not built:** a scheduled Lambda function, one run of which each day also sweeps the serving tier ([data objects](garbage-collection.md#step-3-data-objects)). `quarry-lambda` has no gc host; until it does, a deployment's own program calls `Engine::gc_with` |
| `rollback` | `quarry rollback <index> <epoch>`, which runs the [rollback](builder.md#rollback) builder job to restore that epoch | An operator-invoked build function call, which must run within `maxDeltaSeconds` |

A rollback that finds the next epoch's claim held, for example by a merge in progress,
reports `claimHeld` and changes nothing. The operator runs it again after that claim's
lease, which for a merge is up to `maxMergeSeconds` + 300 seconds.

**Build time limits.** Each kind of build must commit within its kind's limit after
claiming, or abandon the epoch ([builder settings](builder.md#settings)). A delta or
advance build has `maxDeltaSeconds` (default 600, at most 840); a merge, a rebuild, or a
delta of a transaction over the epoch caps has `maxMergeSeconds` (default 3600, at most
21600). Two rules follow for hosts:

   * **The build function's timeout must exceed `maxDeltaSeconds`**, so a function that
     claims a delta always lives long enough to commit or abandon it. The ceiling of 840
     seconds leaves room inside Lambda's 15-minute maximum for the listing before the
     claim and the commit after it.
   * **Merges, rebuilds, and transactions over the caps run where they fit.** They can
     take longer than a function allows. A deployment runs them on a host with at least
     `maxMergeSeconds` available, such as a container task, or as stored tasks on a
     function host whose coordinator yields between stages.

**The capability check.** Before a builder claims an epoch, the host declares which kinds
of build it can run and how much time it has left. If the host cannot run the chosen kind
within that kind's limit, the builder runs a delta instead when transactions within the
epoch caps are pending ahead of any replace or transaction over the caps, and no merge
job is in progress, and otherwise exits without claiming. A host that can, such as a
container task started by the sweep, runs the merge, the rebuild, or the transaction
over the caps, and if a delta claim is held for the next epoch, it waits for that delta
rather than exiting. A host that cannot run merges at all stops building deltas once the
epoch has 2 × `mergeDeltaCount` delta segments, so deltas cannot pile up without bound
while no merge-capable host runs. This is step 4 of the
[builder loop](builder.md#the-builder-loop). It means a function host never claims work
it cannot finish, a due merge never blocks deltas on a host that cannot run it, and a
stream of deltas never starves a merge.

A host also declares whether it can merge in one process, which needs a host that can
hold a merge for `maxMergeSeconds`. A function host whose coordinator yields between
stages cannot, so it runs its merges as stored tasks that resume across invocations, as
it runs a replace's rebuild or a transaction over the caps, in the `parallel`
[rebuild mode](builder.md#rebuild-modes) when the builder's mode is `single`. It can
therefore merge an index of any size, and gets no back pressure.

## The safety allow list

Local against remote is the one mode where a developer's laptop holds credentials that can
write to real buckets. To keep a laptop from ever writing to production storage, the local
hosts refuse to start against S3 unless every configured bucket, durable and serving,
appears in an explicit allow list of development buckets, given with `--allow-bucket` or
`QUARRY_ALLOWED_BUCKETS`. An empty or missing allow list refuses every bucket. The check
runs before any storage call, in every local command, so a mistaken configuration fails at
startup rather than partway through a build.

## Where performance is checked

**Planned, not built:** guarding read budgets in local mode, where a counting store and a
latency store let tests start fresh engines and assert cold and warm reads per query
([testing](testing.md#read-budget-tests)).

Wall-clock latency is validated only remotely, from the same region as the buckets,
because a laptop's network distance from the cloud makes latency numbers meaningless.
