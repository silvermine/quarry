# Vector formats

Meaning-based (vector) search compares embeddings. An embedding is a list of numbers that
a machine-learning model outside Quarry makes, and similar meanings give lists that are
near each other. Producers embed documents, and the query caller embeds queries
([producers](../producers.md)). Quarry stores and compares the vectors that it gets.
Examples on this page use 1,024-dimension float32 vectors, but every format works with any
dimension count.

Each vector field in a segment is stored as four files: a binary signature matrix, an int8
rescore matrix, a row map, and a partition directory. A chunk-unit field has a fifth file,
the [chunk rows](#chunk-rows-bscr). A query uses the first four in three stages:

   1. Compare the query with the partition centroids and pick the nearest partitions.
   2. Scan the binary signatures in those partitions, skip rows of documents that the
      query cannot return, and keep an oversampled set of the nearest rows.
   3. Rescore only those rows with the int8 vectors and collapse them into documents
      through the row map.

The algorithm is specified in [ranking](../ranking.md#vector-retrieval). This page tells
the reasons for the design of the formats and specifies their bytes.

## Why binary signatures

A vector of 1,024 float32 numbers uses 4,096 bytes, and a scan of hundreds of thousands of
such vectors per query would move gigabytes. The first stage keeps only one bit per
number: is the number positive or negative? That makes each vector 32 times smaller (1,024
numbers become 128 bytes). It also keeps enough of the direction of the vector to find
good candidates.

A comparison of two signatures is cheap. The Hamming distance is the number of bits where
the two signatures differ. It is an exclusive-or (XOR) followed by a population count
(popcount, a count of the 1-bits in a word). Processors do both operations at memory
speed. Thus signatures are a good prefilter.

Sign-bit quantization is a published technique with known properties. The quantity of
ranking quality that it keeps depends on the embedding model. For that reason, Quarry
never ranks by Hamming distance alone. The binary stage only nominates candidates,
oversampled to `vectorOversample` times the query's depth (8 times by default), and the
int8 stage puts them in order.

## Why int8 rescore vectors

After the binary stage nominates candidates, the engine rescores them with a more accurate
copy of each vector. The copy is the leading `rescoreDims` components (256 in the
examples), normalized and stored as signed integers from −127 to 127. The schema calls the
count `rescoreDims`. The manifest records it per vector field as `i8Dims`, and the byte
layouts below use that name. For 1,024-dimension vectors, that copy is 16 times smaller
than the original.

A copy of only the leading components is accurate only for an embedding model trained so
that its leading dimensions hold most of the signal (frequently called Matryoshka-style
training). For other models, the leading components are an arbitrary slice of the vector,
and a rescore on them loses many true nearest neighbors. Such models need `rescoreDims`
equal to `dims`. The copy is then still four times smaller than the original float32
vector.

This is scalar quantization: each number uses fewer bits, but the data that is important
for comparison stays. Reports from many sources say that int8 quantization keeps most
ranking quality. Validate it for each corpus. Truncation to the leading dimensions is also
safe when the embedding model concentrates information there, as models trained for
truncation do. The two effects depend on the model and the corpus. Thus a deployment
validates its `rescoreDims` against its own judged relevance data. The format works for
any count.

Only candidates are rescored, so a query reads this file in small pieces: a few hundred
rows, as coalesced ranged reads. The address of a row is a fixed header offset plus its
row index times `i8Dims`, so no index structure is necessary. No worker loads a whole
matrix at any time. A worker serves every index and can never assume that a matrix is in
its cache, so every query reads only the rows that it rescores.

## Why IVF partitions, not a graph

A scan of every signature is satisfactory for a small field, but the cost increases
linearly with the row count. The solution is to group similar vectors. At build time,
similar vectors are grouped into partitions, and one centroid represents each partition.
At query time, the engine compares the query with the centroids (hundreds of comparisons),
picks the nearest partitions, and scans only those partitions. The number of rows scanned
(`vectorScanTarget`) is a per-request control. It trades recall, the fraction of the true
nearest rows found, for latency.

This is an inverted file index (IVF), the standard approach to approximate
nearest-neighbor search that partitions the space. Quarry builds it with k-means
clustering in sign space: each row is the sign vector of its signature (1 where a bit is
set, −1 where it is not), and each centroid is an int8 vector over every dimension. Rows
are stored sorted by partition. Thus each partition is one contiguous range of the binary
matrix and of the int8 matrix, which is the best shape for ranged reads.

The centroids have these properties for these reasons:

   * **They are real-valued, not bit patterns.** A centroid that keeps how strongly its
     members agree on each dimension ranks partitions better than a majority-vote bit
     pattern, which keeps only the sign of that agreement. Queries are frequently short
     and far from every document, so their nearest rows spread over many partitions, and
     the partition order is important.
   * **They come only from the signatures.** A merge copies the signature and the int8
     copy of each row, not the original vector
     ([document store](document-store.md#row-groups)). Thus a merge, and every slice of a
     rebuild, can calculate the partitions again from the data that it has.
   * **They are deterministic.** Assignment and ranking are exact integer dot products.
     Each centroid, and the query that ranks them, is quantized with the fixed `f64` rule
     of the int8 rescore matrix. Thus every builder gets the same partitions, and every
     query worker gets the same probe order.

By design, Quarry does not use a graph index such as Hierarchical Navigable Small World
(HNSW). A graph search makes many dependent pointer hops, and each hop must be complete
before the next hop can start. Dependent hops are the worst access pattern against remote
storage. A query can request all the contiguous partition ranges in one parallel round.

A simpler alternative was considered and rejected: to put vectors into buckets by their
own leading sign bits, a form of locality-sensitive hashing (LSH). Leading sign bits
divide the space along fixed axes that have no relation to where the data clusters. Thus
near neighbors are frequently in different buckets, and recall decreases. Learned
centroids follow the data.

## Binary signature matrix (BSVB)

After the [file header](README.md#file-header) (record count = vector rows), row *r*
starts at byte 16 + *r* × (*dims*/8). Bit *i* of a vector is bit (*i* & 7) of byte (*i* >>
3), set when component *i* ≥ 0. Rows are in partition order.

Hamming distance is calculated over 32-bit little-endian words: XOR, then popcount, summed
over the row. Thus the `dims` of a vector field must be a multiple of 32.

## int8 rescore matrix (BSVQ)

After the header (record count = vector rows), row *r* starts at byte 16 + *r* × `i8Dims`,
as `i8` values. Rows are in the same partition order as the signatures. Component *i* <
`i8Dims` is stored as:

```latex
Q_i = \mathrm{clamp}\left(\mathrm{round}\left(\frac{127\, v_i}{\lVert v_{0..\mathrm{i8Dims}-1} \rVert}\right),\ -127,\ 127\right)
```

That is, the leading `i8Dims` components, normalized over those components only. The
arithmetic is fixed so that every builder and every query worker calculates the same
bytes:

   * Every step is in `f64`, and each `f32` component is widened exactly. The norm is the
     square root of the sum of the squares of components 0 to `i8Dims` − 1. Each square is
     the product *v*ᵢ × *v*ᵢ, and the squares are summed in index order.
   * Each component is calculated in exactly the order in which the formula is written:
     the product 127 × *v*ᵢ first, then that product divided by the norm, then `round`,
     then the clamp. To normalize first and multiply by 127 after that rounds differently,
     and it is not permitted.
   * `round` gives the integer nearest to its argument. On a tie (an argument exactly
     halfway between two integers), it gives the integer farther from zero: 2.5 becomes 3,
     and −2.5 becomes −3. It is exact on the `f64` value: round the magnitude to the
     nearest integer, with ties up, and put the sign back. ⌊*x* + 0.5⌋ in `f64` is not the
     same, because the addition itself can round: 0.49999999999999994 + 0.5 is 1 in `f64`,
     but `round` gives 0.
   * A vector whose leading components are all zero is stored as all zeros.
   * A vector with any non-finite component (NaN or ±∞) is rejected. Validation checks for
     it in the change files of producers and in query requests
     ([producers](../producers.md), [query execution](../query.md#request)).

The query is quantized the same way, and similarity is:

```latex
\mathrm{sim}(q, Q) = \frac{\sum_{i=0}^{\mathrm{i8Dims}-1} q_i Q_i}{127^2}
```

`i8Dims` is the schema's `rescoreDims` and is at most `dims`. The sum is an exact integer,
and the division is in `f64`.

## Row map (BSVM)

After the header (record count = vector rows), entry *r* is eight bytes at byte 16 + 8*r*:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 4 | u32 | Segment-local document ordinal |
| 4 | 4 | u32 | Chunk index into that document's `chunks` in the [document store](document-store.md#row-groups); `0xFFFFFFFF` when the vector belongs to the document itself |

With the chunk index, vector retrieval names the closest chunk of a document, which fusion
can keep as the best chunk of the document ([ranking](../ranking.md#fusion)). A query
never reads the whole row map. It reads only the entries of the rows that it probes, with
ranged reads that it sends in the same round as the probed signature ranges.

## Chunk rows (BSCR)

A chunk-unit field also has `vec/{field}/chunk-rows.bin`, which maps each chunk of the
segment to its vector row. After the header (record count = chunks in the segment), entry
*c* is the `u32` at byte 16 + 4*c*: the row of the chunk with
[chunk ordinal](README.md#ordinals) *c*, or `0xFFFFFFFF` when the chunk has no vector in
this field. The manifest names the file as the `chunkRows` of the vector field.

The [chunk scores](../query.md#chunk-scores) of a hit need the vector of each chunk of the
hit. The row map goes from a row to its chunk, and the rows are in partition order, so the
row map cannot find the vectors of those chunks. A query loads the whole file into the
memory cache. The query then reads the rows of the chosen chunks from the int8 matrix with
the merged reads of rescoring, within the limits that the
[cost of chunk scores](../query.md#chunk-scores) gives. The file is 4 bytes for each
chunk: a segment of 500,000 chunks has a file of 2 MB.

Every segment that a build writes has chunk rows: a delta, a merge, and a rebuild. A
segment built before version 0.9 has none, and its chunks get no meaning score until a
merge or a rebuild writes the segment again.

## Partition directory (BSVP)

After the header (format version 2, flags 0, record count *P*, the number of
partitions):

| Offset | Size | Contents |
| --- | --- | --- |
| 16 | 4(*P* + 1) | `u32` offsets[*P* + 1]: offsets[*p*] is the first row of partition *p*, and offsets[*P*] is the row count |
| 16 + 4(*P* + 1) | *P* × *dims* | *P* int8 centroids, *dims* `i8` values each |

Builders write only version 2. Readers also read version 1, which builds before int8
centroids wrote. Version 1 has the same offsets, followed by *P* centroid signatures of
*dims*/8 bytes each, in the binary signature layout, in place of the int8 centroids. A
query ranks the partitions of a version 1 directory by Hamming distance from the query
signature, ascending, with ties to the lower partition.

Partition *p* is rows offsets[*p*] to offsets[*p* + 1] − 1. An empty partition has equal
offsets. When *P* = 0, the file is absent, and a query scans the field flat. The manifest
records *P* as the `partitions` of the vector field. The directory is bundled into the
[segment metadata](README.md#segment-metadata).

## Partition build

The builder partitions each vector field of each segment with these steps, and it uses the
schema's `partitioning` values. Input order is the order of the units of the vectors:
document ordinal, then chunk index.

   1. Calculate *P*. If the threshold rows < `minRows`, *P* = 0. Otherwise *P* = min(rows,
      `maxPartitions`, max(64, round(√rows))), so a field never has more partitions than
      rows. The threshold rows are the rows of the segment. But for one slice of a rebuild
      or merge, the threshold rows are the rows of the whole batch for the field. Thus a
      base that is sliced for memory is never left without partitions. For example, a
      hypothetical field of 5,000,000 rows has √rows ≈ 2,236, so with `maxPartitions` =
      768, *P* = 768.
   2. Seed centroid *p* from input row ⌊*p* × rows / *P*⌋. A row seeds a centroid with its
      sign vector *s*, where *s*ᵢ is 1 when bit *i* of the signature is set and −1 when it
      is not, quantized over all *dims* components with the rule of the
      [int8 rescore matrix](#int8-rescore-matrix-bsvq).
   3. Do these steps `kmeansPasses` times. Assign every row to the centroid *c* with the
      greatest score Σᵢ *s*ᵢ *c*ᵢ over all *dims* components, with ties to the lowest *p*.
      The score is an exact integer. After every pass except the last, calculate each
      centroid again: sum the sign vectors of its members component by component, and
      quantize the sums with the same rule. Then seed the centroid of each empty partition
      again from a row chosen at random, and go through empty partitions in ascending *p*.
      No reseed follows the last pass, so a partition that is empty after the last pass
      stays empty (its offsets are equal). The directory keeps the centroids of the last
      pass.
   4. Stable-sort rows by (partition, input order), and write the binary matrix, int8
      matrix, row map, and directory in that order.

The random number generator for the reseed is SplitMix64. Its seed is the first eight
bytes, read big-endian, of the MD5 digest of the signatures of the field in input order.
Each reseed gets one 64-bit output *x* and uses input row *x* mod rows. Because the
generator is specified, builds are reproducible across implementations: any builder that
gets the same input rows writes byte-identical files. Thus a rebuild of the same documents
never changes vector results.

SplitMix64, with all arithmetic modulo 2⁶⁴:

```text
state = state + 0x9E3779B97F4A7C15
z = state
z = (z XOR (z >> 30)) × 0xBF58476D1CE4E5B9
z = (z XOR (z >> 27)) × 0x94D049BB133111EB
output z XOR (z >> 31)
```
