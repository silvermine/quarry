# Synonyms

A synonym set lets a query find documents that use a different word for the same thing. A
searcher who types "gray" also finds "grey". A searcher who types the old spelling of a
name also finds the new spelling. Quarry expands the query, never the index. A synonym set
therefore changes without a rebuild, and every epoch names the one set that its queries
use.

## The idea

People who write synonym lists rarely see the full effect of the lists. A term that
appears on two lines frequently names two different things, such as a country and a state
that have the same name. If the lines were chained, each thing would become a synonym of
the other's neighbors. A rule written to replace an old term with a new term would hide
every document that still uses the old term. A long list of alternatives would make a
precise query vague. Quarry's rules are made so that a careless list does as little harm
as possible:

   * **One hop, per line.** A term expands to the alternatives of the rules in which it
     appears. Those alternatives are never expanded again. Lines are never merged through
     a shared term.
   * **Additive only.** A query always keeps the tokens that the searcher sent. A one-way
     rule adds alternatives; it never removes the term on its left.
   * **Weighted below the searcher's words.** The request's synonym weight scales the
     contribution of an alternative. The contribution is never more than the score of the
     term that the alternative stands for. A document that matches only an alternative
     therefore ranks below a document that matches the typed word.
   * **Capped.** One matched term contributes at most `maxExpansions` alternatives, in
     rule order.
   * **Linted, never refused.** Problems in a list are reported as warnings. A list
     written by people who cannot correct it today therefore still loads.

## Rules

Quarry reads rules in the Solr synonym format, one rule per line:

```text
# Comments and blank lines are skipped.
gray, grey
colour, color
old name => old name, new name
a\, b, c
```

   * `a, b, c` makes the terms **equivalent**: each is an alternative for the others.
   * `a, b => c, d` is **one-way**: c and d become alternatives for a and b, never the
     reverse. Unlike Solr, the left side still matches itself, whether or not it is listed
     on the right.
   * A backslash escapes a comma that belongs to a term.

Terms can be phrases. A phrase on the left matches that sequence of query tokens. A phrase
on the right adds each of its tokens.

## Compiling a set

Quarry does no text analysis: producers send tokens for each field variant, and queries
send tokens for each variant that they search ([Schema](schema.md)). A synonym set must
therefore also be in tokens, analyzed the same way for each variant. The library compiles
rules with the producer's own analysis:

```rust
let rules = parse_solr_synonyms(&text)?;
let warnings = lint_synonym_rules(&rules);
let set = compile_synonym_set(&rules, &[ ("exact", analyze_exact), ("loose", analyze_stemmed) ])?;
let hash = producer.write_synonyms("articles", set).await?;
```

`compile_synonym_set` analyzes every term once per variant. An analysis returns tokens by
position, as [token lists](producers.md#token-positions) do: a position is one token or
several alternative forms of one word, and the set keeps every form. A rule term is a
sequence of words, so the set drops the [empty positions](producers.md#empty-positions)
that an analysis returns. Terms that analyze to the same tokens become one term, so
`box, boxes` adds nothing to a stemmed variant. An alternative equal to its own term is
dropped. For each distinct token sequence, the set stores the union, in rule order, of the
alternatives of every rule in which the sequence appears. A variant with no entries is
omitted, and queries on that variant get nothing from the set.

The compiled set is JSON:

```json
{
   "formatVersion": 1,
   "variants": {
      "exact": [
         { "from": [ "gray" ], "to": [ [ "grey" ] ] },
         { "from": [ "grey" ], "to": [ [ "gray" ] ] }
      ],
      "loose": [
         { "from": [ [ "boxes", "box" ] ], "to": [ [ [ "crates", "crate" ] ] ] }
      ]
   }
}
```

A word in `from` or `to` is a string, or an array of its forms, never `null`. A query
finds an entry through any one form of each of the entry's words. The forms of one word in
an alternative score as one word ([Scoring](#scoring)).

### Warnings

`lint_synonym_rules` reports, with each rule's line number:

| Code | Meaning |
| --- | --- |
| `sharedTerm` | A term appears in more than one rule. Each rule expands it. This is correct for spelling variants and incorrect for two things that have the same name |
| `replacingRule` | A one-way rule's left term is not on its right. Other engines would replace the term; Quarry keeps it and adds the alternatives |
| `singleTerm` | A rule names fewer than two distinct terms. The usual cause is a missing separator |
| `duplicateTerm` | An equivalent rule repeats a term |
| `emptyTerm` | A rule has an empty term |
| `largeRule` | A rule has more than 20 terms; a query uses only the first `maxExpansions` alternatives |

## Configuring an index

A producer stores a compiled set with `Producer::write_synonyms(index, set)`. The call
writes the set to `changes/{indexId}/synonyms/{sha256}.json` in the durable tier, beside
the index's transactions, commits a transaction that selects the set, and returns the
hash. The name is the lowercase hexadecimal SHA-256 digest of the set's canonical JSON
bytes.
The hash is `sha256:` followed by that digest. A second write of the same set therefore
names the same object with the same bytes. Like every producer write, the set goes under
`changes/`; producers never write the index tree. The set takes effect when a transaction
selects it:

   * `Transaction::set_synonyms(Some(hash))` selects a stored set, and
     `set_synonyms(None)` stops the use of a set. The commit record carries the choice as
     `synonyms` ([Producers](producers.md)).
   * A replace selects a set the same way. A replace that selects nothing keeps the
     current set.
   * Every other epoch keeps the set of its parent. An epoch whose transactions neither
     set nor clear the selection carries forward, unchanged, the parent's `synonyms` hash
     and the set's entry in its `objects` table.

A synonym change follows the same order and validation as a settings change
([Settings order](builder.md#settings-order)). It applies from the epoch that applies the
transaction. A transaction whose set does not exist or does not parse is rejected whole,
with its settings and operations.

The builder looks for the set in the index tree first, where an earlier epoch can already
hold it, and then under `changes/`. Before it commits, the first epoch that names a set
copies the set to `indexes/{indexId}/synonyms/{sha256}.json` on the durable tier, and then
to the serving tier with the epoch's other new objects. The manifest records the set's
hash as `synonyms` and lists the index tree's copy in its `objects`.

Each copy has its own lifetime. The index tree's copy is a builder object like any other.
When no retained epoch names it and it is older than `orphanSeconds`, garbage collection
deletes it ([data objects](garbage-collection.md#step-3-data-objects)). The producer's
copy under `changes/` lives as long as the transactions that can still name it. Garbage
collection deletes it when it is older than `changeRetentionDays` and no commit record
still stored names it
([commit records](garbage-collection.md#step-5-commit-records-and-their-parts)). A
producer that selects a set again after that writes it again with `write_synonyms`, which
stores the same bytes under the same name.

## Query-time expansion

When a request's `synonyms.enabled` is true (the default) and its epoch has a set, the
worker loads the set once, in round 1 together with the segments. It caches the set by
hash, and expands the tokens of each variant:

```text
for each variant v the request sends tokens for, with entries in the set:
   scan tokens[v] from the left; at each position, take the longest sequence with an entry;
      a sequence never includes an empty position, so a rule never matches across one
   the entry contributes its first maxExpansions alternatives that add a token not sent
   each token of those alternatives that the request does not already send for v, and that
      no earlier match added, becomes a synonym term standing for the matched sequence
   the scan resumes after the matched sequence
```

Synonym terms join the plan as terms of their variant ([Ranking](ranking.md#the-plan)).
They take part in lexical retrieval, skipping, and fusion like any other term. They do not
take part in pair terms or the exact-match test, which use only the tokens that the
request sent.

A one-word synonym of one query word, with all its forms, also joins that word in
[phrase rescoring](ranking.md#phrase-rescore) as one of its alternatives. A passage that
has the synonym adjacent to the query's other words therefore gets the phrase bonus. An
alternative of several words is not used in phrase rescoring, because it has no single
position to join.

### Scoring

The weight of a synonym term is the weight of its field variant times

```text
synonymWeight × min(1, Σ idf(origin) / Σ idf(alternative))
```

where *origin* is the matched sequence, *alternative* is the sequence that the term
belongs to, and idf(*t*) = ln(1 + (*N* − df(*t*) + 0.5) / (df(*t*) + 0.5)). In idf, df is
summed over the epoch's segments, and *N* is the epoch's unit count for the field. A word
with several forms counts its rarest form, because that is the most that a unit can earn
from the word.

The ratio prevents a rare alternative from scoring more than a common word that the
searcher typed. An alternative that is more common than its origin keeps its own lower
IDF. A document that holds both a term and its alternative gains from both. This is
different from [alternatives the request sends](ranking.md#words-with-alternatives): a
synonym is a different word with its own evidence, and a form of a word is not. For the
same reason, the forms of one word in an alternative score as that word does when a
request sends it: a unit earns only its best form.

`synonymWeight` and `maxExpansions` come from the schema's `queryDefaults` (0.5 and 16),
and a request can override the weight ([Query execution](query.md#request)). Synonyms are
off when the weight is 0, in `exact` match mode, and in the exact list of the
`exactFirst` and `exactWordsFirst` modes ([Ranking](ranking.md#exact-matching)).
