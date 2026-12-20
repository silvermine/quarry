# Lexical formats

Lexical (keyword) search in Quarry reads three structures per segment: the term
dictionary, posting lists with precomputed impacts, and positions. It also reads the
shared dictionary of the epoch. This page tells the purpose of each structure and the
reason for its design, then specifies its bytes.

## How the pieces fit

**The term dictionary** is the lookup table of the index. For every distinct token in each
field variant, it answers three questions:

   * Where is the list of documents that match this token?
   * How long is that list?
   * What is the best score that this token can contribute?

The first lexical step of a query is a small number of dictionary lookups, one per query
token and field variant. After that step, the query reads exactly the lists that those
lookups point to.

The key of each dictionary entry is a [term key](README.md#term-keys), a 64-bit hash of
the field variant and token. A hash makes keys fixed-width and uniformly distributed.
Quarry never lists terms and never scans them by prefix, so a hashed key loses nothing.

Entries are sorted by key and divided into blocks of 512 fixed-width entries, stored back
to back in one file. A small dictionary index records the first key, the last key, and the
byte range of each block. Thus a lookup reads the index one time, then gets at most one
block, about 20 KiB, with one ranged read, and binary-searches it in place.

Small blocks are important. A query worker serves every index, so it can never assume that
a dictionary is in its cache. Thus a cold lookup reads only the entries near its key. The
block list is not in the manifest, so the size of the manifest stays the same for any
number of terms in a segment.

The entries are flat binary records, not a serialized structure such as JSON. The reason
is that the largest cost of a cold lookup is the parse step, and a fixed-width record at
an offset that a reader can calculate needs no parse step. The index and recently used
blocks stay in the in-process cache ([architecture](../architecture.md)), so warm lookups
do no I/O.

**The shared dictionary** answers a lookup for every base segment at the same time. An
epoch has many segments, and each segment has its own dictionary. Thus a cold query that
looks up five terms in thirty segments would read up to 150 blocks, one from each segment
for each term. When the builder commits a rebuild or a merge, it merges the dictionaries
of the segments into one. For each term, the shared dictionary holds the term key, then
the entry of the term in each segment that holds the term.

A query then reads one block per term for all of those segments together. The block does
not list a segment that does not hold the term. The shared dictionary holds the same
information as the dictionaries of the segments, but arranged by term and not by segment.
Thus cold queries make fewer requests and read fewer bytes. This is most important when
the network link limits the speed. The transfers of a query worker share one link, so each
byte that one read saves is available to the other reads.

Delta segments, written between merges, are not in the shared dictionary. Their own small
dictionaries answer for them until the next merge includes them. The dictionary of a base
segment stays in storage for the builder. The builder reads it to merge segments and to
write the next shared dictionary. Queries never read it while a shared dictionary covers
the segment.

Quarry has no Bloom filters. With a filter per segment, a query could skip the dictionary
read for a term that the segment does not hold. But the shared dictionary already answers
that question for every base segment in the same read. A cold worker would also have to
get each filter before the filter saved a read. Delta segments are small, and their
dictionary reads are few.

**A posting list** is the list, for one token, of every unit (document or chunk) that
contains the token. Quarry stores one extra byte with each entry, the impact. The impact
is the full relevance score of that token for that unit, calculated one time at build time
and quantized to an integer from 1 to 255. At query time, the only score arithmetic of the
engine is a multiplication by a weight. The engine reads lists, adds small integers per
unit, and keeps the largest totals. The expensive part of BM25 (Best Match 25, the
standard keyword relevance formula) occurs at build time.

The impact includes the full BM25 contribution for a term-unit pair:

   * Term frequency saturation: how frequently the token occurs, where each additional
     occurrence adds less.
   * Inverse document frequency: rare tokens count more.
   * Length normalization: a match in a short field counts more.

Each segment records its own quantization scale in the manifest. Lists are packed into
posting files of about 8 MB. Each dictionary entry gives the file, offset, and length of a
list, so a list is one ranged read.

Two skip mechanisms keep the reads of a query in proportion to their use:

   * The dictionary holds the maximum impact of each term. Thus a query does not get a
     whole term that cannot change the current top results.
   * In a long list, a skip table records the maximum impact of each block. Thus the query
     gets only blocks that can change the results (the block-max technique).

Impact-ordered scoring with block maxima is the established approach in high-performance
lexical search. Quarry uses it where every skipped block is also a skipped network
request. The skipping rules are in [ranking](../ranking.md#lexical-retrieval).

**Positions** record where each token occurs in a field value: position 0, 1, 2, and so
on, as the producer sent them, with any
[empty positions](../producers.md#empty-positions). They have one purpose: to find
phrases. "Solar panel efficiency" as a phrase means that those three tokens occur adjacent
to each other, in order. Only positions can prove that.

Positions are large. Thus they are in separate files, and a query reads them only when it
needs them, which is only for a short list of candidates. After fusion makes a ranked
list, the phrase rescore pass gets position data for the top candidates (the rescore
window, 100 by default) in one parallel round of coalesced ranged reads. It then boosts
documents where query tokens occur adjacent to each other or near each other.

A phrase check for every match would be expensive, and a phrase check for a short list is
cheap. Normal scoring never reads positions. Positions are stored only for field variants
that enable them in the [schema](../schema.md).

**Pair terms** need no structure of their own. A [pair variant](../ranking.md#pair-terms)
is an ordinary posting space, and the builder derives its tokens. The builder makes one
order-independent token for each two neighboring distinct source tokens that include one
of the common words of the segment. [Ranking](../ranking.md#pair-terms) specifies which
positions are neighbors and how alternatives combine.

The terms of a pair variant use the same dictionary and posting formats. Their impacts are
calculated as for any other variant, and they have no positions. The key input of a pair
token is `{fieldVariant}:{first}` followed by U+0000 and `{second}`, where *first* is the
one of the two tokens that sorts first by UTF-16 code units. The common words of the
segment are in its manifest entry (`pairWords`).

## Dictionary index (BSDX)

`dict/index.bin` lists the dictionary blocks of the segment in ascending key order. After
the [file header](README.md#file-header) (record count = blocks), entry *b* is 24 bytes at
byte 16 + 24*b*:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 8 | u64 | The block's first term key |
| 8 | 8 | u64 | The block's last term key |
| 16 | 4 | u32 | The block's offset in `dict/blocks.bin` |
| 20 | 4 | u32 | The block's length in bytes |

`dict/blocks.bin` is the blocks concatenated in index order, with nothing between them.
Each block is a complete `BSDI` block, with its header. Thus the bytes of one block, read
by one ranged read, parse without other data.

To look up a key:

   1. Binary-search the index for the block whose first and last keys bracket the key.
   2. Get that block with one ranged read of `dict/blocks.bin`.
   3. Binary-search the entries of the block in place.

A key outside the range of every block is not in the segment, and it needs no read.

The index of a delta segment is bundled into its
[segment metadata](README.md#segment-metadata), which a cold query reads one time. The
index of a base segment is a separate object, because queries use the
[shared dictionary](#shared-dictionary-bssd) and only the builder reads the index.

## Term dictionary block (BSDI)

A dictionary block holds up to 8,192 fixed-width entries of 40 bytes after the
[file header](README.md#file-header), sorted by ascending term key. The builder writes
blocks of 512 entries, and the last block holds the remainder. Thus a full block is 16 +
512 × 40 = 20,496 bytes. A reader accepts any block of up to 8,192 entries. The record
count of the header is the number of entries. Entry *i* starts at byte 16 + 40*i*, so a
reader parses nothing.

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 8 | u64 | Term key |
| 8 | 4 | u32 | Document frequency in this segment: the number of units (documents or chunks) with at least one posting |
| 12 | 1 | u8 | Maximum impact of any posting for the term |
| 13 | 1 | u8 | Flags: bit 0 set for a blocked list; bit 1 set when the term has positions; other bits 0 |
| 14 | 2 | u16 | Posting file index into the segment's `postings` list |
| 16 | 4 | u32 | Posting list offset in that file |
| 20 | 4 | u32 | Posting list length in bytes |
| 24 | 2 | u16 | Position file index into the segment's `positions` list; `0xFFFF` if none |
| 26 | 2 | u16 | Reserved |
| 28 | 4 | u32 | Position region offset in that file |
| 32 | 4 | u32 | Position region length in bytes |
| 36 | 4 | u32 | Head length of a blocked list (8 + 16 × blocks); 0 when unblocked |

Offsets in this table are relative to the start of the entry. The posting and position
offsets that the entry holds are absolute offsets in their files.

## Shared dictionary (BSSD)

An epoch that a rebuild or a merge commits names a shared dictionary in its manifest
(`sharedDictionary`): an index, a blocks file, and the list of segment IDs that it covers.
The two files are under `shared/{ksuid}/`, and they never change. The name of that folder
is a new KSUID that the builder attempt that writes the files makes. Thus no two attempts
at one epoch write the same name.

Epochs that add delta segments keep the shared dictionary of their parent. The shared
dictionary does not list the new segments, and they use their own dictionaries.

`dict-index.bin` is a [dictionary index](#dictionary-index-bsdx) of the shared blocks. It
has the same 24-byte entries, and its offsets point into `dict-blocks.bin`. The u32
offsets limit the blocks file to 4 GiB. If the blocks file would be larger, the builder
fails the commit.

`dict-blocks.bin` is `BSSD` blocks back to back. The builder closes a block when the block
reaches about 64 KiB, so a lookup does one ranged read of about that size. The header of
the block gives the number of terms, *n*. After the header:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 16 | 4 × (*n* + 1) | u32 | Each term record's offset from the end of this table, then the end of the last record |
| 20 + 4*n* | varies | records | The term records, in ascending term-key order |

A term record is:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 8 | u64 | Term key |
| 8 | 2 | u16 | *s*, the number of segments that hold the term |
| 10 | 32 × *s* | entries | One entry per segment, in ascending segment position |

Each 32-byte segment entry is a [dictionary entry](#term-dictionary-block-bsdi) without
its term key and reserved bytes. These fields come after the position of the segment in
the list of the manifest:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 2 | u16 | The segment's position in `sharedDictionary.segments` |
| 2 | 4 | u32 | Document frequency in that segment |
| 6 | 1 | u8 | Maximum impact |
| 7 | 1 | u8 | Flags, as in a dictionary entry |
| 8 | 2 | u16 | Posting file index |
| 10 | 4 | u32 | Posting list offset |
| 14 | 4 | u32 | Posting list length |
| 18 | 2 | u16 | Position file index; `0xFFFF` if none |
| 20 | 4 | u32 | Position region offset |
| 24 | 4 | u32 | Position region length |
| 28 | 4 | u32 | Head length of a blocked list; 0 when unblocked |

To look up a key:

   1. Binary-search the index for the block of the key.
   2. Read the block.
   3. Binary-search the offset table by the key at the start of each record.

The record lists the entry of the term in every covered segment that holds the term. A
covered segment that the record does not list does not hold the term. A reader decodes
only the record that it finds.

## Posting file (BSPO)

Posting lists are packed back to back after the header, without alignment, until the file
is larger than about 8 MB. The builder then starts the next file. The record count of the
header is the number of posting lists in the file.

The ordinals in a list are segment-local document ordinals, or
[chunk ordinals](README.md#ordinals) for a chunk-unit field. They are strictly ascending.
The impact of every posting is between 1 and 255.

### Unblocked lists

A list with at most 128 postings is unblocked (dictionary flag bit 0 clear):

```text
varint n | varint delta[0] … delta[n-1] | u8 impact[0] … impact[n-1]
delta[0] = ord[0];  delta[i] = ord[i] − ord[i−1]
```

### Blocked lists

A longer list is divided into blocks of 128 postings, and the last block can be shorter. A
skip table comes before the blocks, so a reader can get each block independently. Offsets
in this layout are relative to the start of the list.

```text
offset 0        u32 n                      total postings
offset 4        u32 B                      block count = ⌈n / 128⌉
offset 8        skip[0] … skip[B−1]        16 bytes each
offset 8+16B    block[0] … block[B−1]
block[j]        varint delta × n_j | u8 impact × n_j
                first delta of block j is relative to skip[j−1].lastOrd (to 0 for j = 0)
```

| Offset | Size | Type | Skip entry field |
| --- | --- | --- | --- |
| 0 | 4 | u32 | Last ordinal in the block |
| 4 | 4 | u32 | Block offset, relative to the start of block 0 |
| 8 | 4 | u32 | Position group offset, relative to the term's position region; `0xFFFFFFFF` if the term has no positions |
| 12 | 1 | u8 | Maximum impact in the block |
| 13 | 1 | u8 | Postings in the block (1–128) |
| 14 | 2 | u16 | Reserved |

Block *j* ends where block *j* + 1 starts, and the last block ends at the length of the
list from the dictionary. The list head (the counts and the skip table) is 8 + 16*B*
bytes. The dictionary also records this value as the head length.

```text
Posting list, blocked (df = 300)
┌──────────┬──────────┬─────────────────────────────┬───────────────────┬───────────────────┬────────────────┐
│ u32 n=300│ u32 B=3  │ skip[0] skip[1] skip[2]     │ block 0           │ block 1           │ block 2        │
│          │          │ 16 B each: lastOrd, offset, │ 128 varint deltas │ 128 varint deltas │ 44 deltas      │
│          │          │ posGroup, maxImpact, count  │ 128 impact bytes  │ 128 impact bytes  │ 44 impacts     │
└──────────┴──────────┴─────────────────────────────┴───────────────────┴───────────────────┴────────────────┘
 ◄──────── list head: 8 + 16 × 3 = 56 bytes ─────────►◄──────── fetched only if they can matter ────────────►
```

*Figure 1. Anatomy of a blocked posting list. The head is small enough to get alone, and
each block is one ranged read.*

### The whole-read rule

A query reads a list of up to 32 KiB (32,768 bytes) whole, blocked or not. At that size,
one request costs less than a second round trip that reads only part of the list. For a
longer list, the query first reads only the list head (the head length from the
dictionary). It then gets the blocks that it needs with coalesced ranged reads. The
skipping rules in [ranking](../ranking.md#lexical-retrieval) decide which blocks it needs.

## Impacts

Impacts are calculated one time, at build time, per (term, unit, field variant).

```latex
\mathrm{idf}(t) = \ln\left(1 + \frac{N - \mathrm{df}(t) + 0.5}{\mathrm{df}(t) + 0.5}\right)
```

```latex
L(d) = 1 - b + b\,\frac{\mathrm{len}(d)}{\mathrm{avgLen}},
\qquad
s(t,d) = \mathrm{idf}(t)\cdot\frac{\mathrm{tf}(t,d)\,(k_1 + 1)}{\mathrm{tf}(t,d) + k_1 L(d)}
```

```latex
\mathrm{impact}(t,d) = \min\big(255,\ \max\big(1,\ \mathrm{round}(s(t,d)\cdot \mathrm{impactScale})\big)\big),
\qquad \mathrm{impactScale} = \frac{255}{\max_{t,d} s(t,d)}
```

The terms are:

   * *N* and df count units: documents for a document-unit field, chunks for a
     chunk-unit field. df(*t*) is the number of units with at least one occurrence of *t*
     in the field variant.
   * tf(*t*, *d*) is the number of positions that hold *t* in the field variant of unit
     *d*. In a variant with an [alternative weight](../ranking.md#alternative-weight), it
     is the sum of the weights of those positions instead.
   * len(*d*) is the count of positions that hold a token in unit *d* in the field
     variant. Alternatives at one position count one time, and
     [empty positions](../producers.md#empty-positions) do not count. avgLen is the total
     of len(*d*) for the variant divided by the number of units in which the variant holds
     a token. A variant with no such units uses avgLen = 1.
   * *k₁* and *b* are the schema's `bm25` constants.

**Per-segment scale.** Every segment calculates its own `impactScale` from its own
text-field postings and records it in the manifest. The maximum is over every posting of
every term of every `text` field variant in the segment. Thus the largest score in each
segment maps to 255, and no build clamps a score. A segment with no text-field postings
has `impactScale` 1.

At query time, a posting contributes (weight × impact) / impactScale, with the scale of
its own segment. The weight is the schema weight of the field variant or the boost of the
request. Thus scores from different segments are directly comparable.

**Engine posting spaces.** The engine's own variant,
[indexed keywords](fast-values.md#indexed-keywords) (`{field}.kw`), uses the same
dictionary and posting formats. But every posting in it stores impact 1, and it has no
part in `impactScale`. It is never scored. **Planned, not built:** a query that reads it
as a filter ([indexed keywords](fast-values.md#indexed-keywords)).

**Base builds.** A base build (a rebuild or a merge) calculates *N*, df, and avgLen over
its own units. It chooses the common words of each pair variant from its own units.

**The delta rule.** A delta build cannot see the postings of the whole index, so it uses
index-wide statistics from the parent manifest:

   * *N* is the parent's `stats.docCount` (or `stats.chunkCount` for a chunk-unit field),
     which counts only live documents.
   * df is the sum of the df of every existing segment for the term, plus the df of the
     delta.
   * avgLen comes from the parent's `stats.fieldAvgLen`.
   * The common words of each pair variant are those of the first base segment of the
     epoch. Thus the pair tokens of the delta are the same terms as the pair tokens of the
     base.

The summed df counts tombstoned units and the units of the delta, but *N* counts neither.
Thus a delta uses min(df, *N*), so that idf is never negative. The next merge calculates
every statistic and impact again, exactly.

## Positions (BSPS)

Positions are stored only for field variants with `positions: true`. The record count of
the header is the number of term regions in the file. Each term of such a variant has a
region in a position file, and the dictionary entry of the term gives its location. The
region holds one group per posting block. For an unblocked list, the region holds one
group in total, which starts at offset 0 of the region. For a blocked list, group *j*
starts at the position group offset of skip[*j*]. It ends where group *j* + 1 starts, or
at the end of the region.

For each posting in its block, in posting order, a group holds a varint count *c*, then
*c* varint position deltas. The first delta is the position itself, and each other delta
is the gap from the previous position. Positions are 0-based
[token position](../producers.md#token-positions) indexes within one field value, or, for
a chunk-unit field, within one chunk.

```text
group[j]   for each posting in block j:
              varint c | varint p[0] | varint p[1] − p[0] | … | varint p[c−1] − p[c−2]
```

To check a candidate of a document-unit field:

   1. Find its posting block from the skip table: the first block whose last ordinal is at
      least the ordinal of the candidate.
   2. Get that one group.
   3. Read through the group to the posting of the candidate.

For a chunk-unit field, the chunks of the candidate document are chunk ordinals
firstChunk[*d*] to firstChunk[*d* + 1] − 1, and they can be in more than one block. Get
the group of every block whose ordinal range intersects that chunk range. The ordinal
range of a block starts after the last ordinal of the previous block and ends at its own
last ordinal, inclusive.

## Alternative counts (BSAC)

A text variant with an [alternative weight](../ranking.md#alternative-weight) keeps the
count of tokens at each of its positions that holds more than one. The postings and the
positions do not say how many tokens share a position, and the terms are hashes, so no
reader can find the other tokens of a position. [Chunk scores](../query.md#chunk-scores)
and the [phrase rescore](../ranking.md#phrase-rescore) read these counts, only for the
units that they score.

A segment has one store for document-unit fields and one for chunk-unit fields, each when
the schema weighs alternatives in any field variant of that unit. The `alternatives` and
`chunkAlternatives` keys of the segment entry name the two stores
([manifest](manifest.md#segment-entries)). The value of each key has the keys of the
[span stores](document-store.md#spans-bssn): `unitsPerGroup` (128), `groups`, `fields`,
`data`, and `offsets`.

| Store | Units, in order | Data | Offsets |
| --- | --- | --- | --- |
| Document-unit fields | Documents, by ordinal | `alt/counts.bin` | `alt/offsets.bin` |
| Chunk-unit fields | Chunks, by [chunk ordinal](README.md#ordinals) | `alt/chunk-counts.bin` | `alt/chunk-offsets.bin` |

Units are packed into groups of `unitsPerGroup`, as spans are. The offsets object has the
layout of the [row group offsets](document-store.md#row-group-offsets-bsro), and it is
bundled into the [segment metadata](README.md#segment-metadata).

The store is sparse: a group lists only the units and field variants that have a position
with more than one token. Most positions hold one token, so most units take no bytes. Each
group is a `BSAC` file: the [file header](README.md#file-header), format version 1 (record
count = lists), then each list, in ascending order of unit and then field:

| Item | Type | Meaning |
| --- | --- | --- |
| Unit | varint | The unit's index in the group, below `unitsPerGroup` |
| Field | varint | The field variant's index in the store's `fields` |
| Count | varint | The positions in the list, at least 1 |
| For each position: delta | varint | The position minus the previous position of the list (0 before the first); above 0 after the first |
| For each position: tokens | u8 | The count of tokens at the position, from 2 to 64 |

A position that the list does not hold has one token, or none. A reader rejects a group
with lists out of order, a unit or field outside the store, a list of no positions,
positions that do not ascend, a count outside 2 to 64, or bytes after the last list.

A segment built before version 0.10 has no alternative counts. A search gives each of its
positions the weight 1.
