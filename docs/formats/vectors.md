# Vector formats

Meaning-based (vector) search compares embeddings: lists of numbers, produced by a
machine-learning model outside Quarry, where similar meanings produce nearby lists.
Producers embed documents and the query caller embeds queries
([producers](../producers.md)); Quarry stores and compares the vectors it is given.
Examples on this page use 1,024-dimension float32 vectors, but every format is
dimension-count agnostic.

Each vector field in a segment is stored as four files: a binary signature matrix, an int8
rescore matrix, a row map, and a partition directory. A query uses them in three stages:

   1. Compare the query against the partition centroids and pick the nearest partitions.
   2. Scan the binary signatures in those partitions, skipping rows of documents the query
      may not return, and keep an oversampled set of the nearest rows.
   3. Rescore just those rows with the int8 vectors and fold them into documents through
      the row map.

The algorithm is specified in [ranking](../ranking.md#vector-retrieval). This page
explains why the formats look the way they do and specifies their bytes.

## Why binary signatures

Storing 1,024 float32 numbers per vector costs 4,096 bytes, and scanning hundreds of
thousands of them per query would move gigabytes. The first stage keeps only one bit per
number: is it positive or negative? That shrinks each vector 32-fold (1,024 numbers become
128 bytes) and still preserves enough of its direction to find good candidates.

Comparing two signatures is cheap: the Hamming distance, the number of bits where they
differ, is an exclusive-or (XOR) followed by a population count (popcount, counting the
1-bits in a word), and processors do both at memory speed. That makes signatures a good
prefilter.

Sign-bit quantization is a published, well-characterized technique, and how much ranking
quality it retains depends on the embedding model. That is exactly why Quarry never ranks
by Hamming distance alone: the binary stage only nominates candidates, oversampled to
eight times the query's `depth`, and the int8 stage orders them.

## Why int8 rescore vectors

After the binary stage nominates candidates, the engine rescores them with a more faithful
copy of each vector: the leading `rescoreDims` components (256 in the examples),
normalized and stored as signed integers from −127 to 127. The schema calls the count
`rescoreDims`; the manifest records it per vector field as `i8Dims`, and the byte layouts
below use that name. For 1,024-dimension vectors that copy is 16 times smaller than the
original.

Keeping only the leading components is faithful only for an embedding model trained so
that its leading dimensions carry most of the signal (often called Matryoshka-style
training). For other models, the leading components are an arbitrary slice of the
vector, and rescoring on them loses many true nearest neighbors. Such models need
`rescoreDims` equal to `dims`, which still keeps the copy four times smaller than the
original float32 vector.

This is scalar quantization: representing each number with fewer bits while preserving
what matters for comparison. int8 quantization is widely reported to retain most ranking
quality; validate it per corpus. Truncating to the leading dimensions is additionally safe
when the embedding model concentrates information there, as models trained for truncation
do. Both effects depend on the model and corpus, so a deployment validates its
`rescoreDims` against its own judged relevance data; the format works for any count.

Because only candidates are rescored, a query reads this file in small pieces: a few
hundred rows, as coalesced ranged reads. A row's address is a fixed header offset plus its
row index times `i8Dims`, so no index structure is needed. No worker ever loads a whole
matrix: a worker serves every index and can never count on one being cached, so every
query reads just the rows it rescores.

## Why IVF partitions, not a graph

Scanning every signature is fine for a small field, but the cost grows linearly with the
row count. The fix is neighborhoods. At build time, similar vectors are grouped into
partitions, each represented by one centroid signature. At query time, the engine compares
the query against the centroids (hundreds of comparisons), picks the nearest partitions,
and scans only those. The number of rows scanned (`vectorScanTarget`) is a per-request
dial that trades recall, the fraction of the true nearest rows found, for latency.

This is an inverted file index (IVF), the standard partition-the-space approach to
approximate nearest-neighbor search. Quarry builds it with k-means clustering run directly
in Hamming space over the binary signatures: centroids are majority-vote bit patterns, so
building and searching share the same bit arithmetic. Rows are stored sorted by partition,
so each partition is one contiguous range of the binary and int8 matrices, which is
exactly what ranged reads want.

Quarry deliberately does not use a graph index such as Hierarchical Navigable Small World
(HNSW). A graph search makes many dependent pointer hops, each of which must finish before
the next can start, and dependent hops are the worst access pattern against remote
storage. Contiguous partition ranges can all be requested in one parallel round.

A simpler alternative was considered and rejected: bucketing vectors by their own leading
sign bits, a form of locality-sensitive hashing (LSH). Leading sign bits split the space
along fixed axes that have nothing to do with where the data actually clusters, so near
neighbors often land in different buckets and recall suffers. Learned centroids follow the
data.

## Binary signature matrix (BSVB)

After the [file header](README.md#file-header) (record count = vector rows), row *r*
begins at byte 16 + *r* × (*dims*/8). Bit *i* of a vector is bit (*i* & 7) of byte (*i* >>
3), set when component *i* ≥ 0. Rows are in partition order.

Hamming distance is computed over 32-bit little-endian words: XOR, then popcount, summed
over the row. A vector field's `dims` must therefore be a multiple of 32.

## int8 rescore matrix (BSVQ)

After the header (record count = vector rows), row *r* begins at byte 16 + *r* × `i8Dims`,
as `i8` values. Rows are in the same partition order as the signatures. Component *i* <
`i8Dims` is stored as:

```latex
Q_i = \mathrm{clamp}\left(\mathrm{round}\left(\frac{127\, v_i}{\lVert v_{0..\mathrm{i8Dims}-1} \rVert}\right),\ -127,\ 127\right)
```

That is, the leading `i8Dims` components, normalized over those components only. The
arithmetic is fixed so that every builder and every query worker computes the same bytes:

   * Every step is in `f64`, each `f32` component widened exactly. The norm is the square
     root of the sum of the squares of components 0 to `i8Dims` − 1, each square the
     product *v*ᵢ × *v*ᵢ, summed in index order.
   * Each component is computed in exactly the order the formula is written: the product
     127 × *v*ᵢ first, then that product divided by the norm, then `round`, then the
     clamp. Normalizing first and multiplying by 127 after rounds differently, and is not
     allowed.
   * `round` gives the integer nearest its argument, and on a tie, an argument exactly
     halfway between two integers, the one farther from zero: 2.5 becomes 3, and −2.5
     becomes −3. It is exact on the `f64` value: round the magnitude to the nearest
     integer, ties going up, and restore the sign. Computing ⌊*x* + 0.5⌋ in `f64` is not
     the same, because the addition itself can round: 0.49999999999999994 + 0.5 is 1 in
     `f64`, while `round` gives 0.
   * A vector whose leading components are all zero is stored as all zeros.
   * A vector with any non-finite component (NaN or ±∞) is rejected: producers' change
     files and query requests are both validated for it ([producers](../producers.md),
     [query execution](../query.md#request)).

The query is quantized the same way, and similarity is:

```latex
\mathrm{sim}(q, Q) = \frac{\sum_{i=0}^{\mathrm{i8Dims}-1} q_i Q_i}{127^2}
```

`i8Dims` is the schema's `rescoreDims` and is at most `dims`. The sum is an exact integer;
the division is in `f64`.

## Row map (BSVM)

After the header (record count = vector rows), entry *r* is eight bytes at byte 16 + 8*r*:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 4 | u32 | Segment-local document ordinal |
| 4 | 4 | u32 | Child index into that document's `children` in the [document store](document-store.md#row-groups); `0xFFFFFFFF` when the vector belongs to the document itself |

The child index lets a result report which child (passage) matched best, for deep linking.
A query never reads the whole row map: it reads only the entries of the rows it probes, by
ranged reads issued in the same round as the probed signature ranges.

## Partition directory (BSVP)

After the header (record count *P*, the number of partitions):

| Offset | Size | Contents |
| --- | --- | --- |
| 16 | 4(*P* + 1) | `u32` offsets[*P* + 1]: offsets[*p*] is the first row of partition *p*, and offsets[*P*] is the row count |
| 16 + 4(*P* + 1) | *P* × *dims*/8 | *P* centroid signatures, in the binary signature layout |

Partition *p* is rows offsets[*p*] to offsets[*p* + 1] − 1; an empty partition has equal
offsets. The file is absent when *P* = 0, and the field is then scanned flat. The manifest
records *P* as the vector field's `partitions`. The directory is bundled into the
[segment metadata](README.md#segment-metadata).

## Partition build

The builder partitions each vector field of each segment with these steps, using the
schema's `partitioning` values. Input order is the order of the vectors' units: document
ordinal, then child index.

   1. *P* = 0 if the threshold rows < `minRows`; otherwise *P* = min(rows,
      `maxPartitions`, max(64, round(√rows))), so a field never has more partitions than
      rows. The threshold rows are the segment's rows, or, for one slice of a rebuild or
      merge, the whole batch's rows for the field, so that slicing a base for memory
      never leaves it unpartitioned. For example, a
      hypothetical field of 5,000,000 rows has √rows ≈ 2,236, so with `maxPartitions` =
      768, *P* = 768.
   2. Seed centroid *p* with the signature of input row ⌊*p* × rows / *P*⌋.
   3. Repeat `kmeansPasses` times: assign every row to its nearest centroid by Hamming
      distance, breaking ties toward the lowest *p*. After every pass except the last,
      recompute each centroid by majority vote: bit *b* is 1 when 2 × (members with bit
      *b* set) ≥ members. Then reseed each empty partition's centroid from a randomly
      chosen row, visiting empty partitions in ascending *p*. No reseeding follows the
      last pass, so a partition still empty after it stays empty (its offsets are equal).
   4. Stable-sort rows by (partition, input order), and write the binary matrix, int8
      matrix, row map, and directory in that order.

The random number generator used for reseeding is SplitMix64, seeded with the first eight
bytes, read big-endian, of the MD5 digest of the field's signatures in input order. Each
reseed draws one 64-bit output *x* and uses input row *x* mod rows. Naming the generator
makes builds reproducible across implementations: any builder given the same input rows
writes byte-identical files, so rebuilding the same documents never changes vector
results.

SplitMix64, with all arithmetic modulo 2⁶⁴:

```text
state = state + 0x9E3779B97F4A7C15
z = state
z = (z XOR (z >> 30)) × 0xBF58476D1CE4E5B9
z = (z XOR (z >> 27)) × 0x94D049BB133111EB
output z XOR (z >> 31)
```
