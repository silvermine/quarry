# Index schema

Quarry is not hard-wired to any corpus. Like most search engines, it is configured by an
index schema: a declaration of which fields a document has and how each one is indexed.
The schema is JSON, and it is stored whole in every [manifest](formats/manifest.md), so
every epoch carries the exact schema its bytes were built with.

A field is declared with a kind:

   * **text**: pre-tokenized text. Quarry never analyzes text itself; the producer
     supplies each field's tokens ([producers](producers.md)), and the query caller
     supplies the query's tokens.
   * **keyword**: exact-match string values, for filters and, optionally, postings.
   * **date** and **number**: single values, for filters, recency adjustments, and
     tie-breaks.
   * **vector**: one embedding per unit, with its dimension count and quantization
     settings. The producer and the query caller compute embeddings; Quarry only stores
     and compares them.
   * **permission**: the audience records that decide who may see a document
     ([permissions](formats/permissions.md)).

A text field may declare variants: alternate token forms of the same field, such as an
`exact` form and a `loose` (more aggressively normalized) form. Each variant is indexed as
its own posting space with its own default weight, so a query can reward exact matches
more than loose ones. Variant names, and what each variant means, are the deployment's
choice.

A variant may instead be a **pair variant**, which names another variant of the same field
as its source (`pairsOf`). Producers send no tokens for it; the builder derives them. For
each adjacent pair of distinct source tokens that includes a common word, it indexes one
pair token that ignores the pair's order, and BM25 scores it like any term. A phrase made
entirely of common words gets almost no weight from BM25 otherwise, so a document that
quotes one can rank too low for phrase rescoring ever to reach it; a pair of common words
side by side is rare enough to weigh. [Ranking](ranking.md#pair-terms) specifies how
common words are chosen and how queries form pair tokens.

The schema also names how child entries fold into their documents (collapse), the
tie-break fields for final ordering, optional score adjustments such as recency, and
defaults for query-time parameters. Every value in the example below is one possible
schema, not engine behavior.

## Build-time and query-time parameters

The schema's tunables fall into two classes with very different change costs.

**Build-time parameters** are baked into the stored bytes. The BM25 constants (`k1` and
`b`) and length normalization are folded into each posting's precomputed
[impact](formats/lexical.md#impacts); field kinds, units, and variants decide which
posting spaces and columns exist; `positions`, `fast`, `indexed`, `stored`, the vector
dimensions, and the permission predicate and attributes decide which bytes are written.
Changing any of these means rebuilding the index, the same contract as changing a field
mapping in other search engines.

**Query-time parameters** ride on each request and cost nothing to change: which fields to
search, per-field-variant boosts, filters over fast values, the phrase-rescore window,
weight, and mode, the fusion weights and reciprocal rank fusion constant, the vector scan
target, the depth, and result count and offset. Boosts are exact rather than approximate,
because impacts are stored per field variant and scale cleanly during accumulation. The
schema's variant `weight` values and its `queryDefaults` are only defaults for these
parameters: a request overrides any of them for free
([query execution](query.md#request)). Changing the stored defaults themselves is a
schema change, which changes the `schemaHash` and takes a replace transaction
([below](#which-changes-require-a-rebuild)).

Collapse (including the breadth bonus) and the recency adjustment are schema
configuration, not query-time parameters: a request cannot change them.

A deployment therefore tunes relevance mostly at query time, and reserves rebuilds for
structural changes.

## Example

This example declares a title and a body with two token variants each, a pair variant of
the body, a publication date, two keyword fields, a passage-level vector, and audiences
with two attributes.

```json
{
   "fields": {
      "title": {
         "kind": "text",
         "unit": "document",
         "variants": {
            "exact": { "weight": 4.0, "positions": true, "exact": true },
            "loose": { "weight": 2.0 }
         }
      },
      "content": {
         "kind": "text",
         "unit": "child",
         "variants": {
            "exact": { "weight": 1.0, "positions": true, "exact": true },
            "loose": { "weight": 0.5 },
            "pairs": { "weight": 1.0, "pairsOf": "exact", "commonShare": 0.05, "maxCommonWords": 256 }
         }
      },
      "publicationDate": { "kind": "date", "fast": true },
      "contentType": { "kind": "keyword", "fast": true, "indexed": true },
      "site": { "kind": "keyword", "fast": true, "indexed": true },
      "chunkVector": {
         "kind": "vector",
         "unit": "child",
         "dims": 1024,
         "partitioning": { "minRows": 50000, "maxPartitions": 768, "kmeansPasses": 2 }
      },
      "audiences": {
         "kind": "permission",
         "predicate": "subset-match",
         "defaultVisibility": "public",
         "attributes": {
            "region": { "id": 0, "kind": "anyOf" },
            "office": { "id": 1, "kind": "exact" }
         }
      }
   },
   "stored": [ "title", "url", "contentType", "snippet" ],
   "bm25": { "k1": 1.2, "b": 0.5 },
   "collapse": { "key": "document", "aggregate": "max", "breadthBonus": { "perExtraChild": 0.0, "cap": 0.0 } },
   "tieBreak": [ { "field": "publicationDate", "order": "desc" } ],
   "adjustments": {
      "recency": {
         "field": "publicationDate", "halfLifeDays": 365, "floor": 0.5,
         "appliesTo": { "field": "contentType", "anyOf": [ "news" ] }
      }
   },
   "queryDefaults": {
      "k": 10, "rescoreWindow": 100, "rrfK": 60, "vectorScanTarget": 48000,
      "phraseWeight": 0.032, "phraseMode": "proximity", "match": "loose"
   }
}
```

## Field kinds

| Kind | Meaning | Stored as |
| --- | --- | --- |
| `text` | Pre-tokenized text, one posting space per variant | [Dictionary, postings, and optional positions](formats/lexical.md) |
| `keyword` | Exact values; `fast` for filters, `indexed` for postings that [`keywordMatch`](ranking.md#keyword-matching) reads | [Fast-value column](formats/fast-values.md); postings under `{field}.kw` |
| `date`, `number` | Single values for filters, recency, and tie-breaks | [Fast-value column](formats/fast-values.md) |
| `vector` | One embedding per unit | [Binary signatures, int8 rows, row map, and partition directory](formats/vectors.md) |
| `permission` | Audience records, grouped by type and value with bitmaps of the documents that carry them | [Permission string table, index, and groups](formats/permissions.md) |

Field names match `[A-Za-z][A-Za-z0-9]*` and are unique regardless of case; variant names
match `[a-z][a-z0-9_]*`; names beginning with an underscore are reserved for the engine
([naming rules](formats/README.md#field-and-variant-names)).

### Field options

| Option | Applies to | Meaning |
| --- | --- | --- |
| `unit` | `text`, `vector` | `document` or `child`; see [units](#units-documents-and-children) |
| `variants` | `text` | Map of variant name to its options |
| `weight` | text variant | Default query-time weight of the variant |
| `positions` | text variant | `true` to store [positions](formats/lexical.md#positions-bsps) for phrase rescoring; default `false` |
| `wordCounts` | text variant | `true` to keep each document's count of distinct words (positions holding the same alternatives are one word), which [field matching](ranking.md#field-matching) needs; document-unit fields only; default `false` |
| `exact` | text variant | `true` when the variant's tokens keep the searcher's own spelling, for [exact matching](ranking.md#exact-matching); default `false`. A variant name is exact in every field that declares it or in none, and a pair variant takes exactness from its source |
| `pairsOf` | text variant | Makes this a [pair variant](ranking.md#pair-terms) whose tokens the builder derives from the named variant of the same field |
| `commonShare` | pair variant | A token is a common word when it appears in more than this share of a segment's units; greater than 0 and less than 1; default 0.05 |
| `maxCommonWords` | pair variant | The most common words a segment keeps, the most frequent first; an integer from 1 to 4,096; default 256 |
| `bm25` | text variant | This variant's own `k1` (at least 0) and `b` (from 0 to 1), each falling back to the index-wide [`bm25`](#other-top-level-keys) value when left out. A short field such as a title often wants a different `b` than long passages do |
| `fast` | `keyword`, `date`, `number` | `true` to write a fast-value column; required for any field used in request `filters`, `tieBreak`, or recency |
| `indexed` | `keyword` | `true` to write postings under `{field}.kw`, which [`keywordMatch`](ranking.md#keyword-matching) reads. **Planned, not built:** using them to drive a filter's candidates. A filter still needs `fast` |
| `dims` | `vector` | Dimension count of the embeddings; a multiple of 32 |
| `rescoreDims` | `vector` | Leading dimensions kept in the int8 rescore rows; at most `dims`, and `dims` when omitted. Keep the default unless the embedding model is trained so that its leading dimensions carry most of the signal ([Vectors](formats/vectors.md#why-int8-rescore-vectors)) |
| `partitioning` | `vector` | `minRows` (default 50,000), `maxPartitions` (default 768), and `kmeansPasses` (default 2) for the [partition build](formats/vectors.md#partition-build); each may be omitted |
| `similarity` | `vector` | How a request's `vectors` score this field unless the request says otherwise: `weight`, `floor`, and optionally `unknownWordWeight` ([Ranking](ranking.md#similarity-scoring)). None when omitted |
| `predicate` | `permission` | The permission predicate; the stock one is `subset-match` |
| `defaultVisibility` | `permission` | `public` or `none`, for documents with no audiences |
| `attributes` | `permission` | Map of attribute name to `id` (0–15, unique) and `kind` (`exact` or `anyOf`); at most 16 attributes |
| `entryFields` | `permission` | The names of the keyword fields that each [access entry](formats/permissions.md#access-entries) holds. Each name is unique and is not the name of a field of the schema. Without it, a document holds audiences and no entries |

A schema declares at most one `permission` field. An index whose schema declares none has
no document-level security.

## Units: documents and children

`unit` is `document` (one value per document) or `child` (one value per child entry, such
as a passage). A document lists its children in its upsert operation, each with a `key`
unique within the document and an `anchor` for deep linking ([producers](producers.md)).

Child-unit text fields index [child ordinals](formats/README.md#ordinals), so their
impacts are computed per child, with *N* and df counting children. Child-unit vector
fields store one row per child. At query time the collector collapses children to their
documents: a document's score from child-unit fields is its best child's score, optionally
raised by a bounded breadth bonus, and the result reports the best child so a caller can
link straight to it ([ranking](ranking.md#document-and-child-scores)). Collapsing during
collection, rather than truncating a child-ranked list afterward, is what guarantees that
a request for *k* results returns *k* distinct documents.

The breadth bonus has a query-time cost. When its `cap` is greater than 0, a query does no
term or block skipping at all: it reads every posting list it needs whole and scores every
posting, because a child too weak to matter on its own can still raise its document's
bonus ([ranking](ranking.md#why-the-result-is-exact)). Skipping applies only when `cap` is
0, the default.

## Other top-level keys

| Key | Meaning |
| --- | --- |
| `stored` | Names of the values kept in the [document store](formats/document-store.md) for display; they come from each operation's `stored` object and need not be declared fields |
| `bm25` | `k1` (default 1.2) and `b` (default 0.5), folded into impacts at build time; a text variant may override either ([field options](#field-options)). The `b` default normalizes length more lightly than the textbook 0.75, so a long passage that holds the query is not pushed below short fields that merely mention its words |
| `collapse` | `key` (`document`, the unit children fold into), `aggregate` (`max`: a document's child score is its best child's), and `breadthBonus` (`perExtraChild` and `cap`: a multiplier of 1 + min(`cap`, `perExtraChild` × (matching children − 1)) on the best child's score; zeros disable it; a `cap` above 0 loosens pruning, since bounds grow by 1 + `cap`) |
| `tieBreak` | `date` or `number` fields declared `fast: true`, each with `order` `asc` or `desc`, that order documents with equal scores before the final tie-break on document `id` |
| `adjustments.recency` | A score multiplier of max(`floor`, 0.5 ^ (age / `halfLifeDays`)), with age in days from the document's date `field` to the epoch's `createdAt`, applied to documents matching `appliesTo`, a condition (`field` and `anyOf`) on a keyword field |
| `queryDefaults` | Defaults for request parameters: `k` (results per page), `rescoreWindow` (phrase rescore candidates), `rrfK` (the reciprocal rank fusion constant), `vectorScanTarget` (vector rows to scan), `vectorOversample` (8) and `vectorRowsPerDocument` (4) (vector rows to rescore), `vectorBreadthDecay` (0; [Ranking](ranking.md#vector-retrieval)), `phraseWeight`, `phraseMode` (`adjacent` or `proximity`), `phraseEnabled` (`true`), `phraseMaxGap` (4), `phraseInOrderShare` (0.25), `match` (`loose`, `exactFirst`, `exactWordsFirst`, or `exact`; any but `loose` needs an `exact` variant), `lexicalWeight` and `vectorWeight` (1), `depth`, `vectorDepth` (none by default; [Query](query.md#depth)), `fusionMethod` (`rrf`, `minMax`, or `zScore`, default `rrf`; [Ranking](ranking.md#fusion)), `belowFloor` (`drop` or `nearest`, default `drop`), `unknownWord` (none by default; [Ranking](ranking.md#unknown-words)), `synonymsEnabled` (`true`), `fieldMatch` ([Ranking](ranking.md#field-matching)), `minimumShouldMatch` ([Word rules](query.md#word-rules)), `synonymWeight` (0.5), `commonWords` (`score` or `pairs`, default `pairs`), `commonWordsShare` (0.2; see [Ranking](ranking.md#leaving-common-words-to-their-pairs)), and `maxExpansions` (16, the most alternatives one matched term contributes; see [Synonyms](synonyms.md)) |

The scoring rules these keys feed are specified in [ranking](ranking.md).

## Word lists

`wordList` makes each segment list its words in plain text ([word
lists](formats/word-list.md)), which wildcard and typo repair queries read:

| Key | Meaning |
| --- | --- |
| `variants` | The text variants to list, each a variant of some text field and not a pair variant. A variant's list covers every field that has it |
| `scope` | Which documents count: `claims` (the default) or `all` |
| `claims` | With the scope `claims`: the claims that must see a document for its words to count, in the request's claim shape. With the scope `all`, `claims` must be empty |
| `facets` | Keyword fields whose values keep their own counts, so a request filtered on a value is only offered words that documents with that value hold |

**The scope is a security decision.** A word list is made when a segment is built, so it
cannot follow the claims of each request. Wildcards, repair, and suggestions give each
caller the same words, with their document counts:

   * With `claims`, a caller is offered only the words of documents that those claims
     can see. Use the claims that every caller has. A word that only other documents
     hold is then not expanded and not repaired, but a search for the exact word still
     finds it for a caller who can see its document.
   * With `all`, every caller is offered the words of every document. A caller can then
     learn that a word is in the index, and in how many documents, also when the caller
     can see none of them. Use it only when the words of restricted documents are not
     secret.

In both cases the search itself applies the claims of the request, so a result never
includes a document that the caller cannot see.

An index without `wordList` writes no word lists, and wildcards and repair find no words.
Adding or changing `wordList` requires a rebuild.

## Validation

A schema that breaks any of these rules is invalid and is never applied. Requests are
validated against the same limits ([query execution](query.md#request)):

   * Every variant `weight` is finite and greater than 0.
   * A pair variant's `pairsOf` names a variant of the same field that is not itself a
     pair variant, and a pair variant cannot have `positions`, since a pair token carries
     no word order for phrase rescoring to check.
   * `breadthBonus.perExtraChild` and `breadthBonus.cap` are finite and at least 0.
   * Every field named in `tieBreak`, in `adjustments.recency.field`, or in
     `adjustments.recency.appliesTo` is declared `fast: true`. A `tieBreak` field is a
     `date` or `number` field, the recency `field` is a `date` field, and the `appliesTo`
     field is a `keyword` field. Requests apply the same rule to `filters`: every filtered
     field must be `fast: true`.
   * `halfLifeDays` is finite and greater than 0, and `floor` is from 0 to 1.
   * In `queryDefaults`, `k`, `rescoreWindow`, `depth`, `vectorDepth`, `vectorOversample`,
     `vectorRowsPerDocument`, and `vectorBreadthDecay` take the bounds of the request
     values they default ([Request](query.md#request)), `rrfK` and `phraseWeight` are
     finite and at least 0, and `vectorScanTarget` is an integer of at least 1 (a request
     may still ask for 0).

## Which changes require a rebuild

Weights are query-time defaults: the builder never multiplies them into impacts, so a
request can use any weight or boost without a rebuild. Changing `bm25` (index-wide or a
variant's), a field's kind, unit, or variants, or `rescoreDims` changes stored bytes and
requires a rebuild, as does any other build-time parameter listed above.

The schema itself is replaced only by a replace transaction (`Producer::begin_replace`
with the new schema), which replaces every document of the index and which the builder
builds as a new base segment under the new schema. Every other transaction is validated
against the live schema as its operations are written, and its commit record names that
schema by its `schemaHash` (`sha256:` and the hexadecimal SHA-256 digest of the schema's
canonical JSON, in the [JSON Canonicalization Scheme][rfc8785]); a builder rejects
(quarantines) a transaction whose hash differs from the manifest's, which happens when the
schema changed while the transaction was open. Changing a stored default, such as a
variant's `weight` or a `queryDefaults` value, therefore also goes through a replace; to
try a different value without one, send it in the request. Transactions, replaces, and
quarantine are specified in [producers](producers.md).

Operational configuration that is not part of the schema, such as the commit-log refresh
interval and the merge thresholds, lives in the index's settings, which change without a
rebuild ([the builder](builder.md#settings)).

[rfc8785]: https://www.rfc-editor.org/rfc/rfc8785
