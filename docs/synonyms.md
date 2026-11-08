# Synonyms

A synonym set lets a query find documents that use a different word for the same thing: a
searcher who types "gray" also finds "grey", and one who types a name's old spelling also
finds the new one. Quarry expands the query, never the index, so a synonym set changes
without a rebuild, and every epoch names the one set its queries use.

## The idea

People who write synonym lists rarely see their full effect. A term that appears on two
lines often names two different things, such as a country and a state that share a name,
and chaining the lines would make each a synonym of the other's neighbors. A rule written
to replace an old term with a new one would hide every document that still uses the old
term. A long list of alternatives would turn a precise query into a vague one. Quarry's
rules are built so that a careless list does as little harm as possible:

   * **One hop, per line.** A term expands to the alternatives of the rules it appears in,
     and those alternatives are never expanded again. Lines are never merged through a
     shared term.
   * **Additive only.** A query always keeps the tokens the searcher sent. A one-way rule
     adds alternatives; it never removes the term on its left.
   * **Weighted below the searcher's words.** An alternative's contribution is scaled by
     the request's synonym weight, and never exceeds what the term it stands for would
     score, so a document matching only an alternative ranks below one matching what was
     typed.
   * **Capped.** One matched term contributes at most `maxExpansions` alternatives, in
     rule order.
   * **Linted, never refused.** Problems in a list are reported as warnings, so a list
     written by people who cannot fix it today still loads.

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

Terms can be phrases. A phrase on the left matches that sequence of query tokens; a phrase
on the right adds each of its tokens.

## Compiling a set

Quarry does no text analysis: producers send tokens for each field variant, and queries
send tokens for each variant they search ([Schema](schema.md)). A synonym set therefore
has to be in tokens too, analyzed the same way for each variant. The library compiles
rules with the producer's own analysis:

```rust
let rules = parse_solr_synonyms(&text)?;
let warnings = lint_synonym_rules(&rules);
let set = compile_synonym_set(&rules, &[ ("exact", analyze_exact), ("stem", analyze_stemmed) ])?;
let hash = producer.write_synonyms("articles", set).await?;
```

`compile_synonym_set` analyzes every term once per variant. An analysis returns tokens by
position, as [token lists](producers.md#token-positions) do: a position is one token or
several alternative forms of one word, and the set keeps every form. Terms that analyze to
the same tokens collapse, so `box, boxes` adds nothing to a stemmed variant, and an
alternative equal to its own term is dropped. For each distinct token sequence, the set
stores the union, in rule order, of the alternatives of every rule the sequence appears
in. A variant with no entries is left out, and queries on it gain nothing.

The compiled set is JSON:

```json
{
   "formatVersion": 1,
   "variants": {
      "exact": [
         { "from": [ "gray" ], "to": [ [ "grey" ] ] },
         { "from": [ "grey" ], "to": [ [ "gray" ] ] }
      ],
      "stem": [
         { "from": [ [ "boxes", "box" ] ], "to": [ [ [ "crates", "crate" ] ] ] }
      ]
   }
}
```

A word in `from` or `to` is a string, or an array of its forms. A query finds an entry
through any one form of each of its words, and the forms of one word in an alternative
score as one word ([Scoring](#scoring)).

### Warnings

`lint_synonym_rules` reports, with each rule's line number:

| Code | Meaning |
| --- | --- |
| `sharedTerm` | A term appears in more than one rule. Each rule expands it, which is right for spelling variants and wrong for two things that share a name |
| `replacingRule` | A one-way rule's left term is not on its right. Other engines would replace the term; Quarry keeps it and adds the alternatives |
| `singleTerm` | A rule names fewer than two distinct terms, which is usually a missing separator |
| `duplicateTerm` | An equivalent rule repeats a term |
| `emptyTerm` | A rule has an empty term |
| `largeRule` | A rule has more than 20 terms; a query uses only the first `maxExpansions` alternatives |

## Configuring an index

A producer stores a compiled set with `Producer::write_synonyms(index, set)`, which
writes it to `changes/{index}/synonyms/{sha256}.json` in the durable tier, beside the
index's transactions, commits a transaction that selects it, and returns the hash. The
name is the lowercase hexadecimal SHA-256 digest of the set's canonical JSON bytes, the
hash being `sha256:` followed by that digest, so writing the same set again names the
same object with the same bytes. Like every producer write, it lands under `changes/`;
producers never write the index tree. The set takes effect when a transaction selects it:

   * `Transaction::set_synonyms(Some(hash))` selects a stored set, and
     `set_synonyms(None)` stops using one; the commit record carries the choice as
     `synonyms` ([Producers](producers.md)).
   * A replace selects a set the same way; a replace that selects nothing keeps the
     current set.
   * Every other epoch keeps its parent's set: an epoch whose transactions neither set
     nor clear the selection carries the parent's `synonyms` hash, and the set's entry in
     its `objects` table, forward unchanged.

A synonym change follows the same order and validation as a settings change
([Settings order](builder.md#settings-order)): it applies from the epoch that applies the
transaction, and a transaction whose set does not exist or does not parse is rejected
whole, its settings and operations included. The builder looks for the set in the index
tree first, where an earlier epoch may already hold it, and then under `changes/`. The
first epoch that names a set copies it to `indexes/{index}/synonyms/{sha256}.json` on the
durable tier, then to the serving tier with the epoch's other new objects, before it
commits; the manifest records the set's hash as `synonyms` and lists the index tree's
copy in its `objects`.

Each copy has its own lifetime. The index tree's copy is a builder object like any other:
once no retained epoch names it and it is older than `orphanSeconds`, garbage collection
deletes it ([data objects](garbage-collection.md#step-3-data-objects)). The producer's
copy under `changes/` lives as long as the transactions that may still name it: the
collector deletes it once it is older than `changeRetentionDays` and no commit record
still stored names it
([commit records](garbage-collection.md#step-5-commit-records-and-their-parts)). A
producer that selects a set again after that writes it again with `write_synonyms`,
which stores the same bytes under the same name.

## Query-time expansion

When a request's `synonyms.enabled` is true (the default) and its epoch has a set, the
worker loads the set once, in round 1 alongside the segments, caches it by hash, and
expands each variant's tokens:

```text
for each variant v the request sends tokens for, with entries in the set:
   scan tokens[v] from the left; at each position, take the longest sequence with an entry
   the entry contributes its first maxExpansions alternatives that add a token not sent
   each token of those alternatives that the request does not already send for v, and that
      no earlier match added, becomes a synonym term standing for the matched sequence
   the scan resumes after the matched sequence
```

Synonym terms join the plan as terms of their variant ([Ranking](ranking.md#the-plan)).
They take part in lexical retrieval, skipping, and fusion like any other term, but not in
pair terms or the exact-match test, which use only the tokens the request sent.

A one-word synonym of one query word, with all its forms, also joins that word in
[phrase rescoring](ranking.md#phrase-rescore) as one of its alternatives, so a passage
that says the synonym next to the query's other words earns the phrase bonus. An
alternative of several words stays out of phrase rescoring, since it has no one position
to join.

### Scoring

A synonym term's weight is its field variant's weight times

```text
synonymWeight × min(1, Σ idf(origin) / Σ idf(alternative))
```

where *origin* is the matched sequence, *alternative* the sequence the term belongs to,
and idf(*t*) = ln(1 + (*N* − df(*t*) + 0.5) / (df(*t*) + 0.5)), with df summed over the
epoch's segments and *N* the epoch's unit count for the field. A word with several forms
counts its rarest form, since that is the most a unit can earn from it. The ratio stops a
rare alternative from outscoring a common word the searcher typed; an alternative more
common than its origin keeps its own lower IDF. A document holding both a term and its
alternative gains from both, unlike [alternatives the request
sends](ranking.md#words-with-alternatives): a synonym is a different word with its own
evidence, and a form of a word isn't. For the same reason, the forms of one word in an
alternative score as that word does when a request sends it: a unit earns only its best
form.

`synonymWeight` and `maxExpansions` come from the schema's `queryDefaults` (0.5 and 16),
and a request can override the weight ([Query execution](query.md#request)). Synonyms are
off when the weight is 0, in `exact` match mode, and in the exact list of `exactFirst`
mode ([Ranking](ranking.md#exact-matching)).
