# Ranking

Ranking turns a query into an ordered list of documents. Quarry ranks in two independent
lists, one by keywords and one by meaning, merges them by rank, and then applies a few
explicit adjustments. This document specifies each step: lexical retrieval with exact
skipping and pair terms, vector retrieval, the collector that turns matches into
eligible documents, scoring, fusion, phrase rescoring, recency, final ordering, pins, and
paging. It ends with the exactness requirement every implementation must meet and how to
test it.

[Query execution](query.md) specifies the request, the response, the reader protocol, and
the rounds in which the reads described here happen. The formats are in
[Lexical formats](formats/lexical.md), [Vector formats](formats/vectors.md),
[Permissions](formats/permissions.md), [Tombstones](formats/tombstones.md),
[Fast values](formats/fast-values.md), and [Document store](formats/document-store.md).

## The intuitions

**Keyword scoring** follows three ideas any librarian knows. Rare words identify a
document better than common ones. A document that mentions a word several times is more
about it than one that mentions it once, but ten mentions are not ten times better than
one. And a long document should not win just because it contains everything. The standard
formula that captures all three is BM25 (Best Match 25). Quarry computes each word's whole
BM25 contribution to each document once, at build time, and stores it as one byte next to
the posting: the **impact**. At query time there is no scoring arithmetic beyond adding up
impacts, multiplied by per-field weights.

**Skipping** makes that addition cheap on remote storage. Each term's dictionary entry
records the largest impact the term ever has, and long posting lists record the largest
impact in each block of 128 postings. Once the engine has found enough good documents, it
knows the score a new document would need to make the results. Any block whose best
possible contribution cannot get a document there is never fetched. On remote storage a
skipped block is a skipped network read, not just saved processor time. The skipping is
exact: it never changes the result.

**Pair terms** rescue phrases made of common words. BM25 gives such a phrase almost no
weight, because each of its words appears almost everywhere. Two common words side by
side, though, are rare, so the builder can index chosen pairs of neighboring words as
terms of their own, which BM25 then weighs like any rare word.

**Meaning scoring** is geometric. Each text chunk has an embedding vector, and the query
has one too; the engine finds chunks whose vectors point in nearly the same direction as
the query's. It does so in two stages. First, a cheap comparison of 1-bit signatures over
the vector neighborhoods (partitions) nearest the query nominates candidates. Then a more
faithful int8 copy of each candidate's vector scores it precisely. The first stage only
nominates; the second stage orders.

**Fusion** merges the two lists by rank rather than by score, because a BM25 total and a
vector similarity are not comparable numbers. Being first on either list is worth a fixed
amount, second a little less, and so on: reciprocal rank fusion (RRF). It needs no
calibration between the two scores and no tuning per index.

**Documents, not chunks.** Long documents are indexed as children (passages), and both
keyword and vector matches often land on children. The **collector** folds children into
their parent documents as it collects, keeping the best child for deep-linking, so a
request for 10 results always gets 10 distinct documents. It also drops every document the
caller may not see, using the exact permission predicate, before the document can take a
place in the results.

**Adjustments** come last and are explicit: a bonus for documents where the query's words
appear together, as a phrase or close to one another, an optional bounded decay for old
content of chosen types, and curated pins at fixed ranks.

## Definitions

| Term | Meaning |
| --- | --- |
| Depth | The request's `depth`: by default max(100, `from` + `k`), within the bounds of [Request](query.md#request). Each retrieval list keeps its best `depth` documents, except a vector list that `vectorDepth` lowers ([Query](query.md#depth)) |
| Unit | What a field indexes: a document (document-unit field) or a child (child-unit field), per the schema's `unit` |
| Term | One posting list being read: one (segment, field variant, token). The same token in two segments is two terms, because each segment has its own dictionary, postings, and `impactScale` |
| Weight | For field variant `f.v`: `boosts[f.v]` if the request gives one, otherwise the schema's weight for that variant |
| Contribution | A posting's score: (weight × impact) / impactScale in `f64`, where impactScale is that of the posting's segment |
| Eligible | Not tombstoned, passes every filter, and visible to the caller's claims |
| θ (theta) | The skipping threshold: the depth-th best score among eligible documents found so far, after collapse to documents; 0 if fewer than `depth` qualify |
| Safely below | A bound *b* is safely below θ when *b* × (1 + 2⁻⁴⁰) < θ. Every prune comparison uses this test |

Every contribution is positive: impacts are at least 1, every weight and boost is finite
and greater than 0 (schemas and requests that say otherwise are rejected), and every
`impactScale` is positive. Only text fields' postings are scored; the engine's own posting
space (`{field}.kw`) stores impact 1 and is never scored
([Impacts](formats/lexical.md#impacts)). A document's score therefore only grows as more
of its postings are applied, and a partial score is always a lower bound on the final
score. That is what makes the bounds below sound.

### Arithmetic

All scoring arithmetic is IEEE 754 binary64 (`f64`) with the default rounding (round to
nearest, ties to even). A contribution is computed as the product weight × impact, then
divided by impactScale. Every other value in this document (bounds, child and document
scores, the breadth-bonus multiplier, similarities, fused scores, phrase bonuses, and
recency factors) is also computed in `f64`, in the order its formula is written.

Floating-point addition is not associative, so the order of a sum matters. A document's
(or child's) score is the sum of its contributions in **plan order**, the order of terms
in [the plan](#the-plan), never in the order reads complete. Two facts follow:

   * Skipping and exhaustive evaluation produce bit-identical scores, so ties break the
     same way.
   * Rounding is monotonic, and every contribution is positive, so a sum in plan order of
     some of a unit's contributions never exceeds the sum of all of them. Partial scores
     stay lower bounds after rounding.

Bounds are different: a bound is a sum of maxima taken in a different order from any
score, so after rounding it could land a few units in the last place below the score it
bounds. The margin in "safely below" absorbs that. A unit lives in one segment and
matches only that segment's terms, so its score, and every bound that can prune it, sums
terms of that one segment ([The plan](#the-plan)); the error budget is therefore counted
per segment. Write *u* = 2⁻⁵³ for the largest relative error of one rounded `f64`
operation, and *n* for the number of the segment's terms in the plan. The value of any one
term passes through at most these roundings on its way into a score or a bound:

| Operation | Roundings |
| --- | --- |
| A contribution, or a term's or block's bound: the product weight × impact, then the division by impactScale | 2 |
| A child-unit bound's factor: the sum 1 + cap, then the product with it | 2 more |
| The breadth multiplier on a child's score: perExtraChild × (n(*d*) − 1), the sum with 1, then the product with it | 3 more |
| The additions of one score or one bound, at most *n* − 1 in all | *n* − 1 more |
| A candidate's partial score taken times 1 + cap in its bound: the sum, then the product | 2 more |

So a computed score is at most its exact value times (1 + *u*)ⁿ⁺⁶, and a computed bound
at least its exact value times (1 − *u*)ⁿ⁺⁶. The exact bound is at least the exact
score, so a computed score exceeds its computed bound by a factor of at most about 1 +
2(*n* + 6)*u*, and the product *b* × (1 + 2⁻⁴⁰) in the test rounds once more, adding
*u*. For *n* = 4,000 the total is 8,013 × 2⁻⁵³, about 0.978 × 2⁻⁴⁰, inside the margin of
2⁻⁴⁰. A segment with more than 4,000 terms in the plan is therefore scored exhaustively,
while the query's other segments still skip ([Rounds 1 and 2](#rounds-1-and-2)).

## Document and child scores

A text field's postings carry document ordinals for a document-unit field, and child
ordinals for a child-unit field. A child's document comes from the segment's child map, by
binary search over `firstChild` ([Conventions](formats/README.md)).

```text
child score     c(x) = Σ contributions of child-unit fields' postings for child x
document score  s(d) = Σ contributions of document-unit fields' postings for d
                       + max over d's children x of c(x) × (1 + min(cap, perExtraChild × (n(d) − 1)))
                       where n(d) = the number of distinct children of d with c(x) > 0
```

Each Σ is taken in plan order ([Arithmetic](#arithmetic)). `cap` and `perExtraChild` are
the schema's `collapse.breadthBonus` ([Schema](schema.md)). With both at 0, the default, a
document's child-level score is simply its best child's score: the best child speaks for
the parent, the robust choice for passage retrieval. A positive bonus rewards a document
for matching in several children, but only up to `cap`, never as an unbounded sum, which
would let long documents win by volume. A document with no matching child has only its
document-unit score.

The bonus loosens pruning: with `cap` greater than 0, a child-unit term's bound grows by
1 + `cap`, so fewer blocks and terms fall safely below θ, and documents that survive with
unread child blocks have them read before the final order (see
[why the result is exact](#why-the-result-is-exact)).

A document's **lexical best child** is the child *x* with the largest c(*x*), ties to the
lower child ordinal, whenever any of its children has c(*x*) > 0. A document none of whose
children matched has no lexical best child.

## Lexical retrieval

### The idea: MaxScore with block-max pruning

Picture the terms of a query sorted by how much each could possibly add to a document's
score, smallest first. Add up those upper bounds from the bottom. At some point the
running total stops being enough to reach θ, the score of the depth-th best document so
far. The terms below that point are **non-essential**: a document that matches only
non-essential terms cannot reach θ, so the engine never needs to find new documents in
them. It reads them only to finish the scores of documents it has already found. The terms
above that point are **essential**: a new contender must match at least one of them.

Inside an essential term's long posting list, each block of 128 postings has its own
maximum impact. A block whose maximum, plus the most every other term could add, still
falls short of θ can hold no posting that matters, so it is never fetched.

A document lives in one segment, so only that segment's terms can add to its score. The
engine therefore sorts and sums the bounds of each segment's terms separately, and
compares them all with one θ for the whole query, since every segment's documents compete
for the same `depth` places.

This is the MaxScore algorithm with block-max pruning, applied per segment and per
fetchable block. Because every pruned read is provably irrelevant, the result is the same
as reading everything. Skipping applies to every segment with at most 4,000 terms in the
plan; a segment with more has every posting of its terms read and scored.

### The plan

The plan lists the query's terms in **plan order**, which fixes the summation order of
every score:

   1. Fields in the order of the request's `fields`; when `fields` is omitted, every
      `text` field of the schema, in UTF-8 byte order of field name.
   2. Within a field, its variants that have tokens in the request, in UTF-8 byte order of
      variant name, then its [pair variants](#pair-terms) whose source variant has tokens
      in the request, in the same order.
   3. Within a variant, its distinct tokens in order of first occurrence in `tokens[v]`.
   4. Within a token, the epoch's segments in ascending `ordBase`.
   5. A pair variant swaps steps 3 and 4, because its tokens differ by segment: the
      epoch's segments in ascending `ordBase`, and within a segment, that segment's pair
      tokens for the query, in the order [below](#pair-terms).

```text
plan     for each (field f, variant v, distinct token t, segment g) in plan order:
            key = termKey(f.v, t);  weight = boosts[f.v] ?? schema weight of f.v
         (for a pair variant v, t ranges over segment g's pair tokens for the query)
         look key up in g's dictionary; a key absent from the dictionary is no term
bounds   ub(term) = (weight × maxImpact) / impactScale of the term's segment
         for each segment g: sort g's terms by ub ascending (ties in plan order);
            P_g[i] = ub[0] + … + ub[i] over g's sorted terms
```

The sort by `ub` decides only which terms are essential; scores are still summed in plan
order. Each segment's terms are sorted and summed apart from every other segment's: a
unit of segment g has postings only in g's terms, so another segment's copy of the same
token can never add to it, and leaving it out of g's bounds keeps them upper bounds.

`termKey` is defined in [Conventions](formats/README.md), and the dictionary and
posting list layouts are in [Lexical formats](formats/lexical.md). A list of
up to 32 KiB is read whole. A longer list is blocked, and its head, 8 + 16 × B bytes for B
blocks (the dictionary entry's head length), holds the skip table: each block's last
ordinal, offset, position group offset, maximum impact, and count.

### Words with alternatives

A position in a request can hold alternatives for one word, the same way a position in a
[document](producers.md#token-positions) can. Alternatives are often nested, such as a
word and its stem, so a document that holds one tends to hold the others, at the same
position.
Adding their scores would count one word several times, and one word with many forms could
outweigh a second word of the query.

```text
word(d)         in one segment and field variant: the largest contribution among the word's
                   alternatives that unit d holds
score(d)        the sum of its terms' contributions, with each word's alternatives adding
                   only word(d)
```

   * **The rarest form leads.** An alternative's impact includes its own IDF, so a
     document holding the rare surface form scores above one holding only the common
     stem. A document that holds the form several times keeps that form's term frequency,
     but term frequency doesn't add across different forms.
   * **Words that share a token join.** Two query words with an alternative in common
     count as one group, so the shared token isn't counted twice and the order of the
     words doesn't change the score.
   * **Only within a variant.** Different fields and different variants still add, so a
     match in an `exact` variant still adds to a match in a stemmed one.
   * **Bounds stay upper bounds.** The skipping rules below still sum each term's bound,
     and a word's largest contribution can't exceed that sum, so
     [exactness](#why-the-result-is-exact) holds. Words with many alternatives prune less
     than they could.
   * **Pair terms from two words** with alternatives are alternatives of each other in the
     same way.

### Pair terms

BM25 weighs a word by its rarity, so a phrase made entirely of common words, such as a
familiar saying, gets almost no weight: every one of its words appears in a large share of
the corpus. A passage that quotes such a phrase can then rank far outside the
[rescore window](#phrase-rescore), and no phrase rescore can reach a document it never
examines. Two common words side by side, however, are far rarer than either word alone.
Pair terms index such pairs as terms of their own, so lexical retrieval itself finds the
passage.

A text field's pair variant names a source variant of the same field in `pairsOf`
([Schema](schema.md)). The builder derives the pair variant's tokens from the source
variant's; producers never send them ([Producers](producers.md#validation)).

```text
common words   for each segment and pair variant: the source variant's tokens found in more
                  than commonShare of the segment's units (documents for a document-unit
                  field, children for a child-unit field); the maxCommonWords most frequent
                  of them, ties to the token that sorts first; recorded in the segment
                  entry's pairWords
pair(a, b)     the token that sorts first by UTF-16 code units, then U+0000, then the other;
                  so pair(a, b) = pair(b, a)
indexed        in each value or child, for each adjacent pair of source positions, for each
                  combination (tᵢ, tᵢ₊₁) of their alternatives with tᵢ ≠ tᵢ₊₁ and at least one
                  of them common: pair(tᵢ, tᵢ₊₁), once per position pair, and all at one position
queried        for each segment g, with g's own common words: the distinct query words of the
                  source variant, u₀ … uₙ₋₁ in order of first occurrence; for each i < j, in that
                  order, for each combination of their alternatives that has two distinct
                  tokens with at least one common: pair(uᵢ, uⱼ), once
               when n > 8, only the pairs with j − i ≤ 3
```

   * **Scored like any term.** A pair variant stores no positions, and its postings carry
     impacts computed by BM25 from its own df, tf, and lengths, where a unit's length is
     its number of pair positions ([Impacts](formats/lexical.md#impacts)). Its weight is
     the variant's schema weight or the request's boost. Pair terms join the plan, the
     bounds, and the skipping rules exactly like other terms, so the exactness argument
     below covers them unchanged.
   * **Only pairs with a common word.** A pair of two rare words needs no help, since each
     word already carries its own weight, and leaving such pairs out keeps the pair
     variant small. A token repeated next to itself forms no pair.
   * **Any order matches.** A pair token ignores the order of its two words, and a query
     pairs every two of its tokens, not just neighbors, so a document holding a phrase
     matches whatever order the searcher types its words in. Searchers often misremember
     the order of a phrase's words, and this keeps pair terms working when they do. A long
     query pairs only nearby tokens, so its pair count grows linearly with its length
     rather than with its square.
   * **Each segment has its own common words.** Which words are common depends on the
     documents, so each base segment, from a rebuild or a merge, derives its list from its
     own documents. A delta reuses the list of the epoch's first base segment, so its pair
     terms line up with the base's; a delta whose base has no list for a pair variant
     indexes no pair terms for it. Every segment entry records the list it was built with,
     and a query forms each segment's pair tokens from that segment's own list, because
     segments built at different times can hold different lists. The plan therefore lists
     pair terms per segment, as [the plan](#the-plan) specifies.

### Leaving common words to their pairs

A common word's posting list is among the longest in its segment, and it says the least
about which documents matter: a query for a saying spends most of its decoding on the
saying's most common words, though what ranks the passage is how those words sit
together. When the query's pair terms already cover such a word, the request may leave the
word to them.

```text
covered        in segment g, for a pair variant whose source variant has at least two
                  distinct query words: g's common words for that variant
left out       in pairs mode, a planned term of the source variant whose token is covered in
                  g and whose df, summed over the epoch's segments, is more than
                  commonWordsShare × the epoch's units
```

   * **On by default.** `commonWords` is `pairs` unless the request or the schema's
     `queryDefaults` says `score`; in `score` mode every term is planned as above.
   * **Only the most common.** A covered word whose df is at most `commonWordsShare` of
     the epoch's units keeps its own term, since its list is short enough to pay for
     itself. At a share of 0, every covered word is left out.
   * **The same choice in every segment.** The share is tested against epoch-wide
     counts, as [synonym weights](synonyms.md#scoring) are, so a document scores the same
     whichever segment holds it. Because the share is of every unit in the epoch, an
     index that mixes languages needs a lower one: a word common in one language is a
     small share of the whole.
   * **Only when a pair covers it.** A query with a single distinct token forms no pairs,
     so a lone common word is always planned.
   * **Exact matching keeps every word.** The [exact test](#exact-matching) needs each
     typed token's own postings, so its request always scores common words.
   * **Still exact.** Leaving a term out changes the query, not the algorithm: the plan
     holds fewer terms, and the bounds and skipping rules below apply to the plan as it
     is.

### Rounds 1 and 2

```text
bounds      ub(t) = (weight × maxImpact) / impactScale, times 1 + cap for a child-unit term
               when the breadth-bonus cap is greater than 0; a block's bound scales the same way
            P_g[i] as in the plan, over segment g's terms only
exhaustive  for each segment with more than 4,000 terms in the plan:
               round 1 reads every one of its posting lists whole, whatever its length;
               round 2 reads none of its postings; every one of its postings is scored,
               and none of its terms, blocks, or candidates is skipped or dropped below
round 1     read in full every posting list of at most 32 KiB; read only the head of longer lists
            read each segment's visibility data (the permission groups the claims name, found
               through the permission index; filter columns, tombstones; the index and the
               child map come from the segment metadata read in C3) if it is not cached
            accumulate the full lists into document scores
            θ = the depth-th best score among documents that pass tombstones, filters, and
               permissions, after collapse; 0 if fewer qualify
round 2     for each segment g not scored exhaustively:
               if every essential term of g (P_g[i] not safely below θ) was read in
                  full in round 1: g's non-essential terms (P_g[i] safely below θ)
                  fetch only blocks that hold a posting of a current candidate
                  document of g, and apply them to existing candidates only
               otherwise treat every term of g as essential
               g's essential terms still unread: fetch each block unless its bound,
                  (weight × block maxImpact) / impactScale + Σ ub of g's other terms,
                  is safely below θ
            accumulate; recompute θ
round 2B    only with a breadth-bonus cap greater than 0: for every candidate whose bound is
               not safely below θ, fetch the child-unit blocks covering its children that
               were not fetched; accumulate; recompute θ
final       drop any candidate whose bound is safely below θ, where its bound is its score +
               Σ ub of its segment's terms not yet applied to it, with its score taken
               times 1 + cap when a child-unit term is among them
```

A block "holds a posting of" a candidate when the candidate's ordinal (or one of its
children's ordinals, for a child-unit field) falls in the block's ordinal range: after the
previous block's last ordinal, up to and including this block's last ordinal. The skip
table gives those ranges without fetching the blocks. The blocks a round fetches from one
list are coalesced into as few ranged reads as their offsets allow.

Where a list is read changes reads, never scores. A list already cached whole is used
whole in round 1, whatever its length, so a warm query does no pruning work for it. When
round 2 needs at least half of a list's blocks, it reads the list whole instead: one read
costs about the same, and caching the whole list lets later queries use it whole. Any
block of a cached whole list is served from it without a read.

When round 1 leaves θ at 0 (every query term is common, or few documents qualify), round 2
reads everything round 1 did not. A deployment may add a round that reads the
highest-bound terms first to raise θ before the rest, trading one more round of latency
for fewer bytes; the extra round must follow the same rules, so it changes reads, never
results.

### Why the result is exact

These rules keep lexical retrieval exactly equal to scoring every posting:

   * **Scores are positive sums in a fixed order.** Every contribution is positive, and
     every score is summed in plan order ([Arithmetic](#arithmetic)). So a skipped or
     not-yet-read posting can only lower a score, never raise it; a partial score is a
     lower bound on the final score even after rounding; and a fully scored document gets
     the same bits as in an exhaustive evaluation.
   * **θ is a safe threshold.** θ only rises as postings accumulate, because scores only
     grow. It counts only documents that can actually be returned (not tombstoned, passing
     filters and permissions, collapsed to documents), so `depth` real results score at
     least θ, and a document whose final score is below θ can never be in the result
     depth. If θ counted ineligible documents, it could rise above the true depth-th
     eligible score and prune results.
   * **Bounds stay within a segment.** Every posting of a unit is in a term of the unit's
     own segment, so a bound that sums only that segment's terms still bounds everything
     the unit can score. θ is one threshold across segments, and comparing a segment's
     bounds with it is sound for the same reason it is within one segment: θ is a score
     that `depth` eligible documents already reach.
   * **Every comparison has the margin.** A bound is a sum taken in a different order from
     the score it bounds, so rounding could put it slightly below that score. Every prune
     decision (non-essential terms, pruned blocks, and dropped candidates) requires the
     bound to be safely below θ, and the margin exceeds the rounding error of any segment
     of up to 4,000 terms ([Arithmetic](#arithmetic)). A segment with more is scored
     exhaustively. A document whose score equals θ is never pruned, so ties at θ are
     broken by the list's ordinal rule like any other.
   * **Non-essential terms cannot introduce documents.** A document of segment g that
     appears only in g's non-essential terms scores at most P_g[i], which is safely below
     θ, so non-essential lists are read only for documents already found. That shortcut
     applies to a segment only when every essential term of that segment was complete
     after round 1. If a segment's essential blocks are still arriving in round 2, they
     can surface new documents of that segment, and those documents' non-essential
     contributions would be missed; so in that case every term of the segment is treated
     as essential and pruned only block by block.
   * **Pruned blocks hold only losers.** Every posting in a pruned block belongs to a unit
     whose score is below θ, because the block's bound plus everything else that unit
     could get is safely below θ. For a document-unit field, a candidate that has a
     posting in a pruned block is below θ whether or not that posting is counted, so it is
     dropped by the final rule of round 2, and no surviving candidate carries an
     under-counted score. A candidate in the block's ordinal range with no posting there
     is unaffected. For a child-unit field, the pruned children are left out of their
     documents' maximum, and a document can still qualify through another child: if its
     best child was pruned, its true score is below θ anyway; if not, its maximum and its
     best child are unchanged.
   * **The breadth bonus scales the bounds and completes the counts.** With a positive
     cap, n(*d*) counts every matching child, so a child whose own score is below θ can
     still raise its document's multiplier. Three rules keep the result exact. Every
     child-unit bound is multiplied by 1 + cap, the most the multiplier can add, so a
     pruned block still holds only units that could not reach θ on their own. A candidate
     with unread child blocks may gain both postings and multiplier, so its bound takes
     its partial score times 1 + cap as well. And because a pruned block can hold a weak
     child of a document that survives through a stronger one, round 2B reads every
     unread child block of every candidate that can still reach θ, so each returned
     document's n(*d*), and with it its score, is the exhaustive one.

### Prefilters

Two mechanisms keep the eligibility checks cheap. Neither may ever exclude a document the
exact checks would allow:

   * **The permission index.** A query reads only the permission groups the caller's
     claims name, evaluates the predicate once for each distinct audience in them, and
     unions the bitmaps of the satisfied audiences into a visibility bitset, so the
     collector tests one bit per candidate. The bitset is exact, not an over-match: it
     equals the predicate on every document
     ([Permissions](formats/permissions.md#computing-visibility)).
   * **Indexed keyword filters.** **Planned, not built:** this mechanism. A keyword field
     marked `indexed` has postings under `{field}.kw`, but `indexed: true` writes postings
     that no query reads yet, and every filter checks its column for every candidate. As
     designed, a selective `anyOf` filter drives candidate generation from those postings
     instead ([Fast values](formats/fast-values.md#indexed-keywords)).

**Planned, not built:** reading indexed keyword postings in round 1 to drive a filter's
candidates, with the query's other
posting lists. They store impact 1, are not part of the plan, and would never contribute
to a score. They would decide only which documents the filter check needs to examine; the
filter check would still decide eligibility.

## Vector retrieval

### The idea

The vector field's rows are stored in partition order, with a 1-bit sign signature per
row, an int8 rescore copy of its leading dimensions, and a row map to its document and
child ([Vector formats](formats/vectors.md)). The engine compares the query's signature
with each partition's centroid, probes the nearest partitions until it has scanned enough
rows, keeps a generous oversample of the nearest signatures among rows of eligible
documents, rescores those with int8 dot products, and folds each rescored row into its
document.

The **scan target** is the recall and latency dial: scanning more rows finds more of the
true nearest neighbors and costs more time. It is a query-time knob, so a deployment can
tune it without rebuilding.

### The algorithm

```text
share      = this segment's rows / the epoch's rows for the field
oversample = min(rows, max(depth, ⌈vectorOversample × depth × share⌉))
rank partitions by Hamming(query signature, centroid) ascending, ties to the lower partition
probe partitions in that order until their row counts sum to
   max(6 × oversample, ⌈vectorScanTarget × share⌉)
   (a field with no partition directory is scanned flat: every row)
scan probed rows, skipping every row whose document (by row map) is not eligible(d);
   keep the oversample rows nearest by Hamming distance, ties to the lower row, and at
   most vectorRowsPerDocument rows of any one document
rescore those rows: dot(int8 row, int8 query) / 127²
fold each row into the document collector by row map (max per document; best child kept),
   then, with vectorBreadthDecay > 0, add the breadth bonus
reads: read the probed rows' row map entries with their signatures, in the same round, never
       the whole row map; merge probed binary ranges at most 64 KiB apart, probed row map
       ranges at most 8 KiB apart, and int8 rows at most 32 KiB apart into one read; never
       load a whole matrix or row map into memory (a local replica may answer these reads
       from whole copies on disk)
```

   * **Ineligible rows never take a place.** A row whose document is tombstoned, fails a
     filter, or is not visible to the caller is skipped before the Hamming selection, so
     it cannot crowd an eligible row out of the oversample. Eligibility uses the
     visibility data fetched in round 1, which arrives with the probed signature ranges.
     The probe set still counts every row of each partition, so it depends only on the
     epoch and the request.
   * **One document cannot fill the oversample.** The oversample counts rows, and a long
     document can have many rows near the query. So the selection keeps at most
     `vectorRowsPerDocument` rows (4 by default) of each document, and a row past that
     limit leaves its place to the next nearest row. Without the limit, a few documents
     could fill the oversample, and the vector list would hold fewer than its depth of
     documents. The limit is more than one row because the nearest row by Hamming distance
     is not always the document's best row after the int8 rescore.
   * **The query signature** has bit *i* set when component *i* of the query vector is ≥
     0, the same rule the builder uses. **The int8 query** is the leading `rescoreDims`
     components (the manifest stores the value as `i8Dims`), each multiplied by 127, then
     divided by the norm of those components, then rounded half away from zero and
     clamped to −127…127, in that order, exactly as the builder quantizes rows
     ([int8 rescore matrix](formats/vectors.md#int8-rescore-matrix-bsvq)). A query vector
     with a non-finite component (NaN or ±∞) is rejected.
   * **The defaults** are a scan target of 48,000 rows (`queryDefaults.vectorScanTarget`)
     and an oversample factor of 8 (`queryDefaults.vectorOversample`). For arithmetic: at
     the default depth of 100, the oversample is 800 rows and 6 × 800 = 4,800, so the scan
     target governs; at a depth of 1,000, the oversample is 8,000 rows and 6 × 8,000 =
     48,000, equal to the default target. Scanning 48,000 signatures of a 1,024-dimension
     field reads 48,000 × 128 = 6,144,000 bytes, and rescoring 800 rows of 256 int8
     dimensions reads 204,800 bytes. A larger oversample factor rescores more rows and,
     through the probe target, can scan more.
   * **Segments share the budgets.** Each segment has its own vector files, so the
     algorithm above runs once per segment, with that segment's `rows` and partitions,
     and all segments' rescored rows fold into one collector. The oversample and the scan
     target are the epoch's, divided among segments by their share of the field's rows,
     so a base split into many segments costs a query about what one segment would; each
     segment still keeps at least `depth` rows, so no segment's best rows are cut short.
     Delta segments are usually below the schema's `minRows` and are scanned flat; the
     slices of a large rebuild or merge are partitioned when the whole batch reaches
     `minRows` ([bounded memory](builder.md#bounded-memory)).
   * **The vector score** of a document is the maximum int8 similarity over its rescored
     rows, unless the breadth bonus below adds to it, and the row with that maximum gives
     its vector best child (none when the row map's child index is `0xFFFFFFFF`, a vector
     that belongs to the document itself). When several of a document's rows share the
     maximum, the lower row gives the best child.
   * **The breadth bonus** lets a document with several close rows outrank one with a
     single closer row. With `vectorBreadthDecay` (*r*) above 0, a document scores s₁ +
     *r* × (s₂ − *f*) + *r*² × (s₃ − *f*) + …, over its rescored rows from most to least
     similar, where a row at or below *f* adds nothing. For the request's `vector` list,
     *f* is 0. For a similarity vector, *f* is the vector's floor, so the [similarity
     bonus](#similarity-scoring) of that score is each row's own bonus above the floor,
     decayed, and the floor test still depends on the best row alone; in the below-floor
     fallback, the other rows still count only above the floor. The rows are those the
     selection kept, so `vectorRowsPerDocument` bounds the bonus, and a long document
     cannot gain without limit. The best row still gives the best child. The default, 0,
     scores a document by its best row alone. Word fields have their own form,
     `collapse.breadthBonus` ([Schema](schema.md)), which counts matching children,
     because a word match has no similarity to weigh.
   * **Ties are broken deterministically.** Hamming ties go to the lower row number within
     the segment, wherever the scanned bytes came from; partition ties go to the lower
     partition; equal similarities within a document go to the lower row. The vector list
     then orders documents by score and index-wide ordinal, below.

Vector retrieval is approximate by design: a row in an unprobed partition, or outside the
Hamming oversample, is never rescored. It is not allowed to be nondeterministic. The probe
set, the oversample, and the rescored rows depend only on the epoch and the request, never
on read timing, caching, or coalescing.

## The collector

The collector is the funnel every candidate passes through. It keeps a leaderboard of the
best documents seen so far, keyed by document, with each document's aggregate score, its
best-evidence child, and its eligibility verdict.

   * **Each list has its own collector.** The lexical and vector lists are collected
     separately and fused afterward. Eligibility is checked once per document and shared
     by both.
   * **Collapsing happens during collection.** Child matches fold into their documents as
     they are collected, never by truncating a chunk-ranked list afterward. That is what
     guarantees `depth` distinct documents.
   * **Eligibility comes before insertion.** A document enters a list only if it is
     eligible, and a vector row of an ineligible document is skipped before the Hamming
     selection:

```text
eligible(d)     not tombstoned, passes every filter, and visible(d)
```

The tombstone check reads the segment's tombstone bitmap
([Tombstones](formats/tombstones.md)). Filters read fast-value columns
([Fast values](formats/fast-values.md)). `visible(d)` is the schema's permission
predicate, by default `subset-match`, evaluated against the caller's claims compiled once
per query ([Permissions](formats/permissions.md)); an index without a permission field
treats every document as visible. All three use data fetched in round 1 with the segment's
other visibility data.

```text
lexical list    eligible documents by s(d) descending, then index-wide ordinal ascending; first depth kept
vector list     eligible documents by v(d) descending, then index-wide ordinal ascending; first depth kept
```

The index-wide ordinal is the segment's `ordBase` plus the segment-local ordinal
([Conventions](formats/README.md)).

## Fusion

Reciprocal rank fusion gives each document a fused score from its ranks in the two lists:

```latex
\mathrm{fused}(d) = \frac{\mathrm{lexicalWeight}}{\mathrm{rrfK} + \mathrm{lexRank}(d)}
   + \frac{\mathrm{vectorWeight}}{\mathrm{rrfK} + \mathrm{vecRank}(d)}
```

Ranks are 1-based, and a list that does not contain *d* contributes 0. With the defaults
(`rrfK` 60, both weights 1.0), first place on one list is worth 1/61 ≈ 0.0164, and first
place on both is worth 2/61 ≈ 0.0328. Only the first `depth` documents of each list are
fused, so the fused list holds at most 2 × `depth` documents.

RRF needs no score calibration and no per-index tuning, which matters when one engine
serves many indexes with different corpora: BM25 totals vary with query length and corpus
statistics, and vector similarities with the embedding model, but ranks mean the same
thing everywhere.

**Normalized scores.** Ranks also discard how far apart two documents are: a list's
second document earns nearly as much as its first however much weaker its match is. With
`fusion.method` set to `minMax` or `zScore`, each list credits a document by its score
instead, rescaled over the documents that list contributes to fusion:

```text
minMax          credit(d) = (score(d) − lowest) / (highest − lowest)
zScore          credit(d) = (score(d) − mean) / standard deviation
fused(d)        = Σ over lists holding d of weight × credit(d)
```

A list whose scores are all equal gives every document a `minMax` credit of 1 and a
`zScore` credit of 0. A list that does not hold *d* still contributes 0, so under
`zScore` a document below a list's mean scores lower than one the list never found. The
scale of a fused score then depends on the method, which matters for anything added to it,
such as [similarity bonuses](#similarity-scoring) and [field matching](#field-matching).
[Exact words first](#exact-words-first) always credits its word list by rank, since that
list's order is not a score.

**Best child.** A document's best child is the child behind its better-ranked list entry:
its lexical best child ([Document and child scores](#document-and-child-scores)) if its
lexical rank is better, its vector best child if its vector rank is better, and the
lexical one when the ranks are equal. A document whose chosen list gives no best child (no
child with c(*x*) > 0, or a vector row that belongs to the document itself) has no best
child.

## Similarity scoring

Rank fusion gives a list's first document full credit, however weak its match is. A query
with no close neighbor still has a nearest one, so a weak vector match can displace a
strong keyword match. The request's `vectors` score by how similar a document is instead,
and they can search several vector fields, each with its own weight and floor:

```text
similarity      for each vector field, for each document with similarity s >= floor:
                   fused(d) += weight × (s − floor) / (1 − floor)
```

A document below every floor is not a candidate through vectors. Bonuses from different
fields add up, and a document's `vector` in the response is its most similar field.
Weights and floors depend on the embedding model and the corpus, so the engine has no
defaults for them: a request names them, or the vector field's `similarity` in the schema
does. The bonus adds to whatever else the document scored, so the caller chooses a weight
that suits the scale of those scores.

**Below every floor.** A query can match no word and have no document at any floor, as a
misspelled one-word query can. With `fusion.belowFloor` set to `drop`, the default, it
returns nothing. With `nearest`, every vector field's floor counts as 0 for this query, up
to `depth` documents per field become candidates with a bonus of `weight` × similarity,
and the response says `belowFloor: true`. This fallback is off unless asked for, because
whether a distant match beats an empty page depends on the application.

## Field matching

A searcher often types a title or name nearly as written. Word scoring rewards each word
on its own, so a long field holding the same words can outrank the short one the searcher
meant, and phrase rescoring rewards words appearing together, which a long field does as
well. Only comparing the query with the whole field tells them apart. Each entry of the
request's `fieldMatch` does that for a field the caller names:

```text
similarity      s = 2 × shared / (query words + field words)
                counting distinct words of the entry's variant, in any order; a query word is
                shared when the field holds any of its alternatives, and shared is at most
                the smaller count
bonus           when s >= minSimilarity:
                   fused(d) += weight × (s − minSimilarity) / (1 − minSimilarity)
                when minSimilarity is 1 and s is 1:
                   fused(d) += weight
```

Because the comparison counts shared words in both directions, a word missing or wrong
lowers the similarity without ending it, and a field with many other words scores low. The
field is treated as one set of words, across all its values. The bonus applies to the top
`phrase.window` candidates, the ones it can still move, after phrase rescoring and before
recency.

A variant used this way needs `wordCounts: true` in the schema, on a document-unit field.
That keeps a column of each document's distinct word count; changing it needs a rebuild.
A segment built without it earns no bonus. Weights and minimums depend on the corpus, so
the engine has no defaults for them; `queryDefaults.fieldMatch` sets them once for an
index.

## Keyword matching

Some values should match whole or not at all: a product code, a citation, a reference. A
keyword field with `indexed: true` keeps postings for its exact values, and each entry of
the request's `keywordMatch` reads them. A document holding any value in `anyOf` becomes a
candidate if it is not one already, and gains `weight` once, however many of the values it
holds. Each entry gives its weight to every candidate that holds a value, and adds at most
`depth` documents that nothing else found, in index order. Values match exactly, so the
caller normalizes them the same way when writing and querying.

## Exact words first

`exactFirst` sorts exact matches ahead of everything, so a searcher who misspells a word
can never reach a vector match that holds what they meant, ahead of a document that holds
the words they typed. The `match` mode `exactWordsFirst` keeps that order inside the word
results only:

```text
word list       lists = lexical, exact, each with weight 1
                fused(d) = reciprocal rank fusion of those lists
                the top `phrase.window` documents gain the phrase bonus
                order = exact matches first, then every other document, each by score
                keep the first `depth`; documents still tied keep the index's order
final           fused(d) = lexicalWeight / (rrfK + rank in the word list)
                         + the bonus of each of `vectors`
```

The two inner lists have fixed weights of 1, which only set their scale against
`phrase.weight`. The phrase bonus is applied inside the word list, so a document holding
the query's words together moves up that list rather than earning a bonus on the final
scale. This mode takes `vectors` and rejects `vector`.

### Unknown words

A query word that almost no unit holds is usually a misspelling, a name spelled another
way, or another language. Word matching then favors documents holding only the query's
other words, while the embedding may still recognize what was meant. With
`fusion.unknownWord`, in any match mode, a query with such a word swaps in other weights:

```text
unknown         a word of the named variant whose most common alternative's units across the
                searched fields, in all segments, number fewer than maxUnits
weights         word lists: unknownWord.lexicalWeight
                vector: unknownWord.vectorWeight, if given
                each of vectors: its unknownWordWeight, if given
```

The variant is the caller's choice: a loosely analyzed variant treats a word as known when
any of its forms is, and a strictly analyzed one does not. Common words count even when
the query leaves them to their pairs. A variant the request sends no tokens for never
triggers the rule. The count comes from the dictionary, so the rule adds at most
dictionary reads the query's other planning usually shares. It counts the index as stored,
not what the caller may see, so a word held only by documents hidden from the caller still
counts as known.

## Exact matching

### The idea

Some searchers want what they typed, not what it might mean: the words in their own
spelling ahead of stemmed forms, synonyms, and semantic neighbors. Weighting an exact
variant above a loose one expresses a preference, but only a soft one: a document with
many strong loose matches still outranks one that holds the typed words once, and vector
similarity ignores spelling entirely. The request's `match` makes the preference a
guarantee when the searcher asks for it, by sorting documents into two tiers before score.

A text variant declared `exact` in the schema carries tokens in the searcher's own
spelling (typically lowercased surface forms); a pair variant is exact when its source is.
A document is an **exact match** when every word of every exact variant the request sends
tokens for is present in that variant of at least one searched field, in the document
itself or in any of its children. A word with alternatives is present when any of them is.
Each word is tested on its own: one word may be found in one field and another word in a
different field, or in a different child, and the document still matches. The test uses
only the tokens the request sent, so a pair variant's derived tokens never count toward
it. Exact matching is a test of presence, so it never changes a score.

### Rules

```text
loose           the default; no tiers
exactFirst      lists = lexical (all tokens), exact (only exact variants' tokens), vector
                fused(d) += lexicalWeight / (rrfK + exactRank(d)) for the exact list
                order = exact matches first, then every other document, each by score
exact           tokens = only exact variants' tokens; the vector is ignored
                order = exact matches first, then documents holding some exact token
```

   * **`exactFirst`** keeps everything a loose search finds and adds a third list, an
     exact-only lexical retrieval to the same depth, so that an exact match a loose
     ranking leaves below `depth` is still a candidate. The exact list also adds to the
     fused score, like the other two.
   * **`exact`** searches only exact variants, with no vector list, so loose matches never
     appear. Its tiers put documents holding every typed word ahead of those holding only
     some.
   * **Candidates only.** The test runs on the fused candidates, at most `depth` documents
     from each retrieval list, so an exact match is guaranteed a place in the first tier
     only when one of the lists keeps it. A document holding every exact token scores at
     least as well on the exact list as one holding a subset of them with the same
     frequencies, so the exact list ranks them early.
   * **The tier sorts before everything else** in the final order. The phrase bonus and
     the recency multiplier change scores within a tier and never move a document across
     one; pins still place documents at their requested ranks.
   * **Reads.** The test reads, for each exact token, only the posting blocks that can
     hold a candidate's units, in one round (E) between rounds 2 and 3
     ([Query execution](query.md#rounds)); a list already in memory is used whole.

## Phrase rescore

### The idea

Positions record where in a field each token sits. A document where the query's tokens
appear close together is more likely what the searcher meant than one where they are
scattered. Checking positions for every matching document would require reading every
term's positions; checking them for the top fused candidates is cheap and, in practice,
just as effective, because a phrase match rarely lifts a document from deep in the list
into the top results. The exception is a phrase made of common words, which lexical
scoring alone can leave far below the window; [pair terms](#pair-terms) lift such
documents into it. So phrase matching is a rescore of a fixed window, and it only ever
adds score; it never filters.

The request's `phrase.mode` picks one of two rules:

   * **`adjacent`** rewards each pair of neighboring query tokens that appears as
     neighbors, in the typed order, in the document.
   * **`proximity`**, the default, rewards every pair of query tokens by how close
     together the pair appears, in either order, and gives a smaller share of the bonus
     to query neighbors that appear as exact in-order neighbors.

The adjacent rule promotes documents that happen to contain the words in the order the
searcher typed them. A searcher who shuffles a phrase's words therefore promotes the wrong
documents, and the document that holds the phrase in its real order earns nothing for it.
The proximity rule tolerates order, as established engines and the research on term
proximity ranking do, and keeps a smaller in-order bonus so that an exact phrase still
outranks the same words reordered. That is why it is the default; an index sets
`queryDefaults.phraseMode` to `adjacent` for the stricter rule.

### Rules

```text
phrase          for each d in the top `window` by fused score (only these can gain a bonus):
                   fused(d) += the bonus of the request's phrase.mode, below
```

   * The window defaults to `queryDefaults.rescoreWindow` (100) and the weight to
     `queryDefaults.phraseWeight` (0.032). Both are bounded as [Request](query.md#request)
     says. The weight is the largest bonus either mode can add. The default weight is
     about twice one first-place rank's fused value (1/61), enough for a document that
     holds the query's words together to pass several that merely contain them.
     Deployments tune it against judged relevance data.
   * Only the request's searched fields count: a field outside `fields` never earns a
     phrase bonus, even when it has positions.
   * Phrase rescore runs only when `phrase.enabled` is true and the mode yields at least
     one pair. Ties in fused score at the window's edge break by the final order's rules
     below, so the window is well defined.
   * Positions are 0-based [token position](producers.md#token-positions) indexes within
     one field value, or within one child for a child-unit field. A word with alternatives
     occupies every position that holds any of them, in the query and in the document, so
     alternatives add no distance. Two tokens co-occur only within one value or one child,
     never across a child boundary.
   * **Only the best child counts.** For a child-unit field, both modes look only in the
     document's best child ([Fusion](#fusion)), the child where the query's words
     matched best; a document with no best child is checked in every child. The best
     child is what a result shows, so its words being together is what the bonus should
     reward, and judged relevance data ranks better with this rule than with the best
     pair in any child.

### Adjacent mode

```text
adjacent        pairs = for each positions-enabled variant v with two or more query tokens,
                   the adjacent pairs (tᵢ, tᵢ₊₁) of tokens[v];  totalPairs = their count
                a pair of variant v matches if, in any searched field of d (one of the
                   request's fields) with v positions-enabled, some position p of tᵢ has
                   p + 1 among the positions of tᵢ₊₁ in the same value or child
                bonus(d) = (phraseWeight × matchedPairs) / totalPairs
```

### Proximity mode

```text
pairs           for each positions-enabled variant v with two or more distinct query words:
                   u₀ … uₙ₋₁ = the distinct words of tokens[v], in order of first occurrence;
                   every pair (uᵢ, uⱼ) with i < j, or, when n > 8, only those with j − i ≤ 3
neighbor        a pair is a query neighbor when uⱼ directly follows uᵢ somewhere in tokens[v]
cost            in one value or child, with positions P of uᵢ and Q of uⱼ:
                   the least, over p in P and q in Q, of q − p − 1 when q > p, p − q when q < p,
                   or 1 when q = p (an in-order neighbor costs 0, a swapped neighbor or a shared
                   position 1, and a forward gap of g words costs g, or g + 1 reversed)
per field       for each searched field f with v positions-enabled whose segment dictionary
                   holds both words:
                   w(f) = idf(uᵢ) + idf(uⱼ), with df from the segment's dictionary entries, the
                      most common held alternative's for a word with several, and
                      N the segment's units (documents or children), at least df
                   cost(f) = the least cost over d's values or children in f; ∞ if none holds both
                   prox(f) = 1 / (1 + cost(f)) when cost(f) < phrase.maxGap,
                             otherwise 0
per pair        w = the largest w(f), or 0 when no field qualifies
                prox = prox(f) of the field with the largest w(f) × prox(f) above 0 (the
                   first in request order on a tie), or 0 when there is none; the pair is in
                   order when that field's cost is 0
shares          proximityShare = Σ w × prox / Σ w over every pair of every variant (0 if Σ w = 0)
                inOrderShare = in-order query neighbors / query neighbors (0 if none)
bonus(d)        phraseWeight × ((1 − o) × proximityShare + o × inOrderShare)
                where o = phrase.inOrderShare, 0.25 by default
```

   * **Weighted by rarity.** A pair counts in proportion to the summed inverse document
     frequency of its tokens, the same idf that [impacts](formats/lexical.md#impacts) use,
     so two rare words found together lift a document more than two common ones. The idf
     uses the candidate's own segment, not index-wide statistics.
   * **Bounded cost.** Only co-occurrences at a cost below `phrase.maxGap` (4 by default)
     count, so tokens a sentence apart earn nothing. As with pair terms, a long query
     pairs only tokens at most three apart, so the number of pairs grows linearly with the
     query's length.
   * **Repeated tokens.** Proximity pairs use distinct tokens, so a token repeated in the
     query forms no pair with itself.

### Reads

Both modes read the same positions: those of every query token of a positions-enabled
variant in each searched field. Positions are stored per term in groups, one group per
posting block ([Lexical formats](formats/lexical.md)). For each candidate in the window
and each of its query terms in a searched, positions-enabled field, the engine finds from
the skip table the posting blocks that can hold the candidate (the whole list for an
unblocked one) and fetches their position groups in round 3. For a document-unit field
that is the one block whose ordinal range contains the document's ordinal. For a
child-unit field it is the block that holds the best child's ordinal, or, for a document
with no best child, every block whose ordinal range intersects the document's child range,
firstChild[*d*] to firstChild[*d* + 1] − 1, because the document's children can span
several blocks. A group lists positions for every posting in the block in posting order,
so locating the candidate's entries needs that block's postings; if round 1 or 2 did not
fetch the block, round 3 fetches it with the group, since the skip table gives both
offsets. The engine works per segment, not per candidate. It looks up each query term once
in each segment, gathers the blocks that every candidate of that segment needs, and reads
each list's blocks and groups once, in as few ranged reads as their offsets allow. It then
scores every candidate from that one read. So round 3 costs a few reads per term rather
than one per candidate, and its compute grows with the positions the window holds rather
than with the number of candidates times the number of terms.

## Recency

A schema may declare a recency adjustment ([Schema](schema.md)): a date field, a half-life
in days, a floor, and an `appliesTo` condition on a keyword field. It multiplies the fused
score (after the phrase bonus) of each document that matches `appliesTo`:

```latex
\mathrm{score}(d) = \mathrm{fused}(d) \times \max\left(\mathrm{floor},\ 0.5^{\,\mathrm{age}(d) / \mathrm{halfLifeDays}}\right),
\qquad
\mathrm{age}(d) = \max\left(0,\ \frac{\mathrm{createdAt} - \mathrm{date}(d)}{86{,}400{,}000}\right)
```

`age` is in days. `createdAt` is the epoch's manifest timestamp (an ISO 8601 UTC time to
whole seconds from the committing builder's clock, [Manifest](formats/manifest.md)),
converted to milliseconds since the Unix epoch; `date(d)` is the document's `date` fast
value, also in milliseconds. The difference is divided in `f64`, and the power is computed
as pow(0.5, age / `halfLifeDays`) in `f64`. `halfLifeDays` is greater than 0 and `floor`
is from 0 to 1 ([Schema](schema.md)).

Measuring from the epoch, not from the request time, keeps every page of a pinned epoch
ranked identically however far apart the pages are fetched, so recency never breaks the
paging guarantee below. An index's epochs are recent by construction (an idle index's
newest epoch is as old as its last change, which is also when its documents last changed).
A date after `createdAt` counts as age 0. A matching document with no value in the date
field gets the floor. Documents that do not match `appliesTo` are not adjusted. The floor
bounds the penalty, so an old document is demoted, never buried.

The `pow` function is not correctly rounded in every runtime, so the recency factor is not
guaranteed to be bit-identical across implementations. It is deterministic within one
implementation, which is all the paging guarantee needs.

## Final order, pins, and paging

```text
order           full sort: a request's sort keys first (query.md#sort); then, in an
                exact match mode, exact matches first; then score
                descending, then the schema's tie-break fields, then id ascending (bytes)
pins            ignore every pin whose document is not eligible(d); remove each remaining pinned
                document from its organic position; then, in order of (requested rank, request
                order), place each at max(its requested rank, the previous pin's rank + 1),
                or at the end of the list if that is beyond it
page            ranks from + 1 … from + k
```

   * **Tie-break fields** are the schema's `tieBreak` list, each a fast-value field with
     an `order` of `asc` or `desc`. A document with no value for a tie-break field sorts
     after documents that have one, in either order. The final key, the document ID
     compared as UTF-8 bytes, is unique, so the order is total. IDs come from the document
     store, so a query reads them only for tied runs that start within the returned ranks
     or the phrase window, every such run's IDs in one round; a tie further down cannot
     change what is returned, and keeps ordinal order.
   * **Pins** are applied in ascending order of requested rank. Pins with equal ranks
     occupy consecutive ranks in request order: two pins at rank 3 land at ranks 3 and 4.
     A pin whose rank is beyond the end of the list goes at the end. A request names each
     document at most once and each rank from 1 to 1,000 ([Request](query.md#request)). A
     pinned document is found by its ID through each segment's document ID map
     ([Document store](formats/document-store.md)): every live entry with the ID's hash is
     a candidate, and its document store row's `id` confirms the match. A request with
     pins reads each segment's whole ID map in round 1 (24 bytes per document, cached like
     any block), because a binary search by ranged reads would add dependent rounds;
     requests without pins never read it. Confirmation reads every pinned document's row
     group in round 4, alongside the page's row groups, including pins whose rank falls
     outside the page, because their placement shifts the ranks on it. A pinned document
     must pass the same eligibility check as any other: a pin never shows a caller a
     document the caller may not see.
   * **Paging.** The page is ranks `from` + 1 through `from` + `k` of the final list.
     Because the order is total and depends only on the epoch, the knobs, and the depth,
     pages fetched with the same epoch, the same knobs, and the same `depth` never repeat
     or skip a document. The depth matters because it sets how many documents each list
     keeps and how many vector rows are rescored; the default depth, max(100, `from` +
     `k`), grows once a page reaches past rank 100. Callers paging across requests pin the
     epoch the first response reported ([Query execution](query.md#pinned-epochs)) and
     send one explicit `depth`, at least the `from` + `k` of the last page they will
     fetch, on every page.
   * **Absolute ranks.** Each hit reports its rank in the whole list, counting `from`, so
     downstream systems can merge results from several indexes or sources by rank.

## Determinism and exactness

### The requirement

Quarry's optimizations change which bytes a query reads, never what it returns.
Specifically:

   * **Skipping must never change results relative to an exhaustive evaluation.** Term
     skipping (non-essential terms), block pruning, and any extra
     θ-raising round must return exactly the lexical list that scoring every posting of
     every searched term would return: the same documents, in the same order, with the
     same scores and the same best children.
   * **Prefilters must never change results.** The permission index, and indexed keyword
     filters once they are built, must return exactly what evaluating the permission
     predicate and every filter on every document would return.
   * **Caching, cold reads, and coalescing must never change results.** A cold worker, a
     warm worker, and a worker whose caches are partly evicted return identical responses
     (apart from `reads`) for the same request against the same epoch.
   * **Vector retrieval is approximate but deterministic.** Its result is a pure function
     of the epoch and the request, as specified above.
   * **Every score is reproducible.** All arithmetic is `f64` in the orders fixed above,
     so every score is bit-identical across implementations, except the recency factor,
     whose `pow` is bit-identical only within one implementation.

### How to test it

**Planned, not built:** this brute-force reference and the random comparisons below. The
suite today checks exactness only on chosen cases ([testing](testing.md)).

An implementation proves these properties by comparing itself with a brute-force reference
on many random indexes. The reference is deliberately naive: it scores every posting of
every term into every unit, summing in plan order, evaluates eligibility for every
document, collapses with the full formula, sorts, and fuses, with no skipping, no
prefilters, and no caches. It is small enough to be obviously correct. It uses
the same `f64` arithmetic and the same `pow` as the engine under test.

   1. **Generate random indexes** from fixture transactions, built by the real builder.
      Vary the document count, a skewed (Zipf-like) vocabulary so some terms are very
      common and many are rare, document-unit and child-unit fields, documents with many
      children, several field variants with different weights, pair variants, multiple
      segments (a base plus deltas), tombstones, filter fields with missing values,
      audiences with `exact` and `anyOf` attributes, and documents with no audiences
      under both `defaultVisibility` values.
   2. **Force every code path.** Include posting lists of at most 128 postings, blocked
      lists under 32 KiB (read whole), and blocked lists over 32 KiB (head, then blocks);
      queries whose θ is 0 after round 1; queries where all essential terms complete in
      round 1 and queries where they do not; documents whose score equals θ, and bounds
      within a few units in the last place of θ; breadth-bonus caps of 0 and greater than
      0, with long child-unit lists so that a positive cap still prunes; segments just
      under and over the 4,000-term limit, in queries where one segment is scored
      exhaustively while others skip; boosts that
      reorder field weights; requests with and without `fields`; children whose postings
      span several blocks; and claims or filters that make most of the corpus, including
      most vector rows near the query, ineligible.
   3. **Generate random requests**: token counts from 1 to many, repeated tokens, filters,
      claims, pins (including equal ranks), `from` and `k` across the full range up to
      `from + k` = 1,000, `depth` across its whole range as well as omitted, both
      phrase modes, and with and without a vector.
   4. **Compare.** For every request, the engine's lexical list must equal the reference's
      exactly: document IDs, order, scores bit for bit (given the fixed summation order
      above), and best children. The fused, phrase-adjusted, recency-adjusted, pinned, and
      paged response must equal the reference's when the reference uses the engine's
      vector list. Separately, the engine's vector list must equal a reference that skips
      ineligible rows, then runs the vector algorithm above over fully loaded matrices
      without coalescing.
   5. **Repeat cold and warm.** Run each request on a fresh worker with empty caches and
      again on a warm one, and require identical responses.
   6. **Page.** For a sample of requests, fetch consecutive pages with one epoch and one
      explicit `depth`, and require that their concatenation equals the corresponding
      ranks of a single request for the whole range with the same `depth`.

Any mismatch is a bug in a skipping rule, a bound, or a tie-break. Because random
generation finds edge cases that hand-written fixtures miss, these tests run in CI on a
seeded generator, with the seed reported on failure so a mismatch can be reproduced.
[Testing](testing.md) describes the test helpers; the permission predicate's own property
tests are in [Permissions](formats/permissions.md).
