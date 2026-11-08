# Document store

Everything else in a segment finds and ranks ordinals. The document store turns the
winning ordinals back into something a person can see: the document's identifier, its
stored fields (such as a title, a URL, a content type, and an excerpt for the result
snippet), and the keys and anchors of its children for deep linking. It is read only for
the page of results being returned, typically ten or so documents, so however large it
grows it never weighs on the hot path.

Two companion structures serve the builder rather than queries. The document ID map lets a
builder find the ordinal an update or delete replaces, and the document's current version.
The delete-versions file remembers recent deletes, so a delayed, older upsert cannot bring
a deleted document back.

## Design

Documents are assigned dense ordinals at build time ([ordinals](README.md#ordinals)), and
display rows are packed in ordinal order into row groups of 128 rows, each compressed
with gzip. Every group of a segment is stored in one object, one after another, and a
small table of offsets gives each group's byte range. Looking up a page of results means
mapping each winning ordinal to its row group (the ordinal divided by 128, rounded down),
fetching the distinct groups with one ranged read each, decompressing them, and picking
the rows. Groups are small because a query worker can never count on them being cached: a
cold query reads a whole group for each row it returns, so a small group keeps those
reads small. Keeping every group in one object means a segment has two document store
objects however many groups it holds, so the manifest, which every query reads, stays the
same size however large the segment grows; the offsets table is small enough to travel in
the [segment metadata](README.md#segment-metadata) every cold query already reads.
Decompressed groups stay in the in-process cache as parsed objects, so repeat queries pay
nothing.

The store deliberately holds only what the schema lists as `stored`, which is normally a
bounded excerpt rather than full document text. Rendering highlights is the caller's job:
the caller analyzed the text, so it can map the token positions a query's
[highlights](../query.md#highlights) report back to its own text and mark them. Anything
that needs a document's full text belongs to the systems the content came from. Keeping
postings hot and display data lazy is a large part of why a warm instance's working set
stays small.

## Row groups

A row group is the gzip compression of a UTF-8 JSON array of row objects, in ordinal
order, one per document. A row holds:

| Key | Contents |
| --- | --- |
| `ord` | The segment-local ordinal |
| `id` | The document identifier |
| Each `stored` field | The value from the upsert's `stored` object, omitted when the document had none |
| `children` | An array of `{ "key", "anchor" }` for the document's children, in child-index order; a child's index in this array is its child ordinal minus the document's first child ordinal ([child ordinals](README.md#ordinals)), and the [vector row map](vectors.md#row-map-bsvm) refers to children by that index |

```json
[
   {
      "ord": 0,
      "id": "doc-48112",
      "title": "Solar Panel Efficiency",
      "url": "https://example.org/doc-48112",
      "contentType": "article",
      "snippet": "Solar panel efficiency has climbed steadily…",
      "children": [ { "key": "p1", "anchor": "#p1" }, { "key": "p12", "anchor": "#p12" } ]
   }
]
```

The segment entry's `docstore` gives `rowsPerGroup` (128); `groups`, the number of
groups; `rows`, the object `doc/rows.bin` that holds every group's bytes, concatenated in
group order; and `offsets`, the [row group offsets](#row-group-offsets-bsro),
`doc/offsets.bin`. Group *i* holds segment-local ordinals *i* × `rowsPerGroup` to
min(`docCount`, (*i* + 1) × `rowsPerGroup`) − 1. Groups are contiguous and cover every
ordinal in the segment. A row group holds at most 2,000 rows.

## Row group offsets (BSRO)

After the [file header](README.md#file-header) (record count = row groups), the offsets
file holds `groups` + 1 `u32` values: the byte offset of each group within `doc/rows.bin`,
in group order, then the length of `doc/rows.bin`. Group *i* is the bytes from
offsets[*i*] up to offsets[*i* + 1], so a reader fetches it with one ranged read. The file
is bundled into the [segment metadata](README.md#segment-metadata), so a reader finds it
there.

## Source rows

A segment's postings hold quantized impacts under hashed term keys, so the segment cannot
be re-scored from its own index: it records neither term frequencies nor the tokens
themselves. A merge must recompute every impact against the merged corpus's statistics, so
each segment also keeps its documents' **source rows**: each document as the builder read
it from its transaction's parts, minus its vectors. A merge reads the live documents'
source rows and writes the new base with the same segment writer a rebuild uses.

Source rows are gzip-compressed JSON arrays of up to 2,000 rows in ordinal order, stored
at `src/{nnnn}.json.gz` and listed in the segment entry's `source.rowGroups`, each with
`key`, and `fromOrd` and `toOrd`, the inclusive range of segment-local ordinals it holds.
Only merges read them, a whole segment at a time, so their groups are large. They live on
the durable tier only: builders mirror every other segment object to the serving tier, but
never these, and query workers never read them. A row holds:

| Key | Contents |
| --- | --- |
| `id` | The document identifier |
| `version` | The document's version, as a decimal string |
| `text` | Document-unit text fields: field, then variant, then the token array |
| `keywords` | Keyword field values: field, then the array of values |
| `values` | `date` and `number` field values; dates in milliseconds since the Unix epoch |
| `children` | Each child's `key`, optional `anchor`, and `text` (child-unit text fields), in child-index order |
| `stored` | The operation's `stored` object |
| `audiences` | The operation's audiences, with `anyOf` values deduplicated |

Vectors are left out on purpose. A merge copies each vector row's sign signature and int8
rescore components from the old segment, through its [row map](vectors.md#row-map-bsvm);
both depend only on the row's own vector, never on the rest of the corpus, so the copy is
exact. Keeping full-precision vectors would cost 4 bytes per dimension per row (4,096
bytes for a 1,024-dimension vector), many times the size of the rows the index actually
uses.

## Document ID map (BSIM)

After the [file header](README.md#file-header) (record count = documents in the segment),
the map holds one 24-byte entry per document, sorted by ID hash and then ordinal:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 8 | u64 | ID hash: the first eight bytes of the MD5 digest of the UTF-8 document ID, read big-endian |
| 8 | 8 | u64 | The document's version |
| 16 | 4 | u32 | Segment-local ordinal |
| 20 | 4 | u32 | Reserved |

Entry *i* starts at byte 16 + 24*i*. To find the ordinal an update or delete replaces, a
builder binary-searches each segment's map for the ID hash, skips ordinals that are
tombstoned, and confirms each match against the document store row's `id`, because two IDs
can share a hash. The live entry's version is the document's stored version for the
[version rule](../builder.md#the-version-rule).

## Delete versions (BSDV)

`deletes/{ksuid}.bin` lives outside any segment and is referenced by the manifest's
`deletes` key. After the header (record count = entries), it holds 32-byte entries sorted
by ID hash, followed by a string region:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 8 | u64 | ID hash, computed as in the document ID map |
| 8 | 8 | u64 | The delete's version |
| 16 | 8 | u64 | Deletion time in milliseconds since the Unix epoch |
| 24 | 4 | u32 | Offset of the document ID's UTF-8 bytes, relative to the start of the string region |
| 28 | 4 | u32 | Length of the document ID in bytes |

The string region begins immediately after the last entry, at byte 16 + 32 × entries. A
lookup binary-searches by hash and confirms the ID itself, not just the hash.

**Filter deletes.** Header flag bit 0 set means the file also holds filter deletes; a file
without them has flags 0 and ends at its string region. With the flag set, a filter-delete
region follows the string region, and the file's last 8 bytes locate it:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| end − 8 | 4 | u32 | Absolute offset of the filter-delete region |
| end − 4 | 4 | u32 | Number of filter-delete entries |

Each entry in the region, back to back:

| Size | Type | Field |
| --- | --- | --- |
| 8 | u64 | The filter delete's version |
| 8 | u64 | Deletion time in milliseconds since the Unix epoch |
| 4 | u32 | Length in bytes of the filters that follow |
| length | UTF-8 | The filters, as the canonical JSON of the commit record's `filters` array |

Entries are sorted by version, then by their filter bytes. Filter deletes are few (about
one per replace or scoped replacement), so a builder evaluates every entry against each
upserted document rather than indexing them.

Every epoch whose recorded deletes changed writes a new file under a fresh KSUID, keeping
only entries younger than `changeRetentionDays`; a rebuild always writes one, carrying
the parent's entries forward and adding the replace's own deletes. Other epochs, such as
merges, carry the parent's file over, and a rollback keeps the file of the epoch it
restores. The deletion time comes from the builder's clock and decides only how long a
delete is remembered, so minutes of clock skew against a retention of days do not matter.
How builders use these versions is specified in
[the builder](../builder.md#the-version-rule).
