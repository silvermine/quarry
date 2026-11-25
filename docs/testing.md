# Testing

Quarry's performance comes from reading few, small, predictable objects: a bounded number
of dependent storage rounds per query, and a known set of blocks in each. That property
can regress silently. A change that adds one extra round, or fetches a whole posting file
where it used to fetch a block, still returns correct results; it is just slower in
production. So the plan is to test the reads themselves, locally and deterministically,
instead of relying on latency measurements that a laptop cannot make meaningfully.

The tools for this ship in the `quarry` crate's `testing` module: an in-memory store, a
counting store, a latency store, and a fixed clock. They work because the engine reaches
storage only through the [`BlobStore` interface](storage.md#blobstore) and time only
through the [`Clock` interface](storage.md#clock), so a test can wrap or replace both
without touching the engine. Wall-clock latency is still validated, but only remotely,
from the same region as the buckets ([run
modes](run-modes.md#where-performance-is-checked)).

**Planned, not built:** [read-budget tests](#read-budget-tests) and their helpers. No test
uses the counting store or the latency store yet; the suite uses the in-memory store and
the fixed clock. [What the suite covers](#what-the-suite-covers) describes the tests that
exist.

## Counting store

A counting store wraps any `BlobStore` and records every call: the operation, the key, the
byte range if any, and the bytes returned or written.

**Planned, not built:** attributing each call to a query round. The store has a `round`
field for it, which is always `None`, because the engine does not name its rounds yet.
Once it does, a test can say not just "this query read 400 KB" but "this query read 400 KB
in round 1 and nothing in round 2," and the store's totals can be checked against the
`rounds` field of the [query record](observability.md#query-records).

## Latency store

A latency store wraps any `BlobStore` and delays each call by a configurable amount per
tier, so a local run's wall time approximates the remote shape:

| Tier | Default delay |
| --- | --- |
| Serving tier | 7 ms per read |
| Durable tier | 30 ms per call |

Delays apply per call, and calls inside one round still run in parallel, so a query's
local wall time grows with its number of dependent rounds rather than its number of
requests, as it does remotely. The latency store makes round-count regressions visible in
timing during local development. It does not make local latency numbers meaningful as
measurements.

## Fixed clock and seeded randomness

A **fixed clock** is a `Clock` whose time a test sets and advances explicitly. Combined
with **seeded random sources** for every random choice the engine makes (the random bytes
of KSUIDs, claim nonces, and temporary file names), it makes builds byte-reproducible:
building the same fixture transactions twice produces the same object keys and identical
bytes.

Reproducibility lets time-dependent rules (claim leases, build deadlines, and the check
that a transaction stayed open no longer than `maxTransactionSeconds`) be tested at exact
boundaries. **Planned, not built:** building a fixture index and comparing every object
with a checked-in copy, so any change to any byte of any format shows up as a diff,
intended or not.

Storage time is separate. Last-modified times come from the store, not the clock
([storage](storage.md#blobstore)), so they do not affect object bytes. Tests that need to
age objects or control when files appear to have been written, such as claim, window,
future-dated, and garbage-collection tests, use the in-memory store, whose last-modified
times come from a function the test controls.

## Read-budget tests

**Planned, not built:** read-budget tests. No test asserts a query's rounds, requests, or
bytes yet. This section is the design.

A read-budget test pins down what a set of queries costs in storage reads:

   1. Build an index from fixture transactions, with the fixed clock and seeded
      randomness, in [local mode](run-modes.md).
   2. Start a fresh engine with empty caches, over counting stores.
   3. Run a fixed query set. For each query, assert the **cold** run's dependent rounds,
      requests, and bytes against the query's budget.
   4. Run the same query set again on the same engine. Assert that the **warm** repeat
      of each query without a vector makes zero reads, and that a vector query's repeat
      reads only its vector ranges.

The budgets are recorded from the implementation's own runs over the fixture index and
tightened over time as the implementation improves. A test fails when a query exceeds its
budget, and a run that comes in well under budget is the signal to lower it. Budgets are
kept per query, not as totals, so a regression points at the query shape that caused it.

Because the fixture build is byte-reproducible, a read budget changes only when the
engine's reads change or the fixture does, never because of incidental differences between
runs.

## What the suite covers

`cargo test --workspace` runs the tests. They sit beside the code they check, in
`#[cfg(test)]` modules, plus one end-to-end file, `crates/quarry/tests/ranking_lists.rs`.
They need no network and no cloud account.

   * **Formats.** Each module under `crates/quarry/src/formats/` decodes bytes the test
     writes by hand, checks that encoding gives back what decoding read, and rejects
     truncated or malformed input: the file header, dictionaries, postings, positions,
     bitmaps, fast values, the document store, permissions, tombstones, vectors, and
     segment metadata.
   * **Permissions.** `formats/permissions.rs` evaluates the subset-match predicate on
     chosen claims and audiences, and reads back an index the writer produced.
   * **Schemas and settings.** Canonical JSON, schema defaults, refusing unknown
     properties, and settings validation.
   * **Producers.** Validation of each operation, parts and commit records, compressed
     parts, splitting a large transaction into parts, the shortcuts, status, retrying one
     commit key until the deadline, and abandoning a dropped transaction.
   * **The builder.** Applying transactions in commit order, rejecting a transaction with
     a missing part or a future-dated commit record, claims and their leases, back
     pressure, merges and rebuilds as stored tasks, every rebuild mode writing the
     segments a one-pass merge writes, the version rule for remembered deletes, and
     rollback.
   * **Races, in part.** `creates_exactly_once_with_sidecar` runs concurrent
     `put_if_absent` calls on one key against the file-system adapter and asserts exactly
     one `created`. `creates_once_and_confirms` checks [create with
     confirmation](storage.md#create-with-confirmation) on the in-memory store. Other
     tests run two builders one after the other, not at once:
     `one_builder_wins_a_claim_and_the_next_waits_out_its_lease` for claims, and
     `a_lost_commit_starts_over_on_the_winner` for a loser that reports `commitLost`.
   * **Garbage collection.** The retention set, markers, grace periods, abandoned and
     orphaned objects, commit-record cleanup, the serving-tier sweep, local temporary
     files, and a second collector finding nothing left to do.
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
     the range of a version; `npm test` in that crate, after `npm run build`, runs a
     replace, a build, queries, and garbage collection through the binding over local
     folders.

## Golden tests

These tests compare the engine with golden dumps of a real index. The dumps and the index
are not in the repository, so a plain `cargo test` proves nothing with them. The tests
marked ignored need `cargo test -- --ignored` as well as their variables, and fail without
those variables. The others always run, and return at once without theirs.

| Test | Where | Variables | What it checks |
| --- | --- | --- | --- |
| `dumps_golden_view` (ignored) | `engine.rs` | `QUARRY_GOLDEN_DATA`, `QUARRY_GOLDEN_CASES`, `QUARRY_GOLDEN_OUT` | Nothing itself: it writes what the read side sees of a local index, for comparison with a golden dump of the same cases |
| `matches_the_golden_results_on_a_real_index` (ignored) | `query/vector.rs` | `QUARRY_VECTOR_GOLDEN`, `QUARRY_VECTOR_SEGMENTS` | Per-segment vector search results |
| `gets_what_searches_return` (ignored) | `query/get.rs` | `QUARRY_GOLDEN_DATA`, `QUARRY_GOLDEN_REQUESTS` | Every hit a search returns comes back from a get, in order, with the same stored fields |
| `matches_the_golden_reads_on_a_real_index` | `query/segment_reader.rs` | `QUARRY_READER_GOLDEN`, `QUARRY_GOLDEN_DATA` | Every value and request count of the recorded reads |
| `matches_the_golden_state_on_a_real_index` | `query/segment_state.rs` | `QUARRY_STATE_GOLDEN`, `QUARRY_GOLDEN_DATA` | Eligibility verdicts and child lookups |
| `matches_the_golden_validation` | `producer/format.rs` | `QUARRY_PRODUCER_GOLDEN` | Every case of a validation dump |
| `matches_the_golden_compiler` | `synonyms/compile.rs` | `QUARRY_SYNONYM_GOLDEN` | Parsing, compiling, and linting synonym rules |

The `quarry-bench` crate does the same for whole queries. It runs the requests in golden
files over a local index, checks that each returns exactly the golden hits, IDs and scores
in order, and compares wall and processor time with the times the golden run recorded.

## Planned tests

**Planned, not built:** the tests in this section, besides the [read-budget
tests](#read-budget-tests) above and the [brute-force
reference](ranking.md#how-to-test-it) for exactness. The suite has no property-testing
dependency and no fixtures directory, and no test stops a builder partway through a
commit. The design:

   * **Permission predicate properties.** Property-based tests generate random document
     audiences and caller claims and check that the engine's visibility, computed from the
     permission index and groups by the compiled subset-match predicate, agrees with a
     direct reference implementation of the rule in [permissions](formats/permissions.md)
     on every case. A permission check is a security boundary, so it is tested against an
     independent statement of the rule, not just examples.
   * **Golden byte fixtures.** Every binary format has checked-in fixture files with known
     contents: every magic code in the [format conventions](formats/README.md), plus the
     manifest. Tests decode each fixture and check every field, and encode the same
     contents and check the bytes match exactly. This pins the formats independently of
     the builder, so an independent implementation can be checked against the same
     fixtures.
   * **Concurrency.** Tests race many concurrent `put_if_absent` calls on one key against
     every adapter, not only the file-system one, and assert exactly one `created`, and
     that no reader ever sees a partial object. Tests drop the response of a successful
     create and assert that [create with
     confirmation](storage.md#create-with-confirmation) reports `created` on the retry.
     Tests run two builders against one index at once and assert that exactly one commits
     each epoch, that the loser's build record reports `claimHeld` or `commitLost`, that
     readers only ever see whole epochs, and that garbage collection later removes the
     loser's objects.
   * **Crash points.** Tests stop a builder at each step of the commit order: after
     writing some segment objects, after writing all of them, partway through the mirror
     to the serving tier, after the mirror but before the commit-log entry, and after the
     commit-log entry. After each stop, they assert that readers see either the previous
     epoch or the new one, never a mixture; that a new builder makes progress; and that
     garbage collection eventually removes every abandoned object. Tests also pause a
     builder past its deadline while another commits its epoch, and assert that garbage
     collection may then remove the paused builder's objects and that its late commit
     loses. The file-system adapter gets the same treatment for its own steps: a crash
     after writing the temporary file, after the link but before the sidecar, and between
     deleting a body and its sidecar.
