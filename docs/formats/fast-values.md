# Fast-value columns

A fast-value column holds one field's values for every document in a segment, as an array
indexed by segment-local document ordinal. Queries use fast values wherever they need a
document's value rather than the documents that have a value: filters (`site` is `web`,
`publicationDate` is on or after 2020-01-01), [facets](../query.md#facets),
[sorts](../query.md#sort), the recency adjustment, and the schema's tie-break fields.
Because the column is a flat array, looking up a candidate's value is one offset
computation, and one column read serves every candidate in the segment.

A field gets a fast-value column when its [schema](../schema.md) declaration sets `fast:
true`. Fast values are document-unit only. Every field a request filters on, facets, or
sorts by, every `tieBreak` field, and the recency adjustment's date and `appliesTo` fields
must be `fast: true`; schemas and requests that name a field without a column are
rejected.

## Layout (BSFV)

After the [file header](README.md#file-header) (record count = documents in the segment),
the column's layout depends on the field's kind:

| Kind | Layout after the header | Missing value |
| --- | --- | --- |
| `date` | `i64` milliseconds since the Unix epoch, UTC, one per document | `i64` minimum (−2⁶³) |
| `number` | `f64`, one per document | NaN |
| `keyword` | `u32` offsets[docCount + 1], then `u32` string IDs; document *d*'s values are IDs offsets[*d*] to offsets[*d*+1] − 1 | Empty range |

The file does not record its kind; the reader takes it from the schema. For a `date` or
`number` column, document *d*'s value is at byte 16 + 8*d*. For a `keyword` column,
offsets[0] = 0, offsets[docCount] is the total number of string IDs, and the string IDs
begin at byte 16 + 4(docCount + 1). The builder writes each document's string IDs distinct
and in ascending order.

## Keyword string tables

Keyword string IDs index `fast/{field}.strings.json`, a JSON array of strings in the same
segment; a string's ID is its index in the array. Each segment has its own table, so a
query translates its filter values through each segment's table, and a filter value
missing from a segment's table matches no document in that segment.

## Indexed keywords

A keyword field marked `indexed: true` also gets ordinary postings under the field variant
`{field}.kw`: one token per distinct value, with the value as the token, and impact 1 on
every posting. A keyword field may be `fast`, `indexed`, or both, but a filter needs
`fast`.

[Keyword matching](../ranking.md#keyword-matching) reads these postings. **Planned, not
built:** using them to drive a filter's candidates.

A text variant with `wordCounts: true` has a number column named
`{field}.{variant}.count`, holding each document's count of distinct tokens, in the same
format as other number columns.

## How queries use columns

The collector applies filters before it inserts a candidate, using the same column reads
as tie-breaks and recency. The filter rules are specified in
[query execution](../query.md#request), and the ordering and recency rules, including how
missing values compare, in [ranking](../ranking.md#final-order-pins-and-paging).
