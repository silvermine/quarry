# Quarry on AWS Lambda

This page tells how to search with Quarry in an AWS Lambda function, and what a function
must set up so that its searches are fast. [Run modes](run-modes.md) gives the function
hosts that build and maintain indexes, and their settings.

## Two ways to search

   * **The Node.js binding in your own function.** Your function loads the package
     `@silvermine/quarry` and calls `search`. The index is read in the process of your
     function, with no other function between a request and its answer. Use it when the
     program that receives the request is a Node.js function.
   * **The query function.** The package has the executable of a function that only
     searches (`QUARRY_HOST=query` in [run modes](run-modes.md#lambda-hosts)). Another
     program invokes it for each search. Use it when the caller is not a Node.js function,
     or when the searches must have their own memory and disk.

Both read the same indexes, and both do the work that this page tells. The rest of this
page is for the binding. The query function takes the same settings from its environment.

## Why a function needs local disk

A search reads small ranges of the objects of an index. The engine keeps what it read in a
memory cache, with one exception: it never keeps vector objects in memory, because they
are too large ([the caches](query.md#the-caches)). Thus, without more setup, each search
with a vector reads the vector objects of its index from storage again.

A function has temporary storage under `/tmp`. Quarry can use it in two ways:

   * **The [disk cache](query.md#the-disk-cache)** keeps the small reads of the serving
     tier, so that an instance reads each of them from storage one time.
   * **The [local replica](query.md#the-local-replica)** keeps whole copies of vector
     objects. A search with a vector reads the copy when it is complete, and storage until
     then.

Give the function enough temporary storage for both, and for whatever else it writes
there.

## Configuration

`open` takes each size and each folder in one call. Open one `Quarry` for each instance of
the function, while the module of the handler loads, and keep it:

```js
const { open, startAfterResponse, wrapHandler } = require('@silvermine/quarry');

// Lambda takes this only while the function starts. See "Work after each response".
startAfterResponse({ budgetMs: 5000 });

const quarry = open({
   durableBucket: process.env.DURABLE_BUCKET,
   servingBucket: process.env.SERVING_BUCKET,
   cacheMb: 1024,
   diskCacheDirectory: '/tmp',
   diskCacheMb: 2048,
   replicaDirectory: '/tmp',
   replicaMb: 4096,
   warmIndexes: [ 'articles-en', 'articles-es' ],
   warmObjects: 'vectors',
   hotIndexes: 20,
});

exports.handler = wrapHandler(async (event) => {
   return (await quarry).search(event.request);
});
```

| Option | What to give it |
| --- | --- |
| `cacheMb` | A part of the memory of the function. The rest is for your program |
| `diskCacheDirectory`, `diskCacheMb` | `/tmp`, in which Quarry keeps and empties only its subfolder `quarry-disk-cache`, and a part of the temporary storage |
| `replicaDirectory`, `replicaMb` | `/tmp`, in which Quarry keeps and empties only its subfolder `quarry-replica`, and room for the vector objects of the indexes that an instance searches most |
| `warmIndexes`, `warmObjects` | [Indexes to copy at start](#indexes-to-copy-at-start) |
| `hotIndexes`, `replicaMinQueries` | [Many indexes in one function](#many-indexes-in-one-function) |

`open` empties both folders. `stats` tells what the replica holds.

## Work after each response

Lambda stops an instance between requests. Thus, the copies to the replica run only while
a request runs, and a replica fills slowly.

`startAfterResponse` registers a Lambda extension in the process of the function. The
extension keeps each invocation open after the handler returns, while copies remain, for
up to `budgetMs`, and never past the deadline of the invocation. The caller has its
response when the handler returns. [Warming a new worker](query.md#warming-a-new-worker)
tells the cost: the instance takes no new request during that time.

   * **Call it while the module of the handler loads.** Lambda refuses the registration
     after the function started. The call blocks until Lambda answers, because a module
     that loads cannot wait for a promise.
   * **Record each response.** The extension waits for each call of the handler to end.
     `wrapHandler` records it. A handler that is not wrapped must call `recordResponse`
     when it resolves or rejects. If it does not, the extension holds each invocation
     until its deadline.
   * **Outside Lambda** the call does nothing and returns false, so the same program runs
     on a developer's computer.

## Indexes to copy at start

A new instance has an empty replica. `warmIndexes` names the indexes to copy as soon as
`open` resolves, most wanted first, and `warm` copies more later, for example when the
program learns that an index has a new name.

`warmObjects` tells which objects of each index to copy:

   * `vectors`: the small objects that every search reads, and the vector objects. This is
     enough to make each search with a vector read from local disk, and it is a small part
     of an index.
   * `all` (the default): every object that a search can read. A search of the index
     then reads nothing from storage, even when the instance did not read its words
     before. Use this value only when the replica has room for all of each warm index.
   * `none`: no objects. A call to `warm` with this value stops the copies for an index
     and removes the copies that the replica has. Use this value for an index that a
     different index replaced.

Each call to `warm` gives a value for its indexes. Thus a function can copy all objects
of its busiest indexes and only the vector objects of its other indexes.

A warm index stays warm. Each new epoch of an index has new objects, and a merge replaces
all of them. When a search reads a new epoch of a warm index, the binding copies the
objects of that epoch. It also removes the copies of the objects that the epoch does not
have.

## Many indexes in one function

Without more setup, the replica copies the vector objects of each index on their first
read, and removes the copies that were read least recently when it is full. A function
that serves many indexes can fill its replica with indexes that are searched one time.

`hotIndexes` makes Quarry count the searches of each index. Then the memory cache keeps
only the objects of that many most searched indexes, and the replica copies an index only
after `replicaMinQueries` searches
([sharing one worker](query.md#sharing-one-worker-across-many-indexes)).

## Permissions

A function that searches needs to read both buckets: `s3:GetObject` and `s3:ListBucket` on
the durable bucket, and `s3express:CreateSession` on the serving bucket.

A function that only searches can set `readOnlyServing`. Then its role can permit only
read-only sessions on the serving bucket ([S3 adapter](storage.md#s3-adapter)).
