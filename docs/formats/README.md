# Storage formats

Everything Quarry stores is either a small JSON document (the manifest, string tables,
document store row groups) or a binary file in one of the formats in this folder. Binary
files are designed to be read in place: fixed-width records sit at computable offsets, so
a reader can binary-search a dictionary block or jump to a vector row without parsing
anything first, and a query can fetch exactly the byte range it needs with a ranged read.
Every file is immutable once written (see [the block model](../architecture.md)), which is
why none of these formats has room for in-place updates, free lists, or versioned pages: a
change always produces new files.

This page defines the conventions every format shares. Read it first; the other pages
assume it.

## The format documents

| Document | Contents |
| --- | --- |
| [Conventions](README.md) (this page) | Byte order, varints, the file header and magic codes, segment metadata, term keys, ordinals and the child map, identifiers, integrity, and compatibility |
| [Manifest](manifest.md) | The commit-log entry that describes one epoch: segments, statistics, object table, and the rules for writing it |
| [Lexical](lexical.md) | The dictionary index and blocks, the shared dictionary, posting lists with precomputed impacts, and positions |
| [Fast values](fast-values.md) | Per-document columns for dates, numbers, and keywords used by filters, recency, and tie-breaks |
| [Vectors](vectors.md) | Binary signatures, int8 rescore vectors, the row map, the partition directory, and the partition build |
| [Document store](document-store.md) | Row groups and their offsets, the document ID map, and delete versions |
| [Permissions](permissions.md) | The permission string table, index, and groups, claim compilation, the `subset-match` predicate, and computing visibility |
| [Tombstones](tombstones.md) | Deleted-ordinal bitmaps |
| [Sizing](sizing.md) | Size formulas for every structure, with a computed worked example |

Where these files live in storage is described in [storage](../storage.md); how they come
to exist is described in [the builder](../builder.md); how queries read them is described
in [query execution](../query.md) and [ranking](../ranking.md). Terms are defined in the
[glossary](../glossary.md).

## Byte order and numbers

All multi-byte integers are little-endian. Floating-point values are IEEE 754,
little-endian: binary32 (`f32`) for vectors in operations and requests, and binary64
(`f64`) for `number` fast values. `u8`, `u16`, `u32`, and `u64` are unsigned integers of
that many bits; `i8` and `i64` are signed two's-complement integers.

Two values are deliberately big-endian, and each says so where it is defined: the term key
and document ID hash are read big-endian out of an MD5 digest, and a KSUID's timestamp is
big-endian. Both choices make numeric order agree with the order of the value's textual
form.

## Varints

A varint is an unsigned LEB128 integer: seven bits per byte, least significant group
first, with the high bit set on every byte except the last. A `u32` value takes one to
five bytes. For example, 5 encodes as `0x05`, 127 as `0x7F`, 128 as `0x80 0x01`, and 300
as `0xAC 0x02`.

A reader rejects a varint that runs past the end of its region or that encodes a value
larger than 2³² − 1.

## File header

Every binary file in a Quarry format begins with a 16-byte header. Data begins at byte 16,
and every offset in these specifications is an absolute file offset unless it is marked
relative.

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 4 | ASCII | Magic: the file type code below |
| 4 | 2 | u16 | Format version, currently 1 |
| 6 | 2 | u16 | Flags, type-specific; 0 unless a format says otherwise |
| 8 | 4 | u32 | Record count; its meaning is given per file type |
| 12 | 4 | u32 | Reserved, 0 |

No file type defines header flags in format version 1, so the flags field is always 0.

| Magic | File | Record count means | Specified in |
| --- | --- | --- | --- |
| `BSDI` | Term dictionary block | Entries in the block | [Lexical](lexical.md#term-dictionary-block-bsdi) |
| `BSDX` | Dictionary index | Dictionary blocks | [Lexical](lexical.md#dictionary-index-bsdx) |
| `BSSD` | Shared dictionary block | Terms in the block | [Lexical](lexical.md#shared-dictionary-bssd) |
| `BSPO` | Posting file | Posting lists in the file | [Lexical](lexical.md#posting-file-bspo) |
| `BSPS` | Position file | Term regions in the file | [Lexical](lexical.md#positions-bsps) |
| `BSCM` | Child map | Documents in the segment | [Child map](#the-child-map-bscm) below |
| `BSIM` | Document ID map | Documents in the segment | [Document store](document-store.md#document-id-map-bsim) |
| `BSDV` | Delete versions | Entries | [Document store](document-store.md#delete-versions-bsdv) |
| `BSFV` | Fast-value column | Documents in the segment | [Fast values](fast-values.md) |
| `BSVB` | Binary signature matrix | Vector rows | [Vectors](vectors.md#binary-signature-matrix-bsvb) |
| `BSVQ` | int8 rescore matrix | Vector rows | [Vectors](vectors.md#int8-rescore-matrix-bsvq) |
| `BSVM` | Vector row map | Vector rows | [Vectors](vectors.md#row-map-bsvm) |
| `BSVP` | Vector partition directory | Partitions | [Vectors](vectors.md#partition-directory-bsvp) |
| `BSPX` | Permission index | Audience groups | [Permissions](permissions.md#index-bspx) |
| `BSPG` | Permission groups | Always 0 | [Permissions](permissions.md#groups-bspg) |
| `BSMB` | Segment metadata | Sections | [Segment metadata](#segment-metadata) below |
| `BSRO` | Row group offsets | Row groups | [Document store](document-store.md#row-group-offsets-bsro) |
| `BSWL` | Word list | Variants | [Word lists](word-list.md) |

The header applies only to the formats in this table. Files in established external
formats keep those formats unchanged and carry no Quarry header: tombstone bitmaps are
Roaring bitmaps in the Roaring portable serialization ([tombstones](tombstones.md)),
document store row groups are gzip-compressed JSON ([document store](document-store.md)),
and the manifest and string tables are plain JSON.

## Segment metadata

A segment holds several small structures that nearly every query reads: the dictionary
index, the child map, the permission string table and index, the row group offsets, and
each vector field's partition directory. Stored as separate objects, they cost a cold
query one read apiece on every segment it touches, and each read pays the store's full
request latency however few bytes it returns. So the builder bundles them into one
object per segment, `meta.bin`, and a cold query reads it once.

The bundle holds exactly these objects, named by their keys within the segment:

   * `dict/index.bin`, the [dictionary index](lexical.md#dictionary-index-bsdx), in a
     delta segment only
   * `children.bin`, the [child map](#the-child-map-bscm)
   * `aud/strings.json` and `aud/index.bin`, the [permission string
     table](permissions.md) and [index](permissions.md#index-bspx)
   * `doc/offsets.bin`, the [row group offsets](document-store.md#row-group-offsets-bsro)
   * every `vec/{field}/partitions.bin`, the [partition
     directories](vectors.md#partition-directory-bsvp)

The builder moves each of them into the bundle instead of writing it separately. The
segment entry still names each one by its own key, as if it were an object of its own,
and gains `meta`, the bundle's key. A reader that needs one of these keys loads the bundle
once, caches it, and takes the section by name; every other key is an object of its own.
Because the bundled keys are no longer objects, the entry's `objects` table lists
`meta.bin` in their place ([manifest](manifest.md#segment-entries)). A base segment keeps
its dictionary index as an object of its own, listed in `objects`, because queries look
its terms up in the epoch's [shared dictionary](lexical.md#shared-dictionary-bssd) and
only the builder reads the index; a reader finds any key listed in `objects` there, not in
the bundle.

After the [file header](#file-header) (record count = sections), the bundle holds a table
of sections sorted by name, then the sections' bytes in the same order:

| Size | Type | Field |
| --- | --- | --- |
| 2 | u16 | Length of the section's name in bytes |
| *n* | UTF-8 | The name: the section's key within the segment, such as `dict/index.bin` |
| 4 | u32 | Offset of the section's bytes from the start of the file |
| 4 | u32 | Length of the section's bytes |

Each section's bytes are exactly what its object would have held, header included, so a
section is read and verified the same way as the object it replaces. A reader rejects a
bundle whose section runs past the end of the file, and a segment entry that names a
bundled key the bundle lacks.

## Term keys

A term key identifies one token in one field variant. It is a `u64`: the first eight bytes
of the MD5 digest of the key input, read big-endian, so that numeric order matches the
order of the key's 16-digit hexadecimal form. MD5 is used here only as a fast,
well-distributed hash, not for security; nothing about Quarry's safety depends on keys
being hard to forge.

The key input is the UTF-8 string `{fieldVariant}:{token}`, prefixed with `{salt}:` when
the index's term-key salt is non-zero. The salt is the manifest's `termKeySalt`, a
non-negative integer written in decimal. For example, the token `solar` in the `exact`
variant of the `title` field has key input `title.exact:solar` at salt 0, and
`3:title.exact:solar` at salt 3. The index has one salt at a time, and every segment of an
epoch uses it.

Hashing makes keys fixed-width and uniformly distributed, so dictionary entries are
fixed-width and a lookup is a binary search. Quarry never enumerates terms or scans them
by prefix, so a hashed key loses nothing it needs.

### Field and variant names

Names are constrained so that a key input always parses one way, and so that names are
safe as storage path segments:

   * A field name matches `[A-Za-z][A-Za-z0-9]*`. Field names in one schema are unique
     regardless of case, so storage paths built from them (such as `fast/{field}.bin`)
     never collide on case-insensitive file systems.
   * A variant name matches `[a-z][a-z0-9_]*`.
   * A field variant is written `{field}.{variant}`, for example `title.exact`.
   * Names beginning with an underscore are reserved for the engine. The engine uses
     the variant `kw` for the postings of an `indexed` keyword field (`{field}.kw`, see
     [fast values](fast-values.md)).
   * Neither a field nor a variant name can contain a colon, so the first colon after the
     salt always ends the field variant, and tokens may contain anything, including
     colons.

### Collisions

Two different key inputs that hash to the same key share one posting list in a segment, so
a query for either token also matches the other's documents there. A builder can detect a
collision only among the key inputs of the segment it is writing: it holds every distinct
key input of that segment, while other segments store only hashes.

   * **A rebuild picks the salt.** A rebuild holds every token of the index, so it chooses
     the smallest salt, starting from 0, under which no two key inputs of the new base
     segment collide, and records it as the new epoch's `termKeySalt`.
   * **Deltas and merges never change the salt.** Their keys must line up with every other
     segment's, so they always use the parent manifest's salt. A delta that finds a
     collision among its own key inputs commits anyway. A delta also cannot tell whether
     one of its keys that already appears in another segment is the same token or a
     different token with the same hash, and a merge, which combines stored segments,
     cannot tell either; such a cross-segment collision goes undetected.

In every case the two tokens share one posting list in that segment. The builder reports
the collisions it detected as `termKeyCollisions` in its build record
([observability](../observability.md)), so the deployment can request a rebuild with a
replace, which picks a salt free of collisions.

A collision is a relevance blemish, never a safety problem. Tombstones, filter columns,
and the permission predicate never use term keys. **Planned, not built:** candidate
selection from [indexed keywords](fast-values.md#indexed-keywords). That posting space
would only nominate candidates, so a collision there could only over-match, and the exact
checks would still decide which documents a caller may see.

The probability of a collision is small and easy to compute. For *n* distinct key inputs
in one segment, the birthday bound gives:

```latex
P(\text{collision}) \approx \frac{n(n-1)}{2 \cdot 2^{64}}
```

As arithmetic for a hypothetical segment of 3,000,000 distinct key inputs, that is about
2.4 × 10⁻⁷ per build. The chance that a delta of *d* new key inputs collides with one of
*n* keys in other segments is about *d* · *n* / 2⁶⁴; for 10,000 delta keys against
3,000,000 existing keys, about 1.6 × 10⁻⁹ per delta.

## Ordinals

An ordinal is a dense integer position: the first item is 0, the next is 1, and so on,
with no gaps. Ordinals let formats store per-item data as arrays indexed by position
instead of maps keyed by identifier.

**Document ordinals.** Each segment numbers its documents densely from 0 in build order:
the segment-local ordinal. The manifest assigns each segment an `ordBase`, and the
index-wide ordinal is `ordBase + local ordinal`. Segments are listed in the manifest in
ascending `ordBase` order, and each segment's `ordBase` is the sum of the `docCount`
values of the segments before it, so index-wide ordinals are unique within an epoch.
Index-wide ordinals are only meaningful within one epoch: a merge renumbers everything.

**Vector row ordinals.** Vector rows are numbered densely from 0 in partition order,
separately for each vector field in each segment ([vectors](vectors.md)).

**Child ordinals.** Children are the entries of child-unit fields, such as the passages of
a document (see [schema](../schema.md#units-documents-and-children)). They are numbered
densely from 0 per segment, contiguously by document: document *d*'s children are child
ordinals firstChild[*d*] to firstChild[*d* + 1] − 1, in the order the document lists them.
A child's index within its document, used by the document store and the vector row map, is
its child ordinal minus firstChild[*d*]. Postings of a child-unit field carry child
ordinals in place of document ordinals.

### The child map (BSCM)

The child map converts between document and child ordinals. After the header (record count
= documents in the segment), it stores each document's child count in ordinal order: one
byte for a count below 255, or the byte 255 followed by a `u32` count for a count of 255
or more. Most documents have few children, so the file is about one byte per document,
small enough to travel in the [segment metadata](#segment-metadata).

A reader rebuilds firstChild[docCount + 1] by prefix sums: firstChild[0] = 0, and
firstChild[*d* + 1] = firstChild[*d*] + document *d*'s count, so firstChild[docCount] is
the segment's child count and a document with no children has firstChild[*d*] =
firstChild[*d* + 1]. To find a child's document, binary-search for the largest *d* with
firstChild[*d*] ≤ the child ordinal. To find a document's children, read two adjacent
entries. A segment whose
schema has no child-unit fields has no child map.

## Identifiers

**Index identifiers.** An index identifier matches `[a-z0-9-]{1,64}`.

**Epoch numbers.** Epochs are numbered from 1 per index. Storage keys write an epoch
number as 12 zero-padded decimal digits (epoch 42 is `000000000042`), so key order is
numeric order.

**KSUIDs.** Segment identifiers, the names of transactions' parts folders and commit
records, and the names of other objects a builder writes outside segments are KSUIDs
(K-sortable unique identifiers). A KSUID is 20 bytes:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | Big-endian `u32` count of seconds since 2014-05-13T16:53:20Z (Unix time 1,400,000,000) |
| 4 | 16 | Random bytes |

Its text form treats the 20 bytes as one 160-bit big-endian unsigned integer and writes it
in base62 with the alphabet `0`–`9`, `A`–`Z`, `a`–`z`, in that order, left-padded with `0`
to exactly 27 characters. Because the alphabet is in ASCII order and the width is fixed,
sorting KSUID strings by bytes sorts them by creation time, to the second. The smallest
KSUID for a given second is its timestamp followed by 16 zero bytes; listing a folder of
KSUID-named objects starting after that value finds everything created at or after that
second.

## Integrity

Every object is uploaded with a full-object CRC64NVME checksum, which S3 computes by
default for new uploads and which the file-system adapter computes itself
([storage](../storage.md)). The manifest's object tables record each object's byte length
and checksum, written as base64 of the big-endian 8-byte checksum value, the form S3
reports.

   * A reader that fetches a whole object verifies its checksum.
   * Whenever a reader reads a file's header, it checks the magic, the format version, and
     the record count against what the manifest says the file should be, and rejects the
     file on any mismatch.
   * A reader that fetches a range verifies that the range lies inside the recorded
     length, and that the bytes decode to exactly their stated size. A posting list that
     does not end where its dictionary entry says it ends is corrupt.
   * When a builder copies objects from the durable tier to the serving tier, it compares
     each serving copy's checksum with the durable original before it publishes the
     manifest ([builder](../builder.md)).

## Compatibility

   * A reader rejects any file whose format version it does not know, and any manifest
     whose `formatVersion` it does not know.
   * Reserved fields are written as zero and ignored on read.
   * New file types and new manifest keys may be added without a version change. A reader
     ignores manifest keys it does not know.
   * Changing an existing layout changes that file type's format version.
