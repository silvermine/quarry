# Fast-value columns

A fast-value column holds the values of one field for every document in a segment, as an
array indexed by segment-local document ordinal. Queries use fast values where they need
the value of a document, not the documents that have a value:

   * Filters (`site` is `web`, `publicationDate` is on or after 2020-01-01).
   * [Facets](../query.md#facets).
   * [Sorts](../query.md#sort).
   * The recency adjustment.
   * The tie-break fields of the schema.

The column is a flat array. Thus a lookup of the value of a candidate is one offset
calculation, and one column read serves every candidate in the segment.

A field gets a fast-value column when its [schema](../schema.md) declaration sets
`fast: true`. Fast values are document-unit only. These fields must be `fast: true`:

   * Every field that a request filters on, facets, or sorts by.
   * Every `tieBreak` field.
   * The date field and the `appliesTo` fields of the recency adjustment.

A schema or a request that names a field without a column is rejected.

## Layout (BSFV)

After the [file header](README.md#file-header) (record count = documents in the segment),
the layout of the column depends on the kind of the field:

| Kind | Layout after the header | Missing value |
| --- | --- | --- |
| `date` | `i64` milliseconds since the Unix epoch, UTC, one per document | `i64` minimum (−2⁶³) |
| `number` | `f64`, one per document | NaN |
| `keyword` | `u32` offsets[docCount + 1], then `u32` string IDs; document *d*'s values are IDs offsets[*d*] to offsets[*d*+1] − 1 | Empty range |

The file does not record its kind. The reader gets the kind from the schema. For a `date`
or `number` column, the value of document *d* is at byte 16 + 8*d*. For a `keyword`
column, offsets[0] = 0, offsets[docCount] is the total number of string IDs, and the
string IDs start at byte 16 + 4(docCount + 1). The builder writes the string IDs of each
document distinct and in ascending order.

## Keyword string tables

Keyword string IDs index `fast/{field}.strings.json`, a JSON array of strings in the same
segment. The ID of a string is its index in the array. Each segment has its own table.
Thus a query translates its filter values through the table of each segment. A filter
value that is not in the table of a segment matches no document in that segment.

## Indexed keywords

A keyword field marked `indexed: true` also gets ordinary postings under the field variant
`{field}.kw`: one token per distinct value, with the value as the token, and impact 1 on
every posting. A keyword field can be `fast`, `indexed`, or both, but a filter needs
`fast`.

[Keyword matching](../ranking.md#keyword-matching) reads these postings. **Planned, not
built:** a filter that gets its candidates from these postings.

A text variant with `wordCounts: true` has a number column named
`{field}.{variant}.count`. The column holds the count of distinct tokens of each document,
in the same format as other number columns.

## Value spans

A text variant with a `valueGap` ([Schema](../schema.md#field-options)) also has a column
named `{field}.{variant}.values`, in the `keyword` layout without a string table. A
document's list holds two `u32` values for each value of the field, in text order: the
position of its first token, and its count of distinct words. A run of at least `valueGap`
empty positions ends a value, and a value with no token is no value. Thus a value runs
from its first position to the first position of the next value. An
[exact word list](../ranking.md#extra-word-lists) reads it.

## Row counts

A vector field with `rowCounts: true` ([Schema](../schema.md#field-options)) has a number
column named `{field}.rows`. It holds each document's count of rows in the field: 0 or 1
for a document-unit field, and the number of children with a vector for a child-unit
field. A [fallback field](../ranking.md#similarity-scoring) reads it.

## How queries use columns

The collector applies filters before it inserts a candidate. It uses the same column reads
as tie-breaks and recency. [Query execution](../query.md#request) specifies the filter
rules. [Ranking](../ranking.md#final-order-pins-and-paging) specifies the ordering and
recency rules, including how missing values compare.
