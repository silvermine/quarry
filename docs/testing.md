# Testing

Quarry is fast because it reads few, small, predictable objects: a bounded number of
dependent storage rounds per query, and a known set of blocks in each round. That property
can regress with no visible sign. A change that adds one round, or that fetches a whole
posting file where it fetched one block before, still returns correct results. It is only
slower in production. The plan is therefore to test the reads themselves, locally and
deterministically. The plan does not rely on latency measurements, because a laptop cannot
make them meaningfully.

The tools for this are in the `testing` module of the `quarry` crate: an in-memory store,
a counting store, a latency store, and a fixed clock. They work because the engine gets to
storage only through the [`BlobStore` interface](storage.md#blobstore) and to time only
through the [`Clock` interface](storage.md#clock). A test can therefore wrap or replace
both without a change to the engine. Wall-clock latency is still validated, but only
remotely, from the same region as the buckets
([run modes](run-modes.md#where-performance-is-checked)).

**Planned, not built:** [read-budget tests](#read-budget-tests) and their helpers. No test
uses the counting store or the latency store yet. The suite uses the in-memory store and
the fixed clock. [What the suite covers](#what-the-suite-covers) describes the tests that
exist.

## Counting store

A counting store wraps any `BlobStore` and records every call: the operation, the key, the
byte range if there is one, and the bytes returned or written.

**Planned, not built:** attributing each call to a query round. The store has a `round`
field for this. The field is always `None`, because the engine does not name its rounds
yet. When the engine names its rounds, a test can say more than "this query read 400 KB":
it can say "this query read 400 KB in round 1 and nothing in round 2." The store's totals
can then also be checked against the `rounds` field of the
[query record](observability.md#query-records).

## Latency store

A latency store wraps any `BlobStore` and delays each call by a configurable time per
tier, so the wall time of a local run approximates the remote shape:

| Tier | Default delay |
| --- | --- |
| Serving tier | 7 ms per read |
| Durable tier | 30 ms per call |

Delays apply per call, and calls in one round still run in parallel. The local wall time
of a query therefore increases with its number of dependent rounds, not with its number of
requests, as it does remotely. The latency store makes round-count regressions visible in
timing during local development. It does not make local latency numbers meaningful as
measurements.

## Fixed clock and seeded randomness

A **fixed clock** is a `Clock` whose time a test sets and advances explicitly. Tests use
it together with **seeded random sources** for every random choice that the engine makes
(the random bytes of KSUIDs, claim nonces, and temporary file names). Together they make
builds byte-reproducible: two builds of the same fixture transactions give the same object
keys and identical bytes.

Reproducibility lets tests check time-dependent rules at exact boundaries. These rules are
claim leases, build deadlines, and the check that a transaction stayed open no longer than
`maxTransactionSeconds`. **Planned, not built:** building a fixture index and comparing
every object with a checked-in copy, so that a change to any byte of any format shows as a
diff, intended or not.

Storage time is separate. Last-modified times come from the store, not the clock
([storage](storage.md#blobstore)), so they do not affect object bytes. Some tests must age
objects or control when files appear to have been written, such as claim, window,
future-dated, and garbage-collection tests. These tests use the in-memory store, whose
last-modified times come from a function that the test controls.

## Read-budget tests

**Planned, not built:** read-budget tests. No test asserts a query's rounds, requests, or
bytes yet. This section is the design.

A read-budget test sets a limit on what each query of a set costs in storage reads:

   1. Build an index from fixture transactions, with the fixed clock and seeded
      randomness, in [local mode](run-modes.md).
   2. Start a new engine with empty caches, over counting stores.
   3. Run a fixed query set. For each query, assert the dependent rounds, requests, and
      bytes of the **cold** run against the query's budget.
   4. Run the same query set again on the same engine. Assert that the **warm** repeat of
      each query without a vector makes zero reads, and that the repeat of a vector query
      reads only its vector ranges.

The budgets are recorded from the implementation's own runs over the fixture index. They
are made tighter over time as the implementation improves. A test fails when a query
exceeds its budget. A run that is well under budget is the signal to lower the budget.
Budgets are kept per query, not as totals, so a regression points to the query shape that
caused it.

Because the fixture build is byte-reproducible, a read budget changes only when the
engine's reads change or the fixture changes. It never changes because of incidental
differences between runs.

## What the suite covers

`cargo test --workspace` runs the tests. They are beside the code that they check, in
`#[cfg(test)]` modules. There is also one end-to-end file,
`crates/quarry/tests/ranking_lists.rs`. The tests need no network and no cloud account.

   * **Formats.** Each module under `crates/quarry/src/formats/` decodes bytes that the
     test writes by hand, checks that encoding gives back what decoding read, and rejects
     truncated or malformed input. The modules cover the file header, dictionaries,
     postings, positions, bitmaps, fast values, the document store, permissions,
     tombstones, vectors, and segment metadata.
   * **Permissions.** `formats/permissions.rs` evaluates the subset-match predicate on
     chosen claims and audiences, and reads back an index that the writer produced.
   * **Schemas and settings.** Canonical JSON, schema defaults, refusing unknown
     properties, and settings validation.
   * **Producers.** Validation of each operation, parts and commit records, compressed
     parts, splitting a large transaction into parts, the shortcuts, status, retrying one
     commit key until the deadline, and abandoning a dropped transaction.
   * **The builder.** Applying transactions in commit order, rejecting a transaction with
     a missing part or a future-dated commit record, claims and their leases,
     back-pressure, merges and rebuilds as stored tasks, every rebuild mode writing the
     segments that a one-pass merge writes, the version rule for remembered deletes, and
     rollback.
   * **Races, in part.** `creates_exactly_once_with_sidecar` runs concurrent
     `put_if_absent` calls on one key against the file-system adapter and asserts exactly
     one `created`. `creates_once_and_confirms` checks
     [create with confirmation](storage.md#create-with-confirmation) on the in-memory
     store. Other tests run two builders one after the other, not at the same time:
     `one_builder_wins_a_claim_and_the_next_waits_out_its_lease` for claims, and
     `a_lost_commit_starts_over_on_the_winner` for a loser that reports `commitLost`.
   * **Garbage collection.** The retention set, markers, grace periods, abandoned and
     orphaned objects, commit-record cleanup, the serving-tier sweep, local temporary
     files, and a second collection run that finds nothing left to do.
   * **Queries.** Lexical accumulators, the skipping margin and floor, posting ranges,
     phrase costs, pair terms, nearest vector rows, and falling back to the durable tier.
     `ranking_lists.rs` checks, on a small index built in memory, how a request's filters
     and retrieval lists shape results.
   * **Synonyms.** Parsing, compiling, linting, storing, and expanding synonym sets.
   * **Storage and caches.** Key validation and listing order, the disk cache, the local
     replica, the LRU cache, and index heat.
   * **Hosts.** In `quarry-cli`, the allow list, watcher wake-ups and debouncing, reading
     `quarry load` input, and the options passed to child processes. In `quarry-lambda`,
     which indexes an S3 event notification wakes. In `quarry-node`, the error codes and
     the range of a version. Also in `quarry-node`, `npm test`, after `npm run build`,
     runs a replace, a build, queries, and garbage collection through the binding over
     local folders.

## Golden tests

These tests compare the engine with golden dumps of a real index. The dumps and the index
are not in the repository, so a plain `cargo test` proves nothing with them. The tests
marked ignored need `cargo test -- --ignored` and also their variables, and fail without
those variables. The other tests always run, and return immediately when their variables
are not set.

| Test | Where | Variables | What it checks |
| --- | --- | --- | --- |
| `dumps_golden_view` (ignored) | `engine.rs` | `QUARRY_GOLDEN_DATA`, `QUARRY_GOLDEN_CASES`, `QUARRY_GOLDEN_OUT` | Nothing itself: it writes what the read side sees of a local index, for comparison with a golden dump of the same cases |
| `matches_the_golden_results_on_a_real_index` (ignored) | `query/vector.rs` | `QUARRY_VECTOR_GOLDEN`, `QUARRY_VECTOR_SEGMENTS` | Per-segment vector search results |
| `gets_what_searches_return` (ignored) | `query/get.rs` | `QUARRY_GOLDEN_DATA`, `QUARRY_GOLDEN_REQUESTS` | Every hit that a search returns comes back from a get, in order, with the same stored fields |
| `matches_the_golden_reads_on_a_real_index` | `query/segment_reader.rs` | `QUARRY_READER_GOLDEN`, `QUARRY_GOLDEN_DATA` | Every value and request count of the recorded reads |
| `matches_the_golden_state_on_a_real_index` | `query/segment_state.rs` | `QUARRY_STATE_GOLDEN`, `QUARRY_GOLDEN_DATA` | Eligibility verdicts and chunk lookups |
| `matches_the_golden_validation` | `producer/format.rs` | `QUARRY_PRODUCER_GOLDEN` | Every case of a validation dump |
| `matches_the_golden_compiler` | `synonyms/compile.rs` | `QUARRY_SYNONYM_GOLDEN` | Parsing, compiling, and linting synonym rules |

The `quarry-bench` crate does the same for whole queries. It runs the requests in golden
files over a local index. It checks that each request returns exactly the golden hits, IDs
and scores in order. It compares wall time and processor time with the times that the
golden run recorded. With `--chunks <json>`, it also runs each request with that JSON as
its [`chunks`](query.md#chunks) option, checks that the chunks change no hit, and reports
the time that they add. Its `cold` mode drops the files of the index from the page cache
before each request. It fails when the drop fails, and warns when part of the index stays
in the page cache.

## Comparing two builds

The `quarry-replay` binary of the `quarry-bench` crate tells whether a change of the
engine changes any answer, and what the change costs. It needs no golden files, only two
builds of `quarry-server`, an index, and a file of requests. Each line of the file is a
JSON object with an `index` and a `request`.

```bash
quarry-replay run --url http://127.0.0.1:8080 --requests requests.jsonl --out before.jsonl
quarry-replay run --url http://127.0.0.1:8081 --requests requests.jsonl --out after.jsonl
quarry-replay compare --before before.jsonl --after after.jsonl
```

`run` sends the requests to a server and stores each answer with its times and its reads.
`--concurrency` sets how many requests are in flight. `--rate` sends them at random times
of that mean rate instead, whether or not the server keeps up, and `--passes` repeats
them. `--count` and `--weights` draw requests in the proportions of a file of index
weights, for a mixed load. `--seed` makes two runs draw the same requests. A request
that gets no answer is stored with status 0. `quarry-replay help` lists all the flags.

`compare` first prints the costs, with the spread between passes as a measure of the
noise. Then it prints how many answers are equal byte for byte without their
[`reads`](query.md#response). For each kind of difference, it prints the number, the
size, and the worst cases. `Kind` in `differences.rs` says what each kind and its size
mean. The command fails when anything differs, and also when a request is an error on
both sides. When a change must change answers, `--allow top10=0.01` allows a kind in 1%
of the requests. `--allow score=0:0.001` allows any number of differences of size 0.001
or less.

First compare a build with itself. A difference there comes from the run and not from a
change.

## The 0.8 index fixture

`crates/quarry/tests/fixtures/index-0.8` is a small index that the builder and producer of
version 0.8 wrote, before "chunk" replaced "child". It also holds a committed transaction
that no build applied. `tests/old_chunk_words.rs` copies the index into memory stores, and
checks that this version searches the index, builds on it, and keeps its schema hash
([names before "chunk"](formats/README.md#names-before-chunk)).

To make the fixture again, copy `crates/quarry/tests/fixtures/make_index_0_8.rs` into
`crates/quarry/tests/` of a checkout of `v0.8.0`, and run it there:

```bash
FIXTURE_OUT=/tmp/index-0.8 cargo test -p silvermine-quarry --test make_index_0_8
```

Then put the `durable` and `serving` folders that the run writes in place of those of the
fixture. The new fixture has other KSUIDs, so the tests read no fixed key.

## Planned tests

**Planned, not built:** the tests in this section, besides the
[read-budget tests](#read-budget-tests) above and the
[brute-force reference](ranking.md#how-to-test-it) for exactness. The suite has no
property-testing dependency and no fixtures of the binary formats (only
[the 0.8 index fixture](#the-08-index-fixture)), and no test stops a builder partway
through a commit. The design:

   * **Permission predicate properties.** Property-based tests generate random document
     audiences and caller claims. The engine computes visibility from the permission index
     and groups with the compiled subset-match predicate. The tests check that this
     visibility agrees, on every case, with a direct reference implementation of the rule
     in [permissions](formats/permissions.md). A permission check is a security boundary,
     so it is tested against an independent statement of the rule, not only against
     examples.
   * **Golden byte fixtures.** Every binary format has checked-in fixture files with known
     contents: every magic code in the [format conventions](formats/README.md), plus the
     manifest. Tests decode each fixture and check every field. They also encode the same
     contents and check that the bytes match exactly. This tests the formats independently
     of the builder, so an independent implementation can be checked against the same
     fixtures.
   * **Concurrency.** Tests race many concurrent `put_if_absent` calls on one key against
     every adapter, not only the file-system adapter. They assert exactly one `created`,
     and that no reader ever sees a partial object. Tests drop the response of a
     successful create and assert that
     [create with confirmation](storage.md#create-with-confirmation) reports `created` on
     the retry. Tests run two builders against one index at the same time. They assert
     that exactly one builder commits each epoch, that the loser's build record reports
     `claimHeld` or `commitLost`, that readers see only whole epochs, and that garbage
     collection later removes the loser's objects.
   * **Crash points.** Tests stop a builder at each step of the commit order: after it
     writes some segment objects, after it writes all of them, partway through the mirror
     to the serving tier, after the mirror but before the commit-log entry, and after the
     commit-log entry. After each stop, they assert that readers see the previous epoch or
     the new epoch, never a mixture; that a new builder makes progress; and that garbage
     collection eventually removes every abandoned object. Tests also pause a builder past
     its deadline while another builder commits its epoch. They assert that garbage
     collection can then remove the paused builder's objects and that its late commit
     loses. The file-system adapter gets the same tests for its own steps: a crash after
     writing the temporary file, after the link but before the sidecar, and between
     deleting a body and its sidecar.
