# Lexical formats

Lexical (keyword) search in Quarry reads three structures per segment, the term
dictionary, posting lists with precomputed impacts, and positions, plus the epoch's shared
dictionary. This page
explains what each one is for and why it is shaped the way it is, then specifies its
bytes.

## How the pieces fit

**The term dictionary** is the index's phone book. For every distinct token in each field
variant, it answers three questions: where is this token's list of matching documents, how
long is that list, and what is the best score this token could ever contribute? A query's
first lexical step is a handful of dictionary lookups, one per query token and field
variant, and everything after that is reading exactly the lists those lookups point to.

Each dictionary entry is keyed by a [term key](README.md#term-keys), a 64-bit hash of the
field variant and token. Hashing makes keys fixed-width and uniformly distributed, and
Quarry never enumerates or prefix-scans terms, so a hashed key loses nothing. Entries are
sorted by key and split into blocks of 512 fixed-width entries, stored back to back in one
file. A small dictionary index records each block's first and last key and its byte
range, so a lookup reads the index once, then fetches at most one block, about 20 KiB, by
one ranged read, and binary-searches it in place. Small blocks matter because a query
worker serves every index and can never count on a dictionary being cached: a cold lookup
should read only the entries near its key. Keeping the block list out of the manifest
keeps the manifest the same size however many terms a segment has. The entries are flat
binary records rather than a serialized structure such as JSON because parsing is the
dominant cost of a cold lookup: a fixed-width record at a computable offset needs no
parsing at all. The index and recently used blocks stay in the in-process cache
([architecture](../architecture.md)), so warm lookups do no I/O.

**The shared dictionary** answers a lookup for every base segment at once. An epoch has
many segments, and each has its own dictionary, so a cold query looking up five terms in
thirty segments would read up to 150 blocks, one from each segment for each term. When the
builder commits a rebuild or a merge, it merges the segments' dictionaries into one: each
term's key, then its entry in each segment that holds it. A query then reads one block
per term for all of those segments together, and a segment missing the term is simply
not listed. It is the same information the segments' own dictionaries hold, arranged by
term instead of by segment, so cold queries make fewer requests and read fewer bytes.
This matters most when the network link is the bottleneck: a query worker's
transfers share one link, so every byte one read saves goes to the others.

Delta segments, written between merges, are not in it; their own small dictionaries
answer for them until the next merge folds them in. A base segment's own dictionary stays
in storage for the builder, which reads it to merge segments and to write the next shared
dictionary, but queries never read it while a shared dictionary covers the segment.

Quarry has no Bloom filters. A filter per segment would let a query skip the dictionary
read for a term the segment lacks, but the shared dictionary already answers that for
every base segment in the same read, and a cold worker would have to fetch each filter
before it saved anything. Delta segments are small, and their dictionary reads are few.

**Posting lists** are the right-hand column of a book index: one token's list of every
unit (document or child) that contains it. Quarry stores one extra byte with each entry,
the impact: that token's entire relevance score for that unit, computed once at build time
and quantized to an integer from 1 to 255. At query time the engine does no scoring
arithmetic beyond multiplying by a weight; it reads lists, adds small integers per unit,
and keeps the biggest totals. The expensive part of BM25 (Best Match 25, the standard
keyword relevance formula) happens at build time.

The impact folds in the whole BM25 contribution for a term-unit pair: term frequency
saturation (how often the token appears, with diminishing returns), inverse document
frequency (rare tokens are worth more), and length normalization (a match in a short field
counts for more). Each segment records its own quantization scale in the manifest. Lists
are packed into posting files of about 8 MB, and each dictionary entry gives a list's
file, offset, and length, so a list is one ranged read.

Two skip mechanisms keep reads proportional to usefulness. The dictionary carries each
term's maximum impact, so a query can avoid fetching whole terms that cannot change the
current top results. Inside long lists, a skip table records each block's maximum impact,
so the query fetches only blocks that can matter (the block-max technique). Impact-ordered
scoring with block maxima is the established approach in high-performance lexical search;
Quarry applies it where every skipped block is also a skipped network request. The
skipping rules are in [ranking](../ranking.md#lexical-retrieval).

**Positions** record where in a field value each token occurs (word 0, 1, 2, and so on).
They exist for one purpose: recognizing phrases. "Solar panel efficiency" as a phrase
means those three tokens appear next to each other in order, and only positions can prove
it. Positions are bulky, so they live in separate files and are read only when needed,
which is only for a shortlist. After fusion produces a ranked list, the phrase rescore
pass fetches position data for the top candidates (the rescore window, 100 by default) in
one parallel round of coalesced ranged reads, and boosts documents where query tokens
occur next to each other or close together. Checking phrases for every match would be
expensive; checking a shortlist is cheap, and normal scoring never pays for positions at
all. Positions are stored only for field variants that enable them in the
[schema](../schema.md).

**Pair terms** need no structure of their own. A [pair variant](../ranking.md#pair-terms)
is an ordinary posting space whose tokens the builder derives: one order-independent token
for each adjacent pair of distinct source tokens that includes one of the segment's common
words. Where a source position holds alternatives, every combination across the two
positions yields a pair, and alternatives at one position never pair with each other. Its terms use the same dictionary and posting formats, with impacts
computed like any other variant's and no positions. A pair token's key input is
`{fieldVariant}:{first}` followed by U+0000 and `{second}`, where *first* is the one of
the two tokens that sorts first by UTF-16 code units. The segment's common words are in
its manifest entry (`pairWords`).

## Dictionary index (BSDX)

`dict/index.bin` lists the segment's dictionary blocks in ascending key order. After the
[file header](README.md#file-header) (record count = blocks), entry *b* is 24 bytes at
byte 16 + 24*b*:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 8 | u64 | The block's first term key |
| 8 | 8 | u64 | The block's last term key |
| 16 | 4 | u32 | The block's offset in `dict/blocks.bin` |
| 20 | 4 | u32 | The block's length in bytes |

`dict/blocks.bin` is the blocks concatenated in index order, with nothing between them.
Each block is a complete `BSDI` block, header included, so the bytes of one block, read
by one ranged read, parse on their own.

To look up a key, binary-search the index for the block whose first and last keys bracket
it, fetch that block by one ranged read of `dict/blocks.bin`, and binary-search its
entries in place. A key outside every block's range is absent from the segment and needs
no read. A delta segment's index is bundled into its
[segment metadata](README.md#segment-metadata), which a cold query reads once. A base
segment's index is its own object instead, since queries use the
[shared dictionary](#shared-dictionary-bssd) and only the builder reads it.

## Term dictionary block (BSDI)

A dictionary block holds up to 8,192 fixed-width entries of 40 bytes after the
[file header](README.md#file-header), sorted by ascending term key. The builder writes
blocks of 512 entries, the last holding the remainder, so a full block is 16 + 512 × 40 =
20,496 bytes; a reader accepts any block of up to 8,192. The header's record count is the
number of entries. Entry *i* starts at byte 16 + 40*i*, so nothing is parsed.

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 8 | u64 | Term key |
| 8 | 4 | u32 | Document frequency in this segment: the number of units (documents or children) with at least one posting |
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
offsets the entry holds are absolute offsets in their files.

## Shared dictionary (BSSD)

An epoch committed by a rebuild or a merge names a shared dictionary in its manifest
(`sharedDictionary`): an index, a blocks file, and the list of segment IDs it covers. Both
files live under `shared/{ksuid}/`, a folder named by a fresh KSUID that the writing
builder attempt mints, so no two attempts at one epoch ever write the same name, and they
never change. Epochs that add delta segments keep their parent's shared dictionary, and
the new segments, which it does not list, use their own dictionaries.

`dict-index.bin` is a [dictionary index](#dictionary-index-bsdx) of the shared blocks,
with the same 24-byte entries, its offsets into `dict-blocks.bin`. The u32 offsets limit
the blocks file to 4 GiB; the builder fails the commit rather than pass it.

`dict-blocks.bin` is `BSSD` blocks back to back. The builder closes a block once it
reaches about 64 KiB, so a lookup reads one ranged read of about that size. The block's
header gives the number of terms, *n*. After the header:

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
its term key and reserved bytes, after the segment's position in the manifest's list:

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

To look a key up, binary-search the index for its block, read the block, and
binary-search the offset table by the key at each record's start. The record lists the
term's entry in every covered segment that holds it; a covered segment it does not list
has no such term. A reader decodes only the record it finds.

## Posting file (BSPO)

Posting lists are packed back to back after the header, without alignment, until the file
passes about 8 MB; the builder then starts the next file. The header's record count is the
number of posting lists in the file. The ordinals in a list are segment-local document
ordinals, or [child ordinals](README.md#ordinals) for a child-unit field, and they are
strictly ascending. Every posting's impact is between 1 and 255.

### Unblocked lists

A list with at most 128 postings is unblocked (dictionary flag bit 0 clear):

```text
varint n | varint delta[0] … delta[n-1] | u8 impact[0] … impact[n-1]
delta[0] = ord[0];  delta[i] = ord[i] − ord[i−1]
```

### Blocked lists

A longer list is split into blocks of 128 postings, the last possibly shorter, behind a
skip table that makes each block independently fetchable. Offsets in this layout are
relative to the start of the list.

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

Block *j* ends where block *j* + 1 begins, and the last block ends at the list's length
from the dictionary. The list head (the counts and skip table) is 8 + 16*B* bytes, which
the dictionary also records as the head length.

```text
Posting list, blocked (df = 300)
┌──────────┬──────────┬─────────────────────────────┬───────────────────┬───────────────────┬────────────────┐
│ u32 n=300│ u32 B=3  │ skip[0] skip[1] skip[2]     │ block 0           │ block 1           │ block 2        │
│          │          │ 16 B each: lastOrd, offset, │ 128 varint deltas │ 128 varint deltas │ 44 deltas      │
│          │          │ posGroup, maxImpact, count  │ 128 impact bytes  │ 128 impact bytes  │ 44 impacts     │
└──────────┴──────────┴─────────────────────────────┴───────────────────┴───────────────────┴────────────────┘
 ◄──────── list head: 8 + 16 × 3 = 56 bytes ─────────►◄──────── fetched only if they can matter ────────────►
```

*Figure 1. Anatomy of a blocked posting list. The head is small enough to fetch alone, and
each block is one ranged read.*

### The whole-read rule

A query reads a list of up to 32 KiB (32,768 bytes) whole, blocked or not: at that size
one request costs less than a second round trip to read only part of it. For a longer
list, it first reads only the list head (the dictionary's head length), then fetches the
blocks it needs with coalesced ranged reads. Which blocks it needs is decided by the
skipping rules in [ranking](../ranking.md#lexical-retrieval).

## Impacts

Impacts are computed once, at build time, per (term, unit, field variant).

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

   * *N* and df count units: documents for a document-unit field, children for a
     child-unit field. df(*t*) is the number of units with at least one occurrence of *t*
     in the field variant.
   * tf(*t*, *d*) is the number of positions holding *t* in unit *d*'s field variant.
   * len(*d*) is unit *d*'s position count in the field variant, so alternatives at one
     position count once ([Producers](../producers.md#token-positions)), and avgLen is the
     variant's total positions divided by the number of units in which it is non-empty. A variant with
     no non-empty units uses avgLen = 1.
   * *k₁* and *b* are the schema's `bm25` constants.

**Per-segment scale.** Every segment computes its own `impactScale` from its own
text-field postings (the maximum is over every posting of every term of every `text` field
variant in the segment) and records it in the manifest, so the largest score in each
segment maps to 255 and no build ever clamps. A segment with no text-field postings has
`impactScale` 1. At query time a posting contributes (weight × impact) / impactScale,
using its own segment's scale, where the weight is the field variant's schema weight or
the request's boost. Scores from different segments are therefore directly comparable.

**Engine posting spaces.** The engine's own variant,
[indexed keywords](fast-values.md#indexed-keywords) (`{field}.kw`), uses the same
dictionary and posting formats, but every posting in it stores impact 1 and it plays no
part in `impactScale`. It is never scored. **Planned, not built:** a query reading it as a
filter ([indexed keywords](fast-values.md#indexed-keywords)).

**Base builds.** A base build (a rebuild or a merge) computes *N*, df, and avgLen over its
own units, and chooses each pair variant's common words from its own units.

**The delta rule.** A delta build cannot see the whole index's postings, so it uses
index-wide statistics from the parent manifest:

   * *N* is the parent's `stats.docCount` (or `stats.childCount` for a child-unit field),
     which counts only live documents.
   * df is the sum of every existing segment's df for the term plus the delta's.
   * avgLen comes from the parent's `stats.fieldAvgLen`.
   * Each pair variant's common words are those of the epoch's first base segment, so
     the delta's pair tokens are the same terms as the base's.

Because the summed df counts tombstoned units and the delta's own units while *N* counts
neither, a delta uses min(df, *N*) so that idf never goes negative. The next merge
recomputes every statistic and impact exactly.

## Positions (BSPS)

Positions are stored only for field variants with `positions: true`. The header's record
count is the number of term regions in the file. Each such term has a region in a position
file, located by its dictionary entry, holding one group per posting block (one group in
total for an unblocked list, starting at the region's offset 0). For a blocked list, group
*j* starts at skip[*j*]'s position group offset and ends where group *j* + 1 starts, or at
the region's end.

A group holds, for each posting in its block, in posting order: a varint count *c*, then
*c* varint position deltas, where the first is the position itself and the rest are gaps
from the previous position. Positions are 0-based [token position](../producers.md#token-positions) indexes within one
field value, or, for a child-unit field, within one child.

```text
group[j]   for each posting in block j:
              varint c | varint p[0] | varint p[1] − p[0] | … | varint p[c−1] − p[c−2]
```

To check a candidate of a document-unit field, find its posting block from the skip table
(the first block whose last ordinal is at least the candidate's ordinal), fetch that one
group, and walk it to the candidate's posting. For a child-unit field, the candidate
document's children are child ordinals firstChild[*d*] to firstChild[*d* + 1] − 1, and
they can span several blocks: fetch the group of every block whose ordinal range (after
the previous block's last ordinal, up to and including its own) intersects that child
range.
