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
JSON, and the Lambda build and gc hosts log and return their records.

Producers sit outside all of this: they commit transactions through the library's producer
API, which writes parts and commit records through the same `BlobStore` interface
([producers](producers.md)), so a local test harness and a production ingest service are
the same kind of program.

| Entry point | Local host (`quarry` command-line tool) | Remote host (`quarry-lambda`) |
| --- | --- | --- |
| `search` | `quarry query`, which runs one query from the command line. **Planned, not built:** `quarry serve`, an HTTP development server | A Lambda function invoked with a [query event](#the-query-host). It does not read a function URL's HTTP event, so any HTTP front end is the deployment's own, and invokes the function |
| `get` | `quarry get <index> <id>…`. **Planned, not built:** `quarry serve` | The same function as `search` |
| `suggest` | `quarry suggest`, which prints the [rewrites](query.md#suggestions-without-a-search) of one request | The same function as `search` |
| `build` | `quarry build <index>`, which builds one index once, or `quarry build --watch`, which runs the file-system watcher (or, against remote storage, the poller) plus the sweep and builds every index it is woken for | A Lambda function triggered by commit-record notifications and the scheduled sweep, for deltas within the epoch caps. A replace's rebuild, a merge, and a transaction over the epoch caps, which can take longer than one invocation, run as stored tasks in the `serial` or `parallel` [rebuild mode](builder.md#rebuild-modes) on the same functions: an invocation that returns `inProgress` or fails with [`QuarryYield`](#the-build-host) is started again at once by whatever runs the function, and the sweep resumes any job left behind |
| `run_rebuild_task` | `quarry build --rebuild-mode parallel --rebuild-workers <n>`, which runs that many tasks at once in child processes | A function that the build function's `run_rebuild_tasks` hook invokes once per task, so a stage's tasks run on many instances at once |
| `gc` | `quarry gc <index>`, which also sweeps the serving tier | A Lambda function that a deployment runs on a schedule, the [gc host](#the-gc-host). Every run also sweeps the serving tier ([data objects](garbage-collection.md#step-3-data-objects)) |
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

## The command-line tool

The `quarry` command, from the `quarry-cli` crate, is the local host. It prints each
result as JSON on standard output, and errors on standard error with a failing exit code.
A request, a claims list, or a stored task given as an argument is JSON inline, `@path` to
read a file, or `-` to read standard input.

### Options of every command

| Option | Environment variable | Default | Meaning |
| --- | --- | --- | --- |
| `--data <dir>` | `QUARRY_DATA` | `./quarry-data` | The local directory that holds `durable/` and `serving/` |
| `--durable-bucket <name>` | `QUARRY_DURABLE_BUCKET` | None | Use this S3 bucket as the durable tier instead of `--data`. Give it and `--serving-bucket` together or not at all |
| `--serving-bucket <name>` | `QUARRY_SERVING_BUCKET` | None | Use this S3 bucket as the serving tier instead of `--data` |
| `--allow-bucket <name>` | `QUARRY_ALLOWED_BUCKETS` | None | A bucket the command may use ([the safety allow list](#the-safety-allow-list)). Repeat the option or separate names with commas |
| `--rebuild-mode <mode>` | None | `single` | How a replace's rebuild runs: `single`, `serial`, or `parallel` ([rebuild modes](builder.md#rebuild-modes)) |
| `--rebuild-budget <seconds>` | None | 600 | How long a serial rebuild runs per invocation |
| `--max-segment-units <n>` | None | The builder's own | Units (documents plus children) per base segment |
| `--rebuild-workers <n>` | None | None | With `--rebuild-mode parallel`, run stored rebuild tasks in this many child processes |

### Commands

| Command | What it does | Prints |
| --- | --- | --- |
| `quarry build <index>` | Builds one index until nothing is due | Its build records |
| `quarry build --watch [--sweep <seconds>] [--poll <seconds>]` | Runs the file-system watcher, or against S3 the poller, and builds every index woken, until stopped. `--sweep` sets the seconds between sweeps that wake every index (default 600), and `--poll` the seconds between polls of S3 (default 5). `--watch` cannot be combined with an index | Each build's records |
| `quarry query <request>` | Runs one search; the request names its index | The response |
| `quarry get <index> <id>… [--epoch <n>] [--claims <claims>]` | Reads documents by ID, from epoch `<n>` instead of the newest, as a caller with these claims | The documents and versions |
| `quarry gc <index>` | Collects one index's garbage, and sweeps the serving tier | A collection record |
| `quarry rollback <index> <epoch>` | Restores an epoch in the retention set as the next epoch | A build record |
| `quarry load <index> <file>… --schema <path> [--replace-version <n>] [--compress-parts]` | Commits the upserts in JSON Lines files as one replace, to load a test corpus | `{ index, commit, upserts }` |
| `quarry write <index> [<file>…] [--delete-where <filter>]… [--delete-version <n>] [--compress-parts]` | Commits the upserts in JSON Lines files as one transaction against the live schema, after optional filter deletes | `{ index, commit, upserts, filterDeletes }` |

A hidden command, `quarry rebuild-task <task>`, runs one stored rebuild task.
`--rebuild-workers` starts these as its child processes.

### Loading and writing documents

`quarry load` and `quarry write` go through the [producer
API](producers.md#the-producer-api), so they validate each line as they add it and commit
like any producer. Neither runs a build. Each line of a file is one upsert in the [part
format](producers.md#operations), with these allowances: `op` may be left out, but any
value other than `upsert` is refused, so a file cannot carry deletes; `version` may be
left out, which means the transaction's begin time; and blank lines are skipped.

   * **`--schema <path>`** (`load` only, required) is a file holding the index schema, or
     a JSON object without `fields` whose `schema` key holds it.
   * **`--replace-version <n>`** (`load` only) removes documents the load does not carry
     whose versions are below `<n>`. It is required when the files' upserts carry their
     own versions ([replace](producers.md#replace)).
   * **`--delete-where <filter>`** (`write` only) deletes every document whose keyword
     field holds one of the values, written `field=value[,value...]`. Give it more than
     once to combine filters with AND. `filterDeletes` in the output counts these filters.
   * **`--delete-version <n>`** (`write` only) is the filter deletes' version. It is
     required when the files' upserts carry their own versions.
   * **`--compress-parts`** compresses each part with gzip before uploading it, for a slow
     link to storage ([parts](producers.md#parts)).

## Lambda hosts

The `quarry-lambda` crate builds one `bootstrap` binary for four function hosts.
`QUARRY_HOST` selects the host, and any value other than these stops the function at
startup:

| `QUARRY_HOST` | Host | Does |
| --- | --- | --- |
| `query`, or unset | [Query host](#the-query-host) | Answers one search or one get by ID per invocation |
| `build` | [Build host](#the-build-host) | Builds the indexes its event names, and fans a stored-task job's tasks out to the task function |
| `task` | [Task host](#the-task-host) | Runs one stored rebuild or merge task |
| `gc` | [Gc host](#the-gc-host) | Collects the garbage of the index its event names, or of every index |

### Environment variables

A number that does not parse counts as unset. Every host needs both buckets.

| Variable | Used by | Default | Meaning |
| --- | --- | --- | --- |
| `DURABLE_BUCKET` | Every host | Required | The durable tier's bucket |
| `SERVING_BUCKET` | Every host | Required | The serving tier's bucket. The query host reads it through the S3 Express One Zone adapter, and the other hosts through the S3 adapter |
| `THREADS` | Every host | 1 | Runtime worker threads. 1 runs a single-threaded runtime |
| `MAX_SEGMENT_UNITS` | Build, task | The builder's default | The most units (documents plus children) one segment of a rebuild or a merge holds, which bounds the memory of the task that writes it ([rebuild modes](builder.md#rebuild-modes)). Lower it for an index with large documents |
| `MAX_SOCKETS` | Query | 64 | Serving-tier reads in flight at once |
| `CACHE_MB` | Query | The engine's default | The in-memory block cache's size, in MiB ([the caches](query.md#the-caches)) |
| `WARM_SERVING` | Query | On | Opens the serving tier's connection and session as an engine starts, while a cold query lists the log. Only `false` turns it off |
| `DISK_CACHE_MB` | Query | Off | The [disk cache](query.md#the-disk-cache)'s size in MiB, kept under `/tmp` |
| `REPLICA_MB` | Query | Off | The [local replica](query.md#the-local-replica)'s size in MiB, kept under `/tmp` |
| `REPLICA_STREAMS` | Query | 1 | Ranged reads in flight while copying to the replica |
| `REPLICA_MIN_QUERIES` | Query | 4 | With `HOT_INDEXES`, the decayed query count an index needs before the replica copies its objects |
| `HOT_INDEXES` | Query | Off | How many indexes' data should stay in memory; setting it turns on query counts per index ([sharing one worker](query.md#sharing-one-worker-across-many-indexes)) |
| `WARM_INDEXES` | Query | None | Comma-separated indexes to copy to the replica as an environment starts, most wanted first; needs `REPLICA_MB` ([warming a new worker](query.md#warming-a-new-worker)) |
| `WARM_AFTER_MS` | Query | 5000 | How long after each response background copies may run; 0 turns this off |
| `TASK_FUNCTION` | Build | None | The function that runs stored tasks. A build that reaches a stage of stored tasks fails without it |

Function failures carry an error type. Every host reports `QuarryError`, and the build
and gc hosts also report `QuarryYield` ([build host](#the-build-host),
[gc host](#the-gc-host)).

### The query host

The event is a search, a get by ID, or a suggest, each with an optional `mode`:

```json
{ "request": { "index": "articles", "tokens": { "exact": [ "solar" ] } }, "mode": "warm" }
```

```json
{ "get": { "index": "articles", "ids": [ "doc-48112" ], "epoch": 42, "claims": [] }, "mode": "warm" }
```

```json
{ "suggest": { "index": "articles", "tokens": { "exact": [ "solr" ] }, "repair": { "variant": "exact" } } }
```

`request` is a [search request](query.md#request). In `get`, `epoch` and `claims` are
optional. `suggest` is a search request too. An event with `get` is a get, else one with
`suggest` is a suggest, and one with none of the three fails. `mode` picks what the
call reuses, and a deployment's own queries usually want `warm`:

| `mode` | What the call uses |
| --- | --- |
| `cold` (the default, and any unknown value) | A new engine, new S3 clients, and a new serving store, so nothing is cached, no connection is open, and neither the disk cache nor the replica is used |
| `coldcache` | A new engine over this environment's S3 client and serving store, so the engine's caches are empty but connections are open, and the disk cache and the replica apply if configured |
| `warm` | This environment's engine. The first such call also starts the `WARM_INDEXES` copies |

The answer holds the fields below, plus the result. A search's result is the
[response](query.md#response)'s `epoch`, `reads`, `candidates`, `hits`, and `belowFloor`,
`facets`, and `rewrites` when set, without `index` or `depth`. A get's result is the [get
response](query.md#get-by-id), and a suggest's is the [suggest
response](query.md#suggestions-without-a-search).

| Field | Meaning |
| --- | --- |
| `ms` | Wall time inside the function for this call, in milliseconds |
| `cpuMs` | Processor time the process used during this call, in milliseconds |
| `isNewEnvironment` | Whether this is the execution environment's first invocation |
| `environment` | A name for this execution environment, so a caller can tell environments apart |
| `sinceLoadMs` | Milliseconds from when the binary loaded to when this call started |
| `replica` | `{ readyObjects, readyBytes, pendingObjects }`; present once the environment has made its replica, which takes `REPLICA_MB` and a `warm` or `coldcache` call |
| `diskCache` | `{ objects, bytes }`; present once the environment has made its disk cache, which takes `DISK_CACHE_MB` and a `warm` or `coldcache` call |

When `WARM_AFTER_MS` is above 0, the host registers an extension in its own process that
keeps each invocation open after the handler returns, while copies remain ([warming a new
worker](query.md#warming-a-new-worker)).

### The build host

The build host always uses the `parallel` [rebuild mode](builder.md#rebuild-modes), and
runs merges as stored tasks, since either can outlast one invocation. The event says what
to build:

| Event | What the host does | Returns |
| --- | --- | --- |
| `{ "rollback": { "index": "articles", "epoch": 41 } }` | Commits a [rollback](builder.md#rollback) | One build record |
| `{ "index": "articles" }` | Builds that index until nothing is due | An array of build records |
| An S3 event notification, `{ "Records": [ … ] }` | Builds each index named by a `changes/{indexId}/commits/…` key, and ignores other keys | An array of build records |
| Anything else, such as a scheduled sweep | Builds every index with a folder under `changes/` | An array of build records |

Apart from a rollback, the host also writes its build records to its log. For each task of
a stage, it invokes `TASK_FUNCTION` once, and it waits for them all.

**`QuarryYield`.** Before a stage or a commit it might not finish in the time left, the
host fails the invocation with the error type `QuarryYield` instead of `QuarryError`,
after logging the records it has so far. This is not a failure. Whatever runs the
function, such as a workflow, should run it again with a full invocation: stored task
outputs carry over, and the builder claims the epoch only once every task is done. Nothing
in `quarry-lambda` starts that next run.

### The task host

The build host invokes this function once per task. The event is the task as the builder
stored it, and the answer is `{ "ms": <wall time> }`. A failed task is a function failure,
which fails the build host's stage.

### The gc host

The gc host runs [garbage collection](garbage-collection.md), and a deployment runs it on
a schedule. Each run of an index is a full run with the serving-tier sweep
([data objects](garbage-collection.md#step-3-data-objects)). The host keeps no list of
work: [the collection steps](garbage-collection.md#the-collection-steps) say how a run
knows what to collect. The host reads no environment variable of its own. The event says
which indexes to collect:

| Event | What the host does | Returns |
| --- | --- | --- |
| `{ "index": "articles" }` | Collects that index | One [collection record](observability.md#collection-records) |
| `{ "after": "articles", "failed": [ "books" ] }`, with either key optional | Continues an earlier invocation's run of every index: collects each index whose name sorts after `after`, and keeps `failed` for the failure below | An array, as in the next row |
| Anything else, such as a scheduled event | Collects every index with a folder under `indexes/`, in name order | An array with one entry per index, in that order: its collection record, or `{ indexId, error }` when its run failed |

The host lists `indexes/` and not `changes/`, because a run deletes nothing for an index
without a log entry, and an index can have a folder under `indexes/` after the collector
deleted everything under its `changes/` folder. The host also writes what it returns to
its log, and each failed entry when its run fails.

**A failed index** does not stop the others. When no index is left, the host fails the
invocation with `QuarryError`, and the message names every failed index, those in the
event's `failed` included.

**`QuarryYield`.** The host cannot stop a collection run partway, so it starts an index
only when the invocation has 5 minutes or more left. The first index of an invocation
always starts. With less time left, the host logs the entries it has so far and fails
the invocation with the error type `QuarryYield`. The error message is the next event as
JSON, `{ "after": …, "failed": [ … ] }`: the last index the invocation finished, and the
indexes that failed so far. This is not a failure. Whatever runs the function, such as a
workflow, should invoke it again with that message as the event. Nothing is stored
between invocations, and nothing in `quarry-lambda` starts the next one. A workflow that
invokes the function again with the first event starts from the first index again, which
is safe but collects the later indexes only when an invocation has time for them all.

Give the function the longest timeout the platform allows. A run that the timeout stops
loses nothing: what it deleted stays deleted, and the next run of that index continues
([the safety argument](garbage-collection.md#the-safety-argument)). But the invocation
then fails with the platform's timeout error and no cursor.

**Permissions.** The function's role needs these actions, and no others, on the two
buckets:

| Bucket | Action | What the collector uses it for |
| --- | --- | --- |
| Durable | `s3:ListBucket` | Lists the index folders, and each index's folders under `indexes/` and `changes/` |
| Durable | `s3:GetObject` | Reads log entries, state objects, markers, and commit records, and reads each object's size before it deletes the object |
| Durable | `s3:PutObject` | Writes [markers](garbage-collection.md#step-2-log-entries) under `indexes/{indexId}/gc/` |
| Durable | `s3:DeleteObject` | Deletes objects under `indexes/` and `changes/` |
| Serving | `s3express:CreateSession` | Opens the read-write session through which the collector lists the data folders under `indexes/{indexId}/`, reads each object's size, and deletes objects. The collector writes nothing there |

## The Node.js binding

The `quarry-node` crate is a host for Node.js programs: the npm package
`@silvermine/quarry`. One `Quarry` object holds one engine and one producer, and gives a
JavaScript program the producer API and the `search`, `suggest`, `get`, `build`, and `gc`
entry points in its own process. The package also contains the Lambda hosts' `bootstrap`
for Linux x64. The [binding's README](../crates/quarry-node/README.md) describes its
options and how to build it, and [Quarry on AWS Lambda](lambda.md) tells how a function
uses it.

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
