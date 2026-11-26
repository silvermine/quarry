# Sizing

Every Quarry format is fixed-width or almost fixed-width. Thus you can calculate two
values from a small number of counts before you build anything: the size of an index, and
the part of it that a warm query worker holds in memory. This page gives the formula for
each structure, then applies the formulas to a hypothetical index.

Every figure on this page is arithmetic from the formats. No figure is a measurement. The
sizes of variable-length structures (posting lists, positions, and the document store)
depend on the corpus, so the worked example states its assumptions for them.

## Formulas

The symbols are:

   * *D*: documents in the segment.
   * *C*: children.
   * *K*: distinct term keys.
   * *B* = ⌈*K* / 512⌉: dictionary blocks.
   * *R*: vector rows.
   * *dims* and *rescoreDims* (stored in the manifest as `i8Dims`): for a vector field.
   * *P*: partitions.
   * *G*: audience groups.
   * *H* = 16 bytes: the [file header](README.md#file-header).

| Structure | Bytes |
| --- | --- |
| [Dictionary index](lexical.md#dictionary-index-bsdx) | *H* + 24*B* |
| [Dictionary blocks](lexical.md#term-dictionary-block-bsdi) | *B* × *H* + 40*K*; a full block is 20,496 |
| [Posting lists](lexical.md#posting-file-bspo) | Per posting: its delta varint (1 to 5 bytes) + 1 impact byte. Per unblocked list: a varint count. Per blocked list: 8 + 16⌈*n* / 128⌉, about 0.125 bytes per posting |
| [Positions](lexical.md#positions-bsps) | Per posting of a positions-enabled variant: a varint count + one varint per occurrence |
| [Child map](README.md#the-child-map-bscm) | *H* + *D* + 4 × (documents with 255 or more children) |
| [Document ID map](document-store.md#document-id-map-bsim) | *H* + 24*D* |
| [Fast values](fast-values.md), `date` or `number` | *H* + 8*D* |
| [Fast values](fast-values.md), `keyword` | *H* + 4(*D* + 1) + 4 × (total values) |
| [Binary signatures](vectors.md#binary-signature-matrix-bsvb) | *H* + *R* × *dims* / 8 |
| [int8 rescore rows](vectors.md#int8-rescore-matrix-bsvq) | *H* + *R* × *rescoreDims* |
| [Row map](vectors.md#row-map-bsvm) | *H* + 8*R* |
| [Partition directory](vectors.md#partition-directory-bsvp) | *H* + 4(*P* + 1) + *P* × *dims* / 8 |
| [Permission index](permissions.md#index-bspx) | *H* + 8 + 16*G* |
| [Permission groups](permissions.md#groups-bspg) | *H* + the unlabeled bitmap + per group 4 + per distinct audience (18 + per `exact` attribute 4 + per `anyOf` attribute 2 + 4*n*) + its bitmap |
| [Document store](document-store.md#row-groups) | ⌈*D* / 128⌉ row groups in one object; bytes are the gzip size of the stored rows |
| [Row group offsets](document-store.md#row-group-offsets-bsro) | *H* + 4(⌈*D* / 128⌉ + 1) |
| [Segment metadata](README.md#segment-metadata) | *H* + per section (10 + its name's UTF-8 length + its bytes) |
| [Delete versions](document-store.md#delete-versions-bsdv) | *H* + per entry 32 + the ID's UTF-8 length |
| [Tombstones](tombstones.md) | Roaring: roughly 2 bytes per tombstoned ordinal in sparse ranges, at most 8 KiB per 65,536 ordinals in dense ones, plus a small per-container overhead |

The delta varint of a posting is 1 byte for a gap below 128, 2 bytes below 16,384, and 3
bytes below 2,097,152. For a term with document frequency df among *U* units, the average
gap is about *U* / df. Thus common terms, which hold most postings, have the smallest
gaps.

## Worked example

A hypothetical index of news articles, after a merge, in one base segment:

   * 1,000,000 documents (*D*), each with a `title` (document unit) and `content` divided
     into 5,000,000 passages (*C*, five per document on average).
   * 3,000,000 distinct term keys (*K*) across all field variants.
   * A `chunkVector` field with one 1,024-dimension vector per passage, so *R* =
     5,000,000, with `rescoreDims` 256 and `maxPartitions` 768.
   * A `publicationDate` date column, a `site` keyword column with an average of 1.5
     values per document, and one audience per document with one two-value `anyOf`
     attribute. The audiences come from 1,000 distinct audiences over 100 (type, value)
     pairs.

### Fixed-width structures

| Structure | Arithmetic | Bytes |
| --- | --- | --- |
| Dictionary index | *B* = ⌈3,000,000 / 512⌉ = 5,860: 16 + 24 × 5,860 | 140,656 |
| Dictionary blocks | 5,860 blocks (5,859 full, the last holding 192 entries): 5,860 × 16 + 3,000,000 × 40 | 120,093,760 (about 120 MB) |
| Child map | No document has 255 or more children: 16 + 1,000,000 | 1,000,016 |
| Document ID map | 16 + 24 × 1,000,000 | 24,000,016 |
| `publicationDate` column | 16 + 8 × 1,000,000 | 8,000,016 |
| `site` column | 16 + 4 × 1,000,001 + 4 × 1,500,000 | 10,000,020 |
| Binary signatures | 16 + 5,000,000 × 128 | 640,000,016 (about 640 MB) |
| int8 rescore rows | 16 + 5,000,000 × 256 | 1,280,000,016 (about 1.28 GB) |
| Row map | 16 + 5,000,000 × 8 | 40,000,016 |
| Partition directory | √5,000,000 ≈ 2,236, so *P* = 768: 16 + 4 × 769 + 768 × 128 | 101,396 |
| Permission index | 100 groups: 16 + 8 + 16 × 100 | 1,624 |
| Row group offsets | 7,813 groups: 16 + 4 × 7,814 | 31,272 |
| Segment metadata | A base segment's five sections, whose names total 86 bytes: 16 + 5 × 10 + 86, plus the child map, permission index, row group offsets, and partition directory, plus the permission string table | 1,134,460 + the string table (about 1.13 MB) |

### Variable-length structures, under stated assumptions

| Structure | Assumption | Bytes |
| --- | --- | --- |
| Posting lists | Two variants per text field; about 40 distinct tokens per passage and 7 per title in each variant, so 2 × (5,000,000 × 40 + 1,000,000 × 7) = 414,000,000 postings; 1.5 delta bytes on average | 414,000,000 × 2.5 ≈ 1.04 GB, plus at most 414,000,000 × 0.125 ≈ 52 MB of skip tables |
| Positions | The `exact` variants only (207,000,000 postings); 1.25 occurrences per posting; positions within a passage below 128, so every varint is 1 byte | 207,000,000 × 2.25 ≈ 466 MB |
| Permission groups | 1,000 distinct audiences in the 100 groups, each record 10 + 2 + 8 = 20 bytes; every document in one audience bitmap, at about 2 bytes per document | 16 + 100 × 4 + 1,000 × (20 + 8) + about 2,000,000 ≈ 2 MB |
| Document store | 7,813 row groups; 300 bytes of gzip per row | about 300 MB |
| Delete versions | 10,000 recent deletes with 10-byte IDs | 16 + 10,000 × 42 = 420,016 |

### What one query reads

For a query with a `depth` of 100, the default `vectorOversample` of 8, the engine's fixed
factor of 6 for the scan, and the default `vectorScanTarget` of 48,000
([ranking](../ranking.md#vector-retrieval)):

   * **Vector candidates.** The oversample is min(*R*, 8 × 100) = 800 rows, and the scan
     covers max(6 × 800, 48,000) = 48,000 rows. The average partition is 5,000,000 / 768 ≈
     6,510 rows. Thus the scan probes about 8 partitions, which is about 52,000 rows, or
     about 6.7 MB of signatures, less than 1.1% of the matrix. The scan also reads the row
     map entries of those rows, 52,000 × 8 = 416,000 bytes. The rescore reads 800 int8
     rows, 800 × 256 = 204,800 bytes.
   * **Segment metadata.** When the segment metadata is not cached, one read of about 1.13
     MB gets the child map, the permission index and string table, the row group offsets,
     and the partition directory.
   * **Dictionary.** A query of three tokens over `title` and `content` with two variants
     each looks up 3 × 2 × 2 = 12 keys. When nothing is cached, it reads at most 12 shared
     dictionary blocks of about 64 KiB, about 786 KB, plus the shared dictionary index,
     about 50 KB. With one segment, that is more than the 20 KiB blocks of the segment's
     own dictionary would cost. But the same 12 reads cover every base segment of a larger
     epoch, where the segments' own dictionaries would need 12 reads per segment.
   * **Posting lists.** The query reads lists of up to 32 KiB whole. For longer lists, it
     reads only the head (8 + 16 bytes per 128 postings) and the blocks that can still
     change the results. A term in 500,000 passages has a head of 8 + 16 × 3,907 = 62,520
     bytes.
   * **Visibility.** In addition to the child map and the permission index in the segment
     metadata, the query reads only the permission groups that the claims name. For a
     searcher whose claims name 2 of the 100 groups, that is about 2 / 100 of the groups
     file, or about 40 KB. It is never a record per document.

### Warm working set

A fully warm worker for this index would hold:

   * The segment metadata (about 1.13 MB, which includes the partition directory, the
     child map, and the permission index).
   * The other per-segment visibility data that it reads for candidates: fast-value
     columns and tombstones, about 18 MB, plus 125,000 bytes of visibility bitset for each
     claim set that it has served, at most 16.
   * The dictionary blocks and posting data that its queries have read, up to the whole
     dictionary (120 MB) and the posting files (about 1.09 GB).

The worker never holds whole vector matrices or row maps. Each vector query reads its
probed signature ranges, their row map entries, and its rescore rows with ranged reads. A
query reads positions and the document store only when it needs them, for a short list of
candidates and a page of results, so they do not have to stay in memory.

Posting data is the largest part of memory. The scan target and the int8 dimension count
are the main controls on the bytes that a vector query reads. A worker that serves several
large indexes evicts least-recently-used blocks. When the worker must get evicted blocks
again and again, the cost is latency, never correctness, because every block is immutable
and the worker can get it again. A [disk cache](../query.md#the-disk-cache) keeps only
reads up to its `max_object_bytes`, 4 MiB by default, so it keeps the segment metadata of
a segment of this size.
