# quarry-node

A Node.js binding for Quarry: the npm package `@silvermine/quarry`. It gives a JavaScript
or TypeScript host the [producer API](../../docs/producers.md#the-producer-api) and the
engine's [entry points](../../docs/run-modes.md#hosts). The package also contains
`lambda/bootstrap`, the [Lambda hosts](../../docs/run-modes.md#lambda-hosts) built for
Linux x64, so one package supplies a deployment's Node.js functions and its build and task
functions.

```bash
cd crates/quarry-node
npm run build -- --linux
npm test
npm pack
```

`npm run build` builds the binding for this machine. With `--linux`, it also builds the
binding and `lambda/bootstrap` for Linux x64 with `cargo zigbuild`. Install `zig` and
`cargo-zigbuild` first, and add the Rust target `x86_64-unknown-linux-gnu`. The package
contains one `.node` file for each platform, and `index.js` loads the file for the
platform it runs on: macOS on arm64, or Linux on x64 with glibc 2.28 or later. Git ignores
every file that the build makes.

## Use

```js
const { open } = require('@silvermine/quarry');

const quarry = await open({ durableBucket: 'my-durable', servingBucket: 'my-serving--use1-az4--x-s3' });

const transaction = await quarry.beginReplace('articles', { schema });

await transaction.upsert({
   id: 'article-48112',
   fields: { title: { exact: [ 'storm', 'closes', 'harbor', 'bridge' ] } },
   stored: { title: 'Storm Closes Harbor Bridge' },
});

const commitId = await transaction.commit();

await quarry.build('articles');
await quarry.status('articles', commitId); // { state: 'applied', epoch: 1 }

const response = await quarry.search({ index: 'articles', tokens: { exact: [ 'harbor' ] } });
```

[`index.d.ts`](index.d.ts) declares every function, option, and error code.

   * **One `Quarry` for each process.** `open` makes one engine, with its memory cache,
     and one producer. Call it one time and keep the result. A `Quarry` reads the list of
     epochs again only after the index's `refreshSeconds`, as each
     [query worker](../../docs/query.md#reader-protocol) does.
   * **Stores.** `durableBucket` and `servingBucket` select the S3 adapters, with the
     credentials and the region of the environment. `dataDirectory` selects two local
     folders, as the [`quarry` command](../../docs/run-modes.md#the-command-line-tool)
     does. The binding has no [allow list](../../docs/run-modes.md#the-safety-allow-list),
     so the host selects the buckets.
   * **JSON.** Documents, schemas, requests, responses, and records are the JSON that the
     Quarry documents specify. The binding sends them to Rust as text and does not rename
     a field.
   * **Errors.** Each failure rejects with an `Error`. Its `message` is Quarry's text, and
     its `code` is the kind of failure: `InvalidRequest` for a document or a request that
     Quarry refuses, `NotFound`, `CorruptData`, `Other` for storage and all other
     failures, and `InvalidArg` for an argument that the binding refuses.
   * **Transactions.** An invalid document rejects, and the transaction stays open without
     it. Await each call before the next call. After `commit`, the transaction is closed.
   * **Build and garbage collection.** `build` and `gc` run in the process, on a thread of
     their own, in the `single` [rebuild mode](../../docs/builder.md#rebuild-modes). A
     function host with a time limit uses the build host in `lambda/bootstrap` for
     rebuilds and merges.

## The local replica

Vector reads are never cached in memory, so a host with local disk gives `open` a
`replicaDirectory` and a `replicaMb`, and the binding keeps a
[local replica](../../docs/query.md#the-local-replica) of the vector objects it reads.
`warm` copies every object of an index before its first query, and `replicaStats` tells
what the replica holds.

## Not included

Quarry has a second way to run searches on AWS Lambda: the function whose executable is in
`lambda/bootstrap`, started with `QUARRY_HOST=query`
([run modes](../../docs/run-modes.md)). That function does three things for its local
replica that the binding does not do. A program that uses the binding on Lambda does them
itself, or lives without them:

   * **Copies after each response.** Lambda stops a function between requests, so the
     copies to the replica run only while a request runs. The function keeps each request
     open for a few seconds after it sends the response, so that copies go on
     ([warming a new worker](../../docs/query.md#warming-a-new-worker)). With the binding,
     a replica fills more slowly on Lambda.
   * **A list of indexes to copy at start.** The function reads the list from its
     configuration. With the binding, the program calls `warm` for each index.
   * **Query counts for each index.** The function counts the queries of each index, and
     copies only the indexes that are busy. The binding copies the vector objects of each
     index that a query with a vector reads, and removes the copies that were read least
     recently when the replica is full.
