# Ranking

Ranking turns a query into an ordered list of documents. Quarry makes two independent
lists: one by keywords and one by meaning. It merges the two lists by rank, and then
applies a small number of explicit adjustments. This document specifies each step:

   * Lexical retrieval, with exact skipping and pair terms
   * Vector retrieval
   * The collector, which turns matches into eligible documents
   * Scoring
   * Fusion
   * Phrase rescoring
   * Recency
   * The final order
   * Pins
   * Paging

The last section gives the exactness requirement that every implementation must meet, and
tells how to test it.

[Query execution](query.md) specifies the request, the response, the reader protocol, and
the rounds in which the reads of this document occur. The formats are in
[Lexical formats](formats/lexical.md), [Vector formats](formats/vectors.md),
[Permissions](formats/permissions.md), [Tombstones](formats/tombstones.md),
[Fast values](formats/fast-values.md), and [Document store](formats/document-store.md).

## The intuitions

**Keyword scoring** uses three ideas:

   * Rare words identify a document better than common words.
   * A document that contains a word several times is more about that word than a document
     that contains it one time. But ten occurrences are not ten times better than one.
   * A long document must not win only because it contains everything.

BM25 (Best Match 25) is the standard formula that includes all three ideas. Quarry
calculates the full BM25 contribution of each word to each document one time, at build
time. It stores the contribution as one byte next to the posting: the **impact**. At query
time, the only scoring arithmetic is to add the impacts, each multiplied by the weight of
its field.

**Skipping** makes that addition cheap on remote storage. The dictionary entry of each
term records the largest impact that the term has. A long posting list also records the
largest impact in each block of 128 postings. When the engine has found sufficient good
documents, it knows the score that a new document needs to enter the results. If the best
possible contribution of a block cannot give a document that score, the engine never
fetches the block. On remote storage, a skipped block is a skipped network read, not only
saved processor time. Skipping is exact: it never changes the result.

**Pair terms** give weight to phrases made of common words. BM25 gives such a phrase
almost no weight, because each of its words is in almost every document. But two common
words side by side are rare. Thus the builder can index selected pairs of adjacent words
as terms. BM25 then weighs each pair like any rare word.

**Meaning scoring** is geometric. Each text chunk has an embedding vector, and the query
also has one. The engine finds the chunks whose vectors point in almost the same direction
as the query vector. It does this in two stages. First, it compares 1-bit signatures in
the partitions (vector neighborhoods) nearest the query. This cheap comparison nominates
candidates. Then a more accurate int8 copy of each candidate's vector gives the candidate
a precise score. The first stage only nominates. The second stage sets the order.

**Fusion** merges the two lists by rank, not by score, because a BM25 total and a vector
similarity are not comparable numbers. First place on either list is worth a fixed amount,
second place is worth a little less, and so on. This is reciprocal rank fusion (RRF). RRF
needs no calibration between the two scores and no tuning for each index.

**Documents, not chunks.** Quarry indexes a long document as chunks (passages), and
keyword matches and vector matches are frequently on chunks. The **collector** folds
chunks into their parent documents while it collects. It keeps the best chunk, which the
phrase bonus reads. As a result, a request for 10 results always gets 10 distinct
documents. The collector also drops every document that the caller is not permitted to
see, before the document can take a place in the results. To do this, it uses the exact
permission predicate.

**Adjustments** come last and are explicit:

   * A bonus for documents in which the query's words occur together, as a phrase or near
     each other
   * An optional bounded decay for old content of selected types
   * Curated pins at fixed ranks

## Definitions

| Term | Meaning |
| --- | --- |
| Depth | The request's `depth`: by default max(100, `from` + `k`), within the bounds of [Request](query.md#request). Each retrieval list keeps its best `depth` documents, except a vector list that `vectorDepth` lowers ([Query](query.md#depth)) |
| Unit | What a field indexes: a document (document-unit field) or a chunk (chunk-unit field), per the schema's `unit` |
| Term | One posting list being read: one (segment, field variant, token). The same token in two segments is two terms, because each segment has its own dictionary, postings, and `impactScale` |
| Weight | For field variant `f.v`: `boosts[f.v]` if the request gives one, otherwise the schema's weight for that variant |
| Contribution | A posting's score: (weight × impact) / impactScale in `f64`, where impactScale is that of the posting's segment |
| Eligible | Not tombstoned, passes every filter, and visible to the caller's claims |
| θ (theta) | The skipping threshold: the depth-th best score among eligible documents found so far, after collapse to documents; 0 if fewer than `depth` qualify |
| Safely below | A bound *b* is safely below θ when *b* × (1 + 2⁻⁴⁰) < θ. Every prune comparison uses this test |

Every contribution is positive, for three reasons:

   * Impacts are at least 1.
   * Every weight and boost is finite and greater than 0. Quarry rejects schemas and
     requests that do not obey this rule.
   * Every `impactScale` is positive.

Only the postings of text fields are scored. The engine's own posting space (`{field}.kw`)
stores impact 1 and is never scored ([Impacts](formats/lexical.md#impacts)). Thus the
score of a document only increases as more of its postings are applied, and a partial
score is always a lower bound on the final score. This property makes the bounds below
sound.

### Arithmetic

All scoring arithmetic is IEEE 754 binary64 (`f64`) with the default rounding (round to
nearest, ties to even). To calculate a contribution, the engine calculates the product
weight × impact, and then divides it by impactScale. The engine also calculates every
other value in this document in `f64`, in the order in which its formula is written. These
values are bounds, chunk and document scores, the breadth-bonus multiplier, similarities,
fused scores, phrase bonuses, and recency factors.

Floating-point addition is not associative, so the order of a sum is important. The score
of a document or a chunk is the sum of its contributions in **plan order**, which is the
order of terms in [the plan](#the-plan). It is never the order in which reads complete.
Two facts follow:

   * Skipping and exhaustive evaluation give bit-identical scores, so ties break the same
     way.
   * Rounding is monotonic, and every contribution is positive. Thus a sum in plan order
     of some of a unit's contributions is never larger than the sum of all of them.
     Partial scores stay lower bounds after rounding.

Bounds are different. A bound is a sum of maxima, taken in a different order from any
score. Thus, after rounding, a bound can be a few units in the last place below the score
that it bounds. The margin in "safely below" absorbs that difference.

A unit is in one segment and matches only the terms of that segment. Thus its score, and
every bound that can prune it, is a sum of terms of that one segment
([The plan](#the-plan)). For this reason, the error budget is counted per segment. Let *u*
= 2⁻⁵³ be the largest relative error of one rounded `f64` operation. Let *n* be the number
of the segment's terms in the plan. On its way into a score or a bound, the value of one
term goes through at most these roundings:

| Operation | Roundings |
| --- | --- |
| A contribution, or a term's or block's bound: the product weight × impact, then the division by impactScale | 2 |
| A chunk-unit bound's factor: the sum 1 + cap, then the product with it | 2 more |
| The breadth multiplier on a chunk's score: perExtraChunk × (n(*d*) − 1), the sum with 1, then the product with it | 3 more |
| The additions of one score or one bound, at most *n* − 1 in all | *n* − 1 more |
| A candidate's partial score taken times 1 + cap in its bound: the sum, then the product | 2 more |

Thus a computed score is at most its exact value times (1 + *u*)ⁿ⁺⁶, and a computed bound
is at least its exact value times (1 − *u*)ⁿ⁺⁶. The exact bound is at least the exact
score. Thus a computed score exceeds its computed bound by a factor of at most about 1 +
2(*n* + 6)*u*. The product *b* × (1 + 2⁻⁴⁰) in the test rounds one more time, which adds
*u*. For *n* = 4,000, the total is 8,013 × 2⁻⁵³, which is about 0.978 × 2⁻⁴⁰. This is
inside the margin of 2⁻⁴⁰. For this reason, a segment with more than 4,000 terms in the
plan is scored exhaustively. The other segments of the query still skip
([Rounds 1 and 2](#rounds-1-and-2)).

## Document and chunk scores

The postings of a text field have document ordinals for a document-unit field, and chunk
ordinals for a chunk-unit field. The engine finds the document of a chunk from the
segment's chunk map, by binary search over `firstChunk`
([Conventions](formats/README.md)).

```text
chunk score     c(x) = Σ contributions of chunk-unit fields' postings for chunk x
document score  s(d) = Σ contributions of document-unit fields' postings for d
                       + max over d's chunks x of c(x) × (1 + min(cap, perExtraChunk × (n(d) − 1)))
                       where n(d) = the number of distinct chunks of d with c(x) > 0
```

Each Σ is taken in plan order ([Arithmetic](#arithmetic)). `cap` and `perExtraChunk` are
the schema's `collapse.breadthBonus` ([Schema](schema.md)). Both are 0 by default. When
both are 0, the chunk-level score of a document is the score of its best chunk. The best
chunk represents the parent, which is the robust choice for passage retrieval.

A positive bonus rewards a document that matches in several chunks, but only up to
`cap`. The bonus is never an unbounded sum, because such a sum lets long documents win by
volume. A document with no matching chunk has only its document-unit score.

The bonus decreases pruning. When `cap` is greater than 0, the bound of a chunk-unit term
is multiplied by 1 + `cap`, so fewer blocks and terms are safely below θ. If a document
survives with unread chunk blocks, the engine reads those blocks before the final order
(see [why the result is exact](#why-the-result-is-exact)).

The **lexical best chunk** of a document is the chunk *x* with the largest c(*x*), when
any of its chunks has c(*x*) > 0. A tie goes to the lower chunk ordinal. A document that
has no matched chunk has no lexical best chunk.
The [chunks](query.md#chunks) of a returned hit count its chunks with c(*x*) > 0 as
`matchedChunks`.

## Lexical retrieval

### The idea: MaxScore with block-max pruning

Sort the terms of a query by the most that each term can add to the score of a document,
smallest first. Add those upper bounds, from the smallest up. Up to some point, the
running total is too small to reach θ, the score of the depth-th best document so far. The
terms up to that point are **non-essential**: a document that matches only non-essential
terms cannot reach θ. Thus the engine never needs to find new documents in them. It reads
them only to complete the scores of documents that it has already found. The terms after
that point are **essential**: a new candidate must match at least one of them.

In the long posting list of an essential term, each block of 128 postings has its own
maximum impact. Add the maximum of a block to the most that every other term can add. If
that sum is still below θ, the block can hold no posting that changes the result, so the
engine never fetches it.

A document is in one segment, so only the terms of that segment can add to its score. For
this reason, the engine sorts and sums the bounds of each segment's terms separately. It
compares all of them with one θ for the full query, because the documents of every segment
compete for the same `depth` places.

This is the MaxScore algorithm with block-max pruning, applied per segment and per
fetchable block. Every pruned read is provably irrelevant, so the result is the same as
the result of reading everything. Skipping applies to every segment with at most 4,000
terms in the plan. For a segment with more terms, the engine reads and scores every
posting of its terms.

### The plan

The plan lists the terms of the query in **plan order**. Plan order sets the summation
order of every score:

   1. Fields in the order of the request's `fields`. When the request omits `fields`, the
      order is every `text` field of the schema, in UTF-8 byte order of field name.
   2. In a field, its variants that have tokens in the request, in UTF-8 byte order of
      variant name. Then its [pair variants](#pair-terms) whose source variant has tokens
      in the request, in the same order.
   3. In a variant, its distinct tokens in order of first occurrence in `tokens[v]`.
   4. In a token, the epoch's segments in ascending `ordBase`.
   5. A pair variant exchanges steps 3 and 4, because its tokens are different in each
      segment. Its order is the epoch's segments in ascending `ordBase`. In a segment, the
      order is that segment's pair tokens for the query, in the order given
      [below](#pair-terms).

```text
plan     for each (field f, variant v, distinct token t, segment g) in plan order:
            key = termKey(f.v, t);  weight = boosts[f.v] ?? schema weight of f.v
         (for a pair variant v, t ranges over segment g's pair tokens for the query)
         look key up in g's dictionary; a key absent from the dictionary is no term
bounds   ub(term) = (weight × maxImpact) / impactScale of the term's segment
         for each segment g: sort g's terms by ub ascending (ties in plan order);
            P_g[i] = ub[0] + … + ub[i] over g's sorted terms
```

The sort by `ub` decides only which terms are essential. Scores are still summed in plan
order. The engine sorts and sums the terms of each segment separately from the terms of
every other segment. A unit of segment g has postings only in g's terms, so another
segment's copy of the same token can never add to that unit. Without that copy, g's bounds
are still upper bounds.

[Conventions](formats/README.md) defines `termKey`. [Lexical formats](formats/lexical.md)
gives the dictionary layout and the posting list layout. The engine reads a list of up to
32 KiB whole. A longer list is blocked. Its head is 8 + 16 × B bytes for B blocks (the
head length in the dictionary entry). The head holds the skip table: the last ordinal,
offset, position group offset, maximum impact, and count of each block.

### Words with alternatives

A position in a request can hold alternatives for one word, as a position in a
[document](producers.md#token-positions) can. Alternatives are frequently nested, such as
a word and its stem. Thus a document that holds one alternative usually holds the others,
at the same position. If the engine added their scores, one word would count several
times, and one word with many forms could outweigh a second word of the query.

```text
word(d)         in one segment and field variant: the largest contribution among the word's
                   alternatives that unit d holds
score(d)        the sum of its terms' contributions, with each word's alternatives adding
                   only word(d)
```

   * **The rarest form leads.** The impact of an alternative includes its own IDF. Thus a
     document that holds the rare surface form scores above a document that holds only the
     common stem. A document that holds the form several times keeps the term frequency of
     that form, but term frequency does not add across different forms.
   * **Words that share a token join.** Two query words that have an alternative in common
     count as one group. Thus the shared token is not counted twice, and the order of the
     words does not change the score.
   * **Only within a variant.** Different fields and different variants still add. Thus a
     match in an `exact` variant still adds to a match in a stemmed variant.
   * **Bounds stay upper bounds.** The skipping rules below still sum the bound of each
     term. The largest contribution of a word cannot exceed that sum, so
     [exactness](#why-the-result-is-exact) holds. Words with many alternatives prune less
     than is possible.
   * **Pair terms from two words** with alternatives are alternatives of each other in the
     same way.

### Alternative weight

A position can hold many alternatives that are not forms of one word, such as a range of
items that a producer indexes at one place in the text. A match at such a position tells
less about the document than a match at a position that holds only the matched token. But
each alternative is its own term, so without a weight the two matches score the same. The
`alternativeWeight` option of a text variant ([Schema](schema.md#field-options)) makes a
match at a position that holds several tokens count less:

```text
n               the count of tokens at a position of a document (1 to 64)
w(n)            1 / (1 + (log2(n) / log2(halfAt)) ^ steepness)
tf(t, d)        the sum of w(n) over the positions of unit d that hold t, in position order
pair weight     a pair position takes the lower weight of its two source positions:
                   w(max(n₁, n₂))
```

   * **One token weighs 1.** w(1) = 1, so a variant whose positions each hold one token
     scores exactly as without the option. `halfAt` is the count of tokens that weighs one
     half, and `steepness` sets how fast the weight falls around it. For example, with
     `halfAt` 20 and `steepness` 4.27, w is 1.00 at 2, 0.96 at 4, 0.75 at 10, 0.50 at 20,
     and 0.25 at 49.
   * **Term scores.** The builder puts tf into [impacts](formats/lexical.md#impacts).
     Length and idf do not change. Every build does this: a delta, a merge, and a rebuild.
     A pair variant takes the option of its source variant.
   * **Bounds stay exact.** The maximum impacts of the dictionary and of the skip tables
     come from the weighted impacts. A search adds impacts as before, so every rule of
     [why the result is exact](#why-the-result-is-exact) holds.
   * **Positions read at search time.** [Chunk scores](query.md#chunk-scores) and the
     [phrase rescore](#phrase-rescore) read positions, not impacts. They read the count of
     tokens at a position from the segment's
     [alternative counts](formats/lexical.md#alternative-counts-bsac), only for the units
     that they score. A segment without alternative counts, such as a segment built before
     version 0.10, gives each of its positions the weight 1.
   * **No change elsewhere.** [Match details](query.md#match-details) recover strength
     from impacts, so their strength agrees with the weight. Their proximity and order do
     not use the weight. Highlights show a match at a position of several tokens as
     before.
   * **Arithmetic.** The weight uses `log2` and `pow`, which are not correctly rounded in
     every runtime, as for [recency](#recency).

### Empty positions

A position in a document or a request can be an
[empty position](producers.md#empty-positions), which holds no token. It is not a word, so
it adds no term to the plan. The field length that BM25 normalizes by counts only the
positions that hold a token ([Impacts](formats/lexical.md#impacts)). Thus a producer can
add empty positions to its documents, and the scores of the variants that it sends stay
the same. Only the rules that measure distance count empty positions: the derived
[pair terms](#pair-terms) and [phrase rescore](#phrase-rescore).

### Pair terms

BM25 weighs a word by its rarity. Thus a phrase made only of common words, such as a
familiar saying, gets almost no weight: each of its words is in a large share of the
corpus. A passage that quotes such a phrase can then rank far outside the
[rescore window](#phrase-rescore), and a phrase rescore cannot reach a document that it
never examines. But two common words side by side are much rarer than either word alone.
Pair terms index such pairs as terms, so that lexical retrieval itself finds the passage.

The pair variant of a text field names a source variant of the same field in `pairsOf`
([Schema](schema.md)). The builder derives the tokens of the pair variant from the tokens
of the source variant. Producers never send them ([Producers](producers.md#validation)).

```text
common words   for each segment and pair variant: the source variant's tokens found in more
                  than commonShare of the segment's units (documents for a document-unit
                  field, chunks for a chunk-unit field); the maxCommonWords most frequent
                  of them, ties to the token that sorts first; recorded in the segment
                  entry's pairWords
pair(a, b)     the token that sorts first by UTF-16 code units, then U+0000, then the other;
                  so pair(a, b) = pair(b, a)
neighbors      two source positions that hold tokens, with only empty positions between them,
                  and at most maxEmptyBetween of those
indexed        in each value or chunk, for each two neighbors, for each combination (tᵢ, tⱼ)
                  of their alternatives with tᵢ ≠ tⱼ and at least one of them common:
                  pair(tᵢ, tⱼ), once per two neighbors, and all at one position; an empty
                  position has no alternatives, so it pairs with nothing
queried        for each segment g, with g's own common words: the distinct query words of the
                  source variant, u₀ … uₙ₋₁ in order of first occurrence, with no empty
                  positions; for each i < j, in that order, for each combination of their
                  alternatives that has two distinct tokens with at least one common:
                  pair(uᵢ, uⱼ), once
               when n > 8, only the pairs with j − i ≤ 3
```

   * **Scored like any term.** A pair variant stores no positions. Its postings carry
     impacts that BM25 calculates from its own df, tf, and lengths, where the length of a
     unit is its number of pair positions ([Impacts](formats/lexical.md#impacts)). Its
     weight is the variant's schema weight or the request's boost. Pair terms join the
     plan, the bounds, and the skipping rules exactly as other terms do. Thus the
     exactness argument below applies to them without change.
   * **Only pairs with a common word.** A pair of two rare words needs no help, because
     each word already has its own weight. Without such pairs, the pair variant stays
     small. A token repeated next to itself makes no pair.
   * **Any order matches.** A pair token ignores the order of its two words. A query pairs
     every two of its tokens, not only adjacent tokens. Thus a document that holds a
     phrase matches in whatever order the searcher types the words. Searchers frequently
     remember the word order of a phrase incorrectly, and pair terms still work when they
     do. A long query pairs only tokens that are near each other, so its pair count grows
     linearly with its length, not with the square of its length. Thus an empty position
     in a query does not stop its pairs: query pairs never need adjacent words.
   * **A gap in a document stops pairs, up to a limit.** Two words on the two sides of an
     empty position are not adjacent. By default, a document makes no pair term from them.
     A producer that puts an empty position between every two words, for example at each
     separator, sets `maxEmptyBetween` on the pair variant ([Schema](schema.md)) to the
     number of empty positions that it puts between two words of one phrase. A longer
     run of empty positions, such as the gap between two values, still stops every pair.
   * **Each segment has its own common words.** Which words are common depends on the
     documents. Thus each base segment, from a rebuild or a merge, derives its list from
     its own documents. A delta uses the list of the epoch's first base segment, so that
     its pair terms align with the pair terms of the base. If the base of a delta has no
     list for a pair variant, the delta indexes no pair terms for that variant. Every
     segment entry records the list with which it was built. A query makes the pair tokens
     of each segment from that segment's own list, because segments built at different
     times can hold different lists. Thus the plan lists pair terms per segment, as
     [the plan](#the-plan) specifies.

### Leaving common words to their pairs

The posting list of a common word is among the longest in its segment, and it tells the
least about which documents are important. A query for a saying uses most of its decode
time on the most common words of the saying. But the rank of the passage depends on how
those words occur together. When the pair terms of the query already cover such a word,
the request can leave the word to them.

```text
covered        in segment g, for a pair variant whose source variant has at least two
                  distinct query words: g's common words for that variant
left out       in pairs mode, a planned term of the source variant whose token is covered in
                  g and whose df, summed over the epoch's segments, is more than
                  commonWordsShare × the epoch's units
```

   * **On by default.** `commonWords` is `pairs` unless the request or the schema's
     `queryDefaults` says `score`. In `score` mode, every term is planned as above.
   * **Only the most common.** If the df of a covered word is at most `commonWordsShare`
     of the epoch's units, the word keeps its own term, because its list is short enough
     to be worth its cost. At a share of 0, every covered word is left out.
   * **The same choice in every segment.** The share is tested against epoch-wide counts,
     as [synonym weights](synonyms.md#scoring) are. Thus a document gets the same score
     whichever segment holds it. The share is a share of every unit in the epoch, so an
     index that mixes languages needs a lower share: a word that is common in one language
     is a small share of the whole.
   * **Only when a pair covers it.** A query with only one distinct token makes no pairs,
     so a common word that is alone is always planned.
   * **Exact matching keeps every word.** The [exact test](#exact-matching) needs the
     postings of each typed token. Thus a request that uses exact matching always scores
     common words.
   * **Still exact.** A term that is left out changes the query, not the algorithm. The
     plan holds fewer terms, and the bounds and skipping rules below apply to the plan as
     it is.

### Rounds 1 and 2

```text
bounds      ub(t) = (weight × maxImpact) / impactScale, times 1 + cap for a chunk-unit term
               when the breadth-bonus cap is greater than 0; a block's bound scales the same way
            P_g[i] as in the plan, over segment g's terms only
exhaustive  for each segment with more than 4,000 terms in the plan:
               round 1 reads every one of its posting lists whole, whatever its length;
               round 2 reads none of its postings; every one of its postings is scored,
               and none of its terms, blocks, or candidates is skipped or dropped below
round 1     read in full every posting list of at most 32 KiB; read only the head of longer lists
            read each segment's visibility data (the permission groups the claims name, found
               through the permission index; filter columns, tombstones; the index and the
               chunk map come from the segment metadata read in C3) if it is not cached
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
               not safely below θ, fetch the chunk-unit blocks covering its chunks that
               were not fetched; accumulate; recompute θ
final       drop any candidate whose bound is safely below θ, where its bound is its score +
               Σ ub of its segment's terms not yet applied to it, with its score taken
               times 1 + cap when a chunk-unit term is among them
```

A block "holds a posting of" a candidate when the candidate's ordinal is in the ordinal
range of the block. For a chunk-unit field, the ordinal of one of the candidate's chunks
must be in that range. The range starts after the last ordinal of the previous block, and
ends at the last ordinal of this block, inclusive. The skip table gives those ranges, so
the engine does not fetch the blocks to get them. The engine coalesces the blocks that a
round fetches from one list into as few ranged reads as their offsets permit.

Where the engine reads a list changes reads, never scores:

   * If a list is already cached whole, round 1 uses it whole, whatever its length. Thus a
     warm query does no pruning work for that list.
   * When round 2 needs at least half of the blocks of a list, it reads the list whole
     instead. One read costs about the same, and a cached whole list lets later queries
     use it whole.
   * The engine serves any block of a cached whole list from that list, without a read.

When round 1 leaves θ at 0, round 2 reads everything that round 1 did not read. This
occurs when every query term is common, or when few documents qualify. A deployment can
add a round that reads the highest-bound terms first, to raise θ before the other reads.
The extra round costs one more round of latency and saves bytes. It must obey the same
rules, so that it changes reads, never results.

### Why the result is exact

These rules keep lexical retrieval exactly equal to scoring every posting:

   * **Scores are positive sums in a fixed order.** Every contribution is positive, and
     every score is summed in plan order ([Arithmetic](#arithmetic)). Three results
     follow. A skipped posting, or a posting not yet read, can only make a score lower,
     never higher. A partial score is a lower bound on the final score, also after
     rounding. A fully scored document gets the same bits as in an exhaustive evaluation.
   * **θ is a safe threshold.** θ only increases as postings accumulate, because scores
     only increase. θ counts only documents that the engine can return: not tombstoned,
     passing filters and permissions, and collapsed to documents. Thus `depth` real
     results score at least θ, and a document whose final score is below θ can never be in
     the result depth. If θ counted ineligible documents, it could go above the true
     depth-th eligible score and prune results.
   * **Bounds stay within a segment.** Every posting of a unit is in a term of the unit's
     own segment. Thus a bound that sums only the terms of that segment still bounds
     everything that the unit can score. θ is one threshold across segments. A comparison
     of a segment's bounds with θ is sound for the same reason that it is sound in one
     segment: θ is a score that `depth` eligible documents already reach.
   * **Every comparison has the margin.** A bound is a sum taken in a different order from
     the score that it bounds, so rounding can put the bound slightly below that score.
     Every prune decision (non-essential terms, pruned blocks, and dropped candidates)
     requires the bound to be safely below θ. The margin exceeds the rounding error of any
     segment of up to 4,000 terms ([Arithmetic](#arithmetic)). A segment with more terms
     is scored exhaustively. A document whose score equals θ is never pruned. Thus the
     ordinal rule of the list breaks ties at θ as it breaks any other tie.
   * **Non-essential terms cannot introduce documents.** A document of segment g that is
     only in g's non-essential terms scores at most P_g[i], which is safely below θ. Thus
     the engine reads non-essential lists only for documents that it has already found.
     That shortcut applies to a segment only when every essential term of that segment was
     complete after round 1. If the essential blocks of a segment still arrive in round 2,
     they can give new documents of that segment, and the engine would miss the
     non-essential contributions of those documents. In that case, the engine treats every
     term of the segment as essential and prunes only block by block.
   * **Pruned blocks hold only units below θ.** Every posting in a pruned block belongs to
     a unit whose score is below θ, because the bound of the block plus everything else
     that the unit can get is safely below θ. For a document-unit field, a candidate that
     has a posting in a pruned block is below θ whether or not that posting is counted.
     Thus the final rule of round 2 drops the candidate, and no surviving candidate has an
     under-counted score. A candidate that is in the ordinal range of the block but has no
     posting there is not affected. For a chunk-unit field, the pruned chunks are left
     out of the maximum of their documents, and a document can still qualify through
     another chunk. If its best chunk was pruned, its true score is below θ. If its best
     chunk was not pruned, its maximum and its best chunk do not change.
   * **The breadth bonus scales the bounds and completes the counts.** With a positive
     cap, n(*d*) counts every matching chunk. Thus a chunk whose own score is below θ can
     still raise the multiplier of its document. Three rules keep the result exact. First,
     every chunk-unit bound is multiplied by 1 + cap, the most that the multiplier can
     add. Thus a pruned block still holds only units that cannot reach θ by themselves.
     Second, a candidate with unread chunk blocks can gain postings and multiplier, so its
     bound also takes its partial score times 1 + cap. Third, a pruned block can hold a
     weak chunk of a document that survives through a stronger chunk. For this reason,
     round 2B reads every unread chunk block of every candidate that can still reach θ.
     Each returned document then has the exhaustive n(*d*), and thus the exhaustive score.

### Prefilters

Two mechanisms keep the eligibility checks cheap. A mechanism must never exclude a
document that the exact checks allow:

   * **The permission index.** A query reads only the permission groups that the caller's
     claims name. It evaluates the predicate one time for each distinct audience in those
     groups. It then unions the bitmaps of the satisfied audiences into a visibility
     bitset, so that the collector tests one bit per candidate. The bitset is exact, not
     an over-match: it equals the predicate on every document
     ([Permissions](formats/permissions.md#computing-visibility)).
   * **Indexed keyword filters.** **Planned, not built:** this mechanism. A keyword field
     marked `indexed` has postings under `{field}.kw`. But no filter reads those postings
     yet, and every filter checks its column for every candidate. In
     the design, a selective `anyOf` filter drives candidate generation from those
     postings instead ([Fast values](formats/fast-values.md#indexed-keywords)).

**Planned, not built:** a read of indexed keyword postings in round 1, with the other
posting lists of the query, to drive the candidates of a filter. These postings store
impact 1, are not part of the plan, and would never contribute to a score. They would
decide only which documents the filter check must examine. The filter check would still
decide eligibility.

## Vector retrieval

### The idea

The rows of the vector field are stored in partition order. Each row has a 1-bit sign
signature, an int8 rescore copy of its leading dimensions, and a row map entry that gives
its document and chunk ([Vector formats](formats/vectors.md)). The engine does these
steps:

   1. It compares the query with the centroid of each partition.
   2. It probes the nearest partitions until it has scanned sufficient rows.
   3. Among the rows of eligible documents, it keeps a large oversample of the nearest
      signatures.
   4. It rescores those rows with int8 dot products.
   5. It folds each rescored row into its document.

The **scan target** controls recall and latency: when the engine scans more rows, it finds
more of the true nearest neighbors and uses more time. The scan target is a query-time
setting, so a deployment can tune it without a rebuild.

### The algorithm

```text
share      = this segment's rows / the epoch's rows for the field
oversample = min(rows, max(depth, ⌈vectorOversample × depth × share⌉))
rank partitions by dot(int8 query over all dims, int8 centroid) descending, ties to the
   lower partition (by Hamming(query signature, centroid) ascending for a directory of
   centroid signatures)
probe partitions in that order until their row counts sum to
   max(6 × oversample, ⌈vectorScanTarget × share⌉)
   (a field with no partition directory is scanned flat: every row)
scan probed rows, skipping every row whose document (by row map) is not eligible(d);
   keep the oversample rows nearest by Hamming distance, ties to the lower row, and at
   most vectorRowsPerDocument rows of any one document
rescore those rows: dot(int8 row, int8 query) / 127²
fold each row into the document collector by row map (max per document; best chunk kept),
   then, with vectorBreadthDecay > 0, add the breadth bonus
reads: read the probed rows' row map entries with their signatures, in the same round, never
       the whole row map; merge probed binary ranges at most 64 KiB apart, probed row map
       ranges at most 8 KiB apart, and int8 rows at most 32 KiB apart (16 KiB in a local
       copy) into one read; never load a whole matrix or row map into memory (a local
       replica may answer these reads from whole copies on disk)
```

   * **Ineligible rows never take a place.** The engine skips a row before the Hamming
     selection if its document is tombstoned, fails a filter, or is not visible to the
     caller. Thus such a row cannot push an eligible row out of the oversample.
     Eligibility uses the visibility data fetched in round 1, which arrives with the
     probed signature ranges. The probe set still counts every row of each partition, so
     it depends only on the epoch and the request.
   * **One document cannot fill the oversample.** The oversample counts rows, and a long
     document can have many rows near the query. Thus the selection keeps at most
     `vectorRowsPerDocument` rows (4 by default) of each document. A row past that limit
     gives its place to the next nearest row. Without the limit, a small number of
     documents could fill the oversample, and the vector list would hold fewer documents
     than its depth. The limit is more than one row because the nearest row by Hamming
     distance is not always the best row of the document after the int8 rescore.
   * **The query signature** has bit *i* set when component *i* of the query vector is ≥
     0, which is the rule that the builder also uses. **The int8 query** is the leading
     `rescoreDims` components (the manifest stores the value as `i8Dims`). Each component
     is multiplied by 127, then divided by the norm of those components, then rounded half
     away from zero, and then clamped to −127…127, in that order. The builder quantizes
     rows in exactly the same way
     ([int8 rescore matrix](formats/vectors.md#int8-rescore-matrix-bsvq)). The partition
     probe uses a second int8 query, quantized in the same way over all `dims` components,
     because the centroids have all of them. The engine rejects a query vector that has a
     non-finite component (NaN or ±∞).
   * **The defaults** are a scan target of 48,000 rows (`queryDefaults.vectorScanTarget`)
     and an oversample factor of 8 (`queryDefaults.vectorOversample`). The arithmetic is
     as follows. At the default depth of 100, the oversample is 800 rows and 6 × 800 =
     4,800, so the scan target governs. At a depth of 1,000, the oversample is 8,000 rows
     and 6 × 8,000 = 48,000, which is equal to the default target. A scan of 48,000
     signatures of a 1,024-dimension field reads 48,000 × 128 = 6,144,000 bytes. A rescore
     of 800 rows of 256 int8 dimensions reads 204,800 bytes. A larger oversample factor
     rescores more rows and, through the probe target, can scan more rows.
   * **Weighted screening** is another way to choose the rows to rescore. See
     [Weighted screening](#weighted-screening).
   * **Segments share the budgets.** Each segment has its own vector files. Thus the
     algorithm above runs one time per segment, with the `rows` and partitions of that
     segment, and the rescored rows of all segments fold into one collector. The
     oversample and the scan target belong to the epoch. They are divided among segments
     by each segment's share of the field's rows. Thus a base split into many segments
     costs a query about as much as one segment. Each segment still keeps at least `depth`
     rows, so the best rows of a segment are never cut. Delta segments are usually below
     the schema's `minRows` and are scanned flat. The slices of a large rebuild or merge
     are partitioned when the full batch reaches `minRows`
     ([bounded memory](builder.md#bounded-memory)).
   * **The vector score** of a document is the maximum int8 similarity over its rescored
     rows, unless the breadth bonus below adds to it. The row with that maximum gives the
     vector best chunk of the document. A document has no vector best chunk when the chunk
     index in the row map is `0xFFFFFFFF`, which is a vector that belongs to the document
     itself. When several rows of a document share the maximum, the lower row gives the
     best chunk.
   * **The breadth bonus** lets a document with several close rows outrank a document with
     one closer row. With `vectorBreadthDecay` (*r*) above 0, a document scores s₁ + *r* ×
     (s₂ − *f*) + *r*² × (s₃ − *f*) + …, over its rescored rows from most similar to least
     similar. A row at or below *f* adds nothing. The value of *f* is 0 for the request's
     `vector` list. For a similarity vector, *f* is the floor of the vector. Thus the
     [similarity bonus](#similarity-scoring) of that score is each row's own bonus above
     the floor, decayed, and the floor test still depends on the best row alone. In the
     below-floor fallback, the other rows still count only above the floor. The rows are
     the rows that the selection kept, so `vectorRowsPerDocument` bounds the bonus, and a
     long document cannot gain without limit. The best row still gives the best chunk. The
     default, 0, scores a document by its best row alone. Word fields have their own form,
     `collapse.breadthBonus` ([Schema](schema.md)), which counts matching chunks,
     because a word match has no similarity to weigh.
   * **Ties are broken deterministically.** Hamming ties go to the lower row number in the
     segment, whatever the source of the scanned bytes. Partition ties go to the lower
     partition. Equal similarities in a document go to the lower row. The vector list then
     orders documents by score and index-wide ordinal, as specified below.

Vector retrieval is approximate by design: a row in an unprobed partition, or outside the
Hamming oversample, is never rescored. But vector retrieval must be deterministic. The
probe set, the oversample, and the rescored rows depend only on the epoch and the request.
They never depend on read timing, caching, or coalescing.

### Weighted screening

A Hamming distance counts each component of the query the same, but a large component
changes the similarity more than a small one. With the request's `vectorScreening` set to
`weighted`, the engine uses the size of each query component, and the stored signatures
stay the same:

```text
u_i      = round(7.5 × (q_i / max|q| + 1))            4 bits, from 0 to 15
plane k  = bit k of every u_i, k from 0 to 3
distance = Σ 2^k × Hamming(row signature, plane k)
```

The lowest distance is exactly the highest dot product of the row's signs with the query
in 4-bit steps. All of the values are integers, so the order is deterministic. For a field
of more than 4,368 dimensions, the engine drops the lowest bits of each distance, so rows
with almost equal distances can tie.

Only some of the probed rows get this distance. Plane 3 holds the signs of the query, so
the Hamming distance to plane 3 alone is a cheap first test. The engine calculates the
full distance for the fifth of the probed rows that are nearest by that test, or for two
times the budget if that is more. If `vectorRowsPerDocument` then leaves fewer rows than
the budget, the engine calculates the full distance for all of the probed rows.

This mode also changes the budget. The engine scans all segments first. Then it keeps the
⌈`vectorOversample` × depth⌉ rows with the lowest distance in the whole epoch, ties to the
lower segment and then the lower row. No segment has a minimum number of rows. Thus an
index with many segments rescores the same number of rows as an index with one. Each
segment probes its share of max(6 × that budget, `vectorScanTarget`) rows, also with no
minimum. The eligibility test, `vectorRowsPerDocument`, and the int8 rescore do not
change.

The published RaBitQ method also compares a query of 4-bit components with 1-bit rows
([Gao and Long, 2024](https://arxiv.org/abs/2405.12497)). Quarry's rows have no rotation,
centroid, or correction factor, so Quarry's distance has no error bound.

## The collector

Every candidate goes through the collector. The collector keeps a list of the best
documents found so far, keyed by document. For each document, it keeps the aggregate
score, the best-evidence chunk, and the eligibility result.

   * **Each list has its own collector.** The lexical list and the vector list are
     collected separately and fused afterward. Eligibility is checked one time per
     document, and both lists share the result.
   * **Collapse occurs during collection.** Chunk matches fold into their documents as
     they are collected. The collector never truncates a chunk-ranked list afterward. This
     rule guarantees `depth` distinct documents.
   * **Eligibility comes before insertion.** A document enters a list only if it is
     eligible. A vector row of an ineligible document is skipped before the Hamming
     selection:

```text
eligible(d)     not tombstoned, passes every filter, and visible(d)
```

The tombstone check reads the tombstone bitmap of the segment
([Tombstones](formats/tombstones.md)). Filters read fast-value columns
([Fast values](formats/fast-values.md)). `visible(d)` is the schema's permission
predicate, which is `subset-match` by default. The predicate is evaluated against the
caller's claims, which are compiled one time per query
([Permissions](formats/permissions.md)). An index without a permission field treats every
document as visible. All three checks use data fetched in round 1 with the other
visibility data of the segment.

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
place on both lists is worth 2/61 ≈ 0.0328. Only the first `depth` documents of each list
are fused, so the fused list holds at most 2 × `depth` documents.

RRF needs no score calibration and no tuning for each index. This is important when one
engine serves many indexes with different corpora. BM25 totals change with query length
and corpus statistics, and vector similarities change with the embedding model. But ranks
have the same meaning everywhere.

**Normalized scores.** Ranks also discard the distance between two documents: the second
document of a list earns almost as much as the first, however much weaker its match is.
With `fusion.method` set to `minMax` or `zScore`, each list credits a document by its
score instead. The score is rescaled over the documents that the list contributes to
fusion:

```text
minMax          credit(d) = (score(d) − lowest) / (highest − lowest)
zScore          credit(d) = (score(d) − mean) / standard deviation
fused(d)        = Σ over lists holding d of weight × credit(d)
```

A list whose scores are all equal gives every document a `minMax` credit of 1 and a
`zScore` credit of 0. A list that does not hold *d* still contributes 0. Thus, under
`zScore`, a document below the mean of a list scores lower than a document that the list
never found. The scale of a fused score then depends on the method. This is important for
anything added to the fused score, such as [similarity bonuses](#similarity-scoring) and
[field matching](#field-matching). [Exact words first](#exact-words-first) always credits
its word list by rank, with every method, because the order of that list is not a score.

**Share of the best score.** The normalized methods compare a document only with the other
documents of its list. Thus the best document of a list earns the same credit when it
matches well and when it matches badly. With `fusion.method` set to `scoreShare`, each
word list credits a document by its score divided by the most that the query can score in
one field. The credit is absolute: it is from 0 to 1, as a similarity is, and it has the
same meaning for every query.

```text
term ceiling    for a planned term of the list's own tokens (field variant f.v, token t):
                   the largest (weight × maxImpact) / impactScale among the epoch's segments
word ceiling    in f.v: the largest term ceiling among the alternatives of the word
                for a pair variant: the largest term ceiling among the pair terms of
                   uᵢ and uᵢ₊₁, two consecutive distinct words of its source variant
field ceiling   for a field f of the list: Σ of its word ceilings, over its variants in UTF-8
                   byte order of variant name, and in a variant over the words in order of
                   first occurrence
ceiling         the largest field ceiling among the fields of the list
share(d)        max(0, min(1, score(d) / ceiling)); 1 when the ceiling is 0
scoreShare      credit(d) = share(d), or share(d) ^ shareExponent when shareExponent is not 1
                vector list: the same, with score(d) = v(d) and a ceiling of 1
fused(d)        = Σ over lists holding d of weight × credit(d)
```

   * **The best field, not every field.** The ceiling is the score of a document that
     holds the query as a phrase in its most-weighted field, with each term at its maximum
     impact. Variants of one field add, because a field that holds a word holds it in each
     of its variants. Fields do not add. Thus a document that holds every word in the best
     field earns almost the full weight. A match in a second field, or a
     [breadth bonus](#document-and-chunk-scores), moves the document toward the limit of
      1. The same match in a field of a quarter of the weight earns about a quarter.
   * **Pair terms.** The ceiling counts only the [pair terms](#pair-terms) of consecutive
     words, because one document can hold all of those at one time. The other pair terms
     of the query still add to scores. A query whose words are all
     [left to their pairs](#leaving-common-words-to-their-pairs) thus keeps a ceiling
     above 0.
   * **What is not counted.** Synonym terms are not in the ceiling. A term that no segment
     holds, or that the plan leaves out, adds nothing, because no document can score with
     it.
   * **One ceiling for each list.** The ceiling is the largest among the segments. Thus
     the credit of a document does not depend on which segment holds it. The lexical list,
     the exact list, and each [extra word list](#extra-word-lists) have their own
     ceilings, from their own fields, tokens, and weights. The ceiling comes from the
     dictionary entries that the plan already holds, so it adds no reads.
   * **The exponent.** `fusion.shareExponent` changes the shape of the credit. A value
     above 1 decreases the credit of weak matches more than that of strong matches. A
     value below 1 does the opposite. The value depends on the corpus, so the default is
     1.

**Best chunk.** Each list can give a document a chunk: its lexical best chunk
([Document and chunk scores](#document-and-chunk-scores)) or its vector best chunk
([Vector retrieval](#the-algorithm)). A list gives no chunk when no chunk of the document
has c(*x*) > 0, or when the vector row belongs to the document itself. The best chunk of a
document is the chunk from the list that ranks the document best, among the lists that
give it a chunk:

   * Its lexical best chunk, if only the lexical list gives a chunk, or if its lexical
     rank is better than or equal to its vector rank
   * Its vector best chunk, if only the vector list gives a chunk, or if its vector rank
     is better

A list that gives no chunk never removes the chunk of another list. Thus a document that a
document-unit vector field ranks first keeps the chunk that its words matched. A document
has no best chunk only when no list gives one.

An [extra word list](#extra-word-lists) gives its own lexical best chunk, from its own
fields. On equal ranks, the earlier list gives the chunk: the lexical list, the exact
list, the vector list, and then the extra word lists in request order.

The [phrase rescore](#phrase-rescore) reads the best chunk. A response does not give the
best chunk: the chunks that a hit shows come from [chunk scores](query.md#chunk-scores).

## Similarity scoring

Rank fusion gives the first document of a list full credit, however weak its match is. A
query with no close neighbor still has a nearest neighbor, so a weak vector match can
displace a strong keyword match. The request's `vectors` score a document by its
similarity instead. They can search several vector fields, each with its own weight and
floor:

```text
similarity      for each vector field, for each document with similarity s >= floor:
                   fused(d) += weight × (s − floor) / (1 − floor)
```

A document below every floor is not a candidate through vectors. Bonuses from different
fields add, and the `vector` of a document in the response is its most similar field.
Weights and floors depend on the embedding model and the corpus, so the engine has no
defaults for them. A request names them, or the `similarity` of the vector field in the
schema does. The bonus adds to every other score of the document, so the caller chooses a
weight that suits the scale of those scores.

**A missing vector.** A document with no row in a vector field, such as a document with no
body text in a field of body chunks, earns no bonus from that field. It then loses to
documents that have the field, however well it matches otherwise. With
`missing.fallbackField`, an entry of `vectors` scores such a document by its similarity in
another field of the request's `vectors` instead:

```text
no row          the document has no row in the entry's field: for a document-unit field, it
                   sent no vector for the field; for a chunk-unit field, none of its
                   chunks sent one (it has no chunks, or none with the field)
fallback        for each document d with no row, in the fallback field's list, at or above
                   the entry's floor: fused(d) += weight × (s − floor) / (1 − floor)
                   with the entry's own weight and floor, and s its similarity in the
                   fallback field, as the fallback list scored it: with
                   vectorBreadthDecay above 0, its further rows add above the fallback
                   entry's floor, not this entry's
```

   * **Row counts tell.** The vector search finds only near rows, so it cannot tell a
     document with no row from a document with far rows. The field's `rowCounts`
     ([Schema](schema.md#field-options)) keeps the count, and a segment built without it
     gives no fallback.
   * **From the fallback's own list.** The fallback reads the documents that the fallback
     field's entry already found, with that entry's query vector, depth, and `filters`.
     Thus it reads no vector rows, only the row count column. A document that the fallback
     list did not find earns nothing.
   * **Both bonuses add.** The fallback entry still gives its own bonus, with its own
     weight. The fallback adds the bonus that the missing field would give.

**A filtered bonus.** An entry of `vectors` can give its bonus to some documents only. Its
`filters` have the language of the request's `filters` ([Query](query.md#request)), but
they apply to the entry's bonus only:

   * **Retrieval of the entry only.** The entry searches its field among the documents
     that pass the request's filters and its own. The other lists of the request do not
     change.
   * **No bonus, same place.** A document that fails the entry's filters earns no bonus
     from the entry. It keeps every other credit, from words and from the other entries. A
     document that only this entry would find is not a candidate.
   * **The fallback too.** A fallback bonus is the entry's bonus, so the entry's filters
     apply to it. The fallback entry's own filters apply too, because the fallback reads
     its list.
   * **Field absent, or value in a set.** With `orMissing`, a filter also passes a
     document with no value in its field. Thus, to give the bonus only to documents whose
     `key` is `a`, `b`, or `c`, and to every document with no `key`:
     `{ "field": "key", "anyOf": [ "a", "b", "c" ], "orMissing": true }`.
   * **Cost.** The entry's filters read the same fast-value columns as the request's
     filters. An entry with no filters works as before.

**Below every floor.** A query can match no word and have no document at any floor. A
misspelled one-word query is an example. With `fusion.belowFloor` set to `drop`, the
default, such a query returns nothing. With `nearest`, three things occur for this query:

   * The floor of every vector field counts as 0.
   * Up to `depth` documents per field become candidates, with a bonus of `weight` ×
     similarity.
   * The response says `belowFloor: true`.

This fallback is off unless it is asked for, because the application decides whether a
distant match is better than an empty page.

## Field matching

A searcher frequently types a title or name almost as it is written. Word scoring rewards
each word independently, so a long field that holds the same words can outrank the short
field that the searcher meant. Phrase rescoring rewards words that occur together, and a
long field also has them together. Only a comparison of the query with the whole field
tells the two fields apart. Each entry of the request's `fieldMatch` does that comparison
for a field that the caller names:

```text
similarity      s = 2 × shared / (query words + field words)
                counting distinct words of the entry's variant, in any order; a query word is
                shared when the field holds any of its alternatives, and shared is at most
                the smaller count; an empty position is no word on either side
bonus           when s >= minSimilarity:
                   fused(d) += weight × (s − minSimilarity) / (1 − minSimilarity)
                when minSimilarity is 1 and s is 1:
                   fused(d) += weight
```

The comparison counts shared words in both directions. Thus a missing or wrong word
decreases the similarity but does not end it, and a field with many other words scores
low. The field is treated as one set of words, across all its values. The bonus applies to
the top `phrase.window` candidates, which are the candidates that it can still move. It
applies after phrase rescoring and before recency.

A variant used this way needs `wordCounts: true` in the schema, on a document-unit field.
That setting keeps a column of the distinct word count of each document. A change to it
needs a rebuild. A segment built without it earns no bonus. Weights and minimums depend on
the corpus, so the engine has no defaults for them. `queryDefaults.fieldMatch` sets them
one time for an index.

## Keyword matching

Some values must match whole or not at all: a product code, a citation, a reference. A
keyword field with `indexed: true` keeps postings for its exact values, and each entry of
the request's `keywordMatch` reads them. A document that holds any value in `anyOf`
becomes a candidate if it is not one already. It gains `weight` one time, however many of
the values it holds. Each entry gives its weight to each candidate that holds a value, and
adds at most `depth` documents that nothing else found, in index order. Values match
exactly, so the caller normalizes them the same way when it writes and when it queries.

## Extra word lists

The main word list ranks every searched field together. Thus a short field that holds
every word of the query can rank below fields that hold some of the words many times, and
fall outside `depth`. Each entry of the request's `wordLists` adds one more lexical
retrieval, of the fields that the entry names, and fuses it as one more list. An entry can
do these things:

   * Rank one field alone, such as a title, or a field of phrases that editors chose.
   * Keep only the documents that hold every word of the query.
   * Keep only the documents with a value that holds the query's words and no other words,
     such as a title or a chosen phrase that equals the query.
   * Rank the documents that pass its own filters. With one entry for each category, one
     request returns the best documents of each category.

```text
tokens          the request's tokens, of the entry's variants (every variant by default)
weights         the entry's boosts, or else the request's boosts, or else the schema's weights
eligible        eligible(d) for the request, and d passes each of the entry's filters
words           for an all-words entry: one word for each position that holds a token in any
                   of the entry's variants; its forms are the tokens of that position in
                   each variant, with their alternatives
holds           d holds a word when any field of the entry, in d or in any chunk of d, holds
                   any form of the word in the variant of that form
holders         for an all-words entry: the documents that hold every word
                for an exact entry: the documents d for which, in some field f of the entry
                   and some variant v of the entry with wordCounts, one value of f.v holds
                   every distinct query word of v and has as many distinct words as v has
list            a lexical list of the entry's fields, tokens, and weights: the eligible
                   documents (for an all-words entry, only holders) by s(d) descending, then
                   index-wide ordinal ascending
gate            with maxHits: when more than maxHits documents are in the list, the list is
                   empty
kept            the first depth documents of the list
rarity          1 by default; for an all-words entry with rarityWeighted:
                   idf(n, N) / idf(1, N), where idf(x, N) = ln(1 + (N − x + 0.5) / (x + 0.5)),
                   n is the number of holders in the index as stored, whether or not they
                   are eligible, and N is the number of documents in the epoch's segments
fused(d)        += (weight × rarity) × credit(d), where credit(d) is that of the request's
                   fusion.method, and a credit by rank uses the entry's rrfK
```

   * **A list like the main one.** [Lexical retrieval](#lexical-retrieval) builds each
     list, with its own plan, bounds, and θ at its own depth. Thus the list is exact, as
     the main list is. Synonyms, pair terms, and the request's
     [word rules](query.md#word-rules) apply to it as they apply to the main list.
   * **All words.** The variants of an all-words entry give the words. Position *i* of
     each variant is a form of word *i*, as an entry of `requiredAny` lists the forms of
     one word. Thus each of those variants must have the same number of positions. A
     request whose variants do not agree, such as a variant that leaves words out, names
     the variants to use. An [empty position](#empty-positions) in every variant is no
     word. Each word can be in a different field of the entry. Synonyms do not count,
     because the rule is about the words themselves. An all-words list scores every term:
     it never leaves a [common word](#leaving-common-words-to-their-pairs) to its pairs,
     so that each holder has a score.
   * **Exact values.** A field can hold several values, such as the titles or chosen
     phrases of one document. The producer separates them with
     [empty positions](producers.md#empty-positions), and the engine never sees the other
     words of a value. Thus the boundary and the word count of each value must come from
     the build: the variant's `valueGap` ([Schema](schema.md#field-options)) names the
     shortest run of empty positions that ends a value, and the builder records the first
     position and the distinct word count of each value
     ([value spans](formats/fast-values.md#value-spans)). A variant with `wordCounts` and
     no `valueGap` is one value. A query word is held when the value holds any of its
     alternatives, so the test compares tokens, not text, and works the same for a
     language without spaces. Each query word needs a position of its own in the value, so
     two query words that are alternatives at one position cover one word of the value. A
     variant without `positions` cannot tell this, so there such query words count as two
     words. Also, a value that repeats one position's alternatives gives each of those
     query words its own position: the query `["solar","sun"]` matches the value
     `[["solar","sun"],"panels",["solar","sun"]]`, which has two distinct words. A segment
     built without the column holds no exact match. The list scores its holders as an
     all-words list does, and `rarityWeighted` counts them.
   * **The gate.** A match in a short field says much when few documents have it, and
     little when thousands have it. With `maxHits`, a list that more than `maxHits`
     documents qualify for adds nothing. The gate counts eligible documents, so it can
     open for one caller and not for another. It counts beyond the entry's `depth`.
   * **Rarity.** The gate is all or nothing. `rarityWeighted` scales the credit of the
     list instead: it treats the match of every word as one term, with the number of
     holders as its document frequency. The scale is the IDF of that term, as
     [impacts](formats/lexical.md#impacts) calculate it, divided by the IDF of a term that
     one document holds. Thus it is 1 when one document holds every word, and it decreases
     toward 0 as more documents do. The count is of the index as stored. Thus the scale
     does not depend on the caller or on a filter. An entry can use the gate, the scale,
     or both.
   * **Reads.** An all-words entry reads the postings of each word whole, in the fields of
     the entry, as a [word rule](query.md#word-rules) does. An exact entry also reads the
     word count or value span column of each variant that it tests, and, for a variant
     with a `valueGap`, the positions of its words in the documents that have a value of
     the right size. An entry with filters reads the fast-value columns of its own
     filters. The lists run in the same rounds as the main list.

## Exact words first

`exactFirst` sorts exact matches before everything else. Thus, when a searcher misspells a
word, a vector match that holds what the searcher meant can never rank before a document
that holds the typed words. The `match` mode `exactWordsFirst` keeps that order in the
word results only:

```text
word list       lists = lexical, exact, each with weight 1
                fused(d) = reciprocal rank fusion of those lists
                the top `phrase.window` documents gain the phrase bonus
                order = exact matches first, then every other document, each by score
                keep the first `depth`; documents still tied keep the index's order
final           fused(d) = lexicalWeight / (rrfK + rank in the word list)
                         + the credit of each extra word list
                         + the bonus of each of `vectors`
```

The two inner lists have fixed weights of 1. These weights only set the scale of the lists
against `phrase.weight`. The phrase bonus is applied inside the word list. Thus a document
that holds the query's words together moves up that list, and does not earn a bonus on the
final scale. This mode accepts `vectors` and rejects `vector`.

### Unknown words

A query word that almost no unit holds is usually a misspelling, a name with a different
spelling, or a word of another language. Word matching then favors documents that hold
only the other words of the query, while the embedding can still recognize the meaning.
With `fusion.unknownWord`, in any match mode, a query with such a word uses other weights:

```text
unknown         a word of the named variant whose most common alternative's units across the
                searched fields, in all segments, number fewer than maxUnits
weights         the lexical and exact lists: unknownWord.lexicalWeight
                each extra word list: its own weight, as always
                vector: unknownWord.vectorWeight, if given
                each of vectors: its unknownWordWeight, if given
```

The caller chooses the variant. A loosely analyzed variant treats a word as known when any
of its forms is known. A strictly analyzed variant does not. Common words count even when
the query leaves them to their pairs. A variant for which the request sends no tokens
never triggers the rule.

The count comes from the dictionary. Thus the rule adds at most dictionary reads, which
the other planning of the query usually shares. The rule counts the index as stored, not
what the caller can see. Thus a word that only documents hidden from the caller hold still
counts as known.

## Exact matching

### The idea

Some searchers want what they typed, not what it could mean: the words in their own
spelling before stemmed forms, synonyms, and semantic neighbors. A larger weight for an
exact variant than for a loose variant gives a preference, but only a soft preference. A
document with many strong loose matches still outranks a document that holds the typed
words one time, and vector similarity fully ignores spelling. When the searcher asks for
it, the request's `match` makes the preference a guarantee: it sorts documents into two
tiers before score.

A text variant declared `exact` in the schema carries tokens in the searcher's own
spelling (typically lowercased surface forms). A pair variant is exact when its source
variant is exact.

A document is an **exact match** when every word of every exact variant for which the
request sends tokens is present in that variant of at least one searched field. An empty
position is no word, so it needs no match. The word can be in the document itself or in
any of its chunks. A word with alternatives is present when any of them is present. Each
word is tested independently: one word can be in one field and another word in a
different field, or in a different chunk, and the document still matches. The test uses
only the tokens that the request sent, so the derived tokens of a pair variant never count
toward it. Exact matching is a test of presence, so it never changes a score.

### Rules

```text
loose           the default; no tiers
exactFirst      lists = lexical (all tokens), exact (only exact variants' tokens), vector
                fused(d) += lexicalWeight / (rrfK + exactRank(d)) for the exact list
                order = exact matches first, then every other document, each by score
exact           tokens = only exact variants' tokens; the vector is ignored
                order = exact matches first, then documents holding some exact token
```

   * **`exactFirst`** keeps everything that a loose search finds and adds a third list: an
     exact-only lexical retrieval to the same depth. Thus an exact match that a loose
     ranking leaves below `depth` is still a candidate. The exact list also adds to the
     fused score, as the other two lists do.
   * **`exact`** searches only exact variants, with no vector list, so loose matches never
     appear. Its tiers put documents that hold every typed word before documents that hold
     only some.
   * **Candidates only.** The test runs on the fused candidates, at most `depth` documents
     from each retrieval list. Thus an exact match is guaranteed a place in the first tier
     only when one of the lists keeps it. A document that holds every exact token scores
     at least as well on the exact list as a document that holds a subset of them with the
     same frequencies. Thus the exact list ranks such documents early.
   * **The tier sorts before everything else** in the final order. The phrase bonus and
     the recency multiplier change scores in a tier and never move a document across a
     tier. Pins still place documents at their requested ranks.
   * **Reads.** For each exact token, the test reads only the posting blocks that can hold
     the units of a candidate. It reads them in one round (E) between rounds 2 and 3
     ([Query execution](query.md#rounds)). A list already in memory is used whole.

## Phrase rescore

### The idea

Positions record where each token is in a field. A document in which the query's tokens
occur close together is more likely to be what the searcher meant than a document in which
they are scattered. To check positions for every matching document, the engine would have
to read the positions of every term. A check of the top fused candidates is cheap and, in
practice, equally effective, because a phrase match rarely lifts a document from deep in
the list into the top results.

The exception is a phrase made of common words: lexical scoring alone can leave a document
that holds it far below the window. [Pair terms](#pair-terms) lift such documents into the
window. Thus phrase matching is a rescore of a fixed window. It only adds score. It never
filters.

The request's `phrase.mode` selects one of two rules:

   * **`adjacent`** rewards each pair of neighboring query tokens that occurs as
     neighbors, in the typed order, in the document.
   * **`proximity`**, the default, rewards every pair of query tokens by how close
     together the pair occurs, in either order. It gives a smaller share of the bonus to
     query neighbors that occur as exact in-order neighbors.

The adjacent rule promotes documents that contain the words in the order that the searcher
typed them. Thus a searcher who types the words of a phrase in a different order promotes
the wrong documents, and the document that holds the phrase in its real order earns
nothing for it. The proximity rule tolerates order, as established engines and the
research on term proximity ranking do. It keeps a smaller in-order bonus so that an exact
phrase still outranks the same words in a different order. For these reasons, proximity is
the default. For the stricter rule, an index sets `queryDefaults.phraseMode` to
`adjacent`.

### Rules

```text
phrase          for each d in the top `window` by fused score (only these can gain a bonus):
                   fused(d) += the bonus of the request's phrase.mode, below
```

   * The window defaults to `queryDefaults.rescoreWindow` (100), and the weight defaults
     to `queryDefaults.phraseWeight` (0.032). Both have the bounds that
     [Request](query.md#request) gives. The weight is the largest bonus that either mode
     can add. The default weight is about twice the fused value of one first-place rank
     (1/61). This is sufficient for a document that holds the query's words together to
     pass several documents that only contain them. Deployments tune the weight against
     judged relevance data.
   * Only the searched fields of the request count: a field outside `fields` never earns a
     phrase bonus, even when it has positions.
   * Phrase rescore runs only when `phrase.enabled` is true and the mode gives at least
     one pair. Ties in fused score at the edge of the window break by the rules of the
     final order below, so the window is well defined.
   * Positions are 0-based [token position](producers.md#token-positions) indexes in one
     field value, or in one chunk for a chunk-unit field. A word with alternatives
     occupies every position that holds any of them, in the query and in the document, so
     alternatives add no distance. By default, an
     [empty position](producers.md#empty-positions) is a position, so it adds one position
     of distance. Two tokens co-occur only in one value or one chunk, never across a chunk
     boundary.
   * **Empty positions between words.** With `phrase.maxEmptyBetween` = k above 0, both
     modes count a distance in steps of up to k + 1 positions, in every searched field. In
     the query, two words with at most k empty positions, and nothing else, between them
     are neighbors. In a document, a step does not read what is between its two
     positions, because positions record no emptiness: a word between two others costs
     the same as an empty position. Thus the option is for texts that have the same
     number of empty positions, k, at every boundary between two words, such as a text
     with an empty position at each separator. With k = 1, such a text gets the
     distances of a text with none. A text that has empty positions only at some
     boundaries, such as at punctuation, gets its other distances divided by k + 1.
   * **Only the best chunk counts.** For a chunk-unit field, both modes look only in the
     best chunk of the document ([Fusion](#fusion)), which is the chunk where the query's
     words matched best. For a document with no best chunk, both modes check every chunk.
     Judged relevance data ranks better with this rule than with the best pair in any
     chunk. The bonus does not read the top chunk of the
     [chunk scores](query.md#chunk-scores), which a result shows. In a test, reading the
     top chunk changed almost no order, and reading it would score the chunks of every
     document of the window.
   * **Alternative weights.** In a variant with an
     [alternative weight](#alternative-weight), each credit of two positions below is
     taken times the lower weight of the two. Adjacent mode credits a pair with the
     largest share(f) × lower weight among the in-order neighbors of the pair. In each
     field, proximity mode takes the largest lower weight × 1 / (1 + cost) among the pairs
     of positions with a cost below `phrase.maxGap` as prox(f) / share(f), and the largest
     lower weight among in-order neighbors as the in-order credit. With each weight 1,
     both modes give the bonuses below.
   * **Field weights.** By default, a phrase earns the same bonus in every field. With
     `phrase.fieldWeighted`, both modes multiply the credit of a pair by the share of the
     field where the pair matched. That share is the weight of the field variant
     ([Definitions](#definitions)) divided by the highest weight among the field variants
     that the rescore reads. Thus a phrase in the most-weighted field earns the full
     credit, and a phrase in a field of half that weight earns half. A boost in the
     request changes the shares, because it replaces the weight of its variant.

```text
share           share(f) = 1 by default; with phrase.fieldWeighted, for variant v:
                   weight of f.v / the highest weight among every searched field variant
                   that has positions and whose variant gives at least one pair
```

### Adjacent mode

```text
adjacent        pairs = for each positions-enabled variant v with two or more query tokens,
                   the pairs (tᵢ, tⱼ) of tokens of tokens[v] with at most k empty positions,
                   and nothing else, between them, where k = phrase.maxEmptyBetween;
                   totalPairs = their count
                a pair of variant v matches in a searched field f of d (one of the
                   request's fields) with v positions-enabled if some position p of tᵢ has
                   a position q of tⱼ with p < q ≤ p + k + 1 in the same value or chunk
                credit = the largest share(f) among the fields where the pair matches, or
                   0 when it matches in none
                bonus(d) = (phraseWeight × Σ credit over the pairs) / totalPairs
```

### Proximity mode

```text
pairs           for each positions-enabled variant v with two or more distinct query words:
                   u₀ … uₙ₋₁ = the distinct words of tokens[v], in order of first occurrence,
                   with no empty positions;
                   every pair (uᵢ, uⱼ) with i < j, or, when n > 8, only those with j − i ≤ 3
neighbor        a pair is a query neighbor when uⱼ follows uᵢ somewhere in tokens[v], with at
                   most k = phrase.maxEmptyBetween empty positions, and nothing else, between
                   them
cost            in one value or chunk, with positions P of uᵢ and Q of uⱼ, and steps
                   s(x) = ⌈x / (k + 1)⌉:
                   the least, over p in P and q in Q, of s(q − p) − 1 when q > p, s(p − q) when
                   q < p, or 1 when q = p (an in-order neighbor costs 0, a swapped neighbor or a
                   shared position 1; a forward distance of s steps costs s − 1, and a reverse
                   distance of s steps costs s)
per field       for each searched field f with v positions-enabled whose segment dictionary
                   holds both words:
                   w(f) = idf(uᵢ) + idf(uⱼ), with df from the segment's dictionary entries, the
                      most common held alternative's for a word with several, and
                      N the segment's units (documents or chunks), at least df
                   cost(f) = the least cost over d's values or chunks in f; ∞ if none holds both
                   prox(f) = share(f) × (1 / (1 + cost(f))) when cost(f) < phrase.maxGap,
                             otherwise 0
per pair        w = the largest w(f), or 0 when no field qualifies
                prox = prox(f) of the field with the largest w(f) × prox(f) above 0 (the
                   first in request order on a tie), or 0 when there is none
                inOrder = share(f) of that field when its cost is 0, otherwise 0
shares          proximityShare = Σ w × prox / Σ w over every pair of every variant (0 if Σ w = 0)
                inOrderShare = Σ inOrder over the query neighbors / query neighbors (0 if none)
bonus(d)        phraseWeight × ((1 − o) × proximityShare + o × inOrderShare)
                where o = phrase.inOrderShare, 0.25 by default
```

   * **Weighted by rarity.** A pair counts in proportion to the summed inverse document
     frequency of its tokens. This is the same idf that
     [impacts](formats/lexical.md#impacts) use. Thus two rare words found together lift a
     document more than two common words. The idf uses the candidate's own segment, not
     index-wide statistics.
   * **Bounded cost.** Only co-occurrences at a cost below `phrase.maxGap` (4 by default)
     count, so tokens a sentence apart earn nothing. As with pair terms, a long query
     pairs only tokens at most three apart, so the number of pairs grows linearly with the
     length of the query.
   * **Repeated tokens.** Proximity pairs use distinct tokens, so a token repeated in the
     query makes no pair with itself.

### Reads

Both modes read the same positions: the positions of every query token of a
positions-enabled variant in each searched field. Positions are stored per term in groups,
one group per posting block ([Lexical formats](formats/lexical.md)).

The engine does the following for each candidate in the window and each of its query terms
in a searched, positions-enabled field. From the skip table, it finds the posting blocks
that can hold the candidate (the whole list for an unblocked list). It fetches the
position groups of those blocks in round 3. The blocks are:

   * For a document-unit field, the one block whose ordinal range contains the ordinal of
     the document.
   * For a chunk-unit field, the block that holds the ordinal of the best chunk.
   * For a chunk-unit field and a document with no best chunk, every block whose ordinal
     range intersects the chunk range of the document, firstChunk[*d*] to
     firstChunk[*d* + 1] − 1. The chunks of the document can span several blocks.

A group lists positions for every posting in the block, in posting order. Thus the engine
needs the postings of that block to find the entries of the candidate. If round 1 or 2 did
not fetch the block, round 3 fetches it with the group, because the skip table gives both
offsets.

The engine works per segment, not per candidate. It looks up each query term one time in
each segment, and collects the blocks that every candidate of that segment needs. It reads
the blocks and groups of each list one time, in as few ranged reads as their offsets
permit. It then scores every candidate from that one read. Thus round 3 costs a few reads
per term, not one read per candidate. Its compute grows with the positions that the window
holds, not with the number of candidates times the number of terms.

## Recency

A schema can declare a recency adjustment ([Schema](schema.md)): a date field, a half-life
in days, a floor, and an `appliesTo` condition on a keyword field. The adjustment
multiplies the fused score (after the phrase bonus) of each document that matches
`appliesTo`:

```latex
\mathrm{score}(d) = \mathrm{fused}(d) \times \max\left(\mathrm{floor},\ 0.5^{\,\mathrm{age}(d) / \mathrm{halfLifeDays}}\right),
\qquad
\mathrm{age}(d) = \max\left(0,\ \frac{\mathrm{createdAt} - \mathrm{date}(d)}{86{,}400{,}000}\right)
```

`age` is in days. `createdAt` is the manifest timestamp of the epoch, converted to
milliseconds since the Unix epoch. The timestamp is an ISO 8601 UTC time to whole seconds
from the clock of the committing builder ([Manifest](formats/manifest.md)). `date(d)` is
the `date` fast value of the document, also in milliseconds. The difference is divided in
`f64`, and the power is calculated as pow(0.5, age / `halfLifeDays`) in `f64`.
`halfLifeDays` is greater than 0, and `floor` is from 0 to 1 ([Schema](schema.md)).

Age is measured from the epoch, not from the request time. Thus every page of a pinned
epoch has an identical ranking, however far apart in time the pages are fetched, and
recency never breaks the paging guarantee below. The epochs of an index are recent by
construction: the newest epoch of an idle index is as old as its last change, which is
also when its documents last changed. These rules apply:

   * A date after `createdAt` counts as age 0.
   * A matching document with no value in the date field gets the floor.
   * Documents that do not match `appliesTo` are not adjusted.
   * The floor bounds the penalty, so an old document moves down the list by a limited
     amount only.

The `pow` function is not correctly rounded in every runtime. Thus the recency factor is
not guaranteed to be bit-identical across implementations. It is deterministic in one
implementation, and the paging guarantee needs no more than that.

### Recency rules

A decay by half-life is smooth, but many corpora have a few eras: documents before a
redesign, documents of the current format, and so on. The schema's decay also gives the
floor, the largest penalty, to every document with no date. A document without a date is
often not old. The request's `recency`, or `queryDefaults.recency`, is a rule that
replaces the schema's adjustment for the request:

```text
steps           (before₁, factor₁) … (beforeₙ, factorₙ), with before₁ < … < beforeₙ
factor(d)       when d has no date: 1 for missing = neutral (no adjustment), or the smallest
                   of factor₁ … factorₙ for missing = floor (1 when there are no steps)
                when date(d) < beforeᵢ for some i: factorᵢ of the least such i
                otherwise: 1 (no adjustment)
score(d)        = fused(d) × factor(d), for each document that matches appliesTo
```

   * **The request replaces the schema.** With a rule, the schema's `adjustments.recency`
     does not apply, so the two never multiply. A rule with no steps and `missing` set to
     `neutral` turns recency off for the request.
   * **The same place as the schema's adjustment.** The factor multiplies the score after
     the phrase bonus and field matching, and only for the documents that match
     `appliesTo`. Without `appliesTo`, it applies to every document.
   * **Steps are dates, not ages.** A step compares the document's date with a fixed date,
     so a rule's factor does not depend on time. Thus every page of a pinned epoch has an
     identical ranking, as with the schema's adjustment.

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

   * **Tie-break fields** are the schema's `tieBreak` list. Each is a fast-value field
     with an `order` of `asc` or `desc`. A document with no value for a tie-break field
     sorts after documents that have one, in either order. The final key is the document
     ID, compared as UTF-8 bytes. It is unique, so the order is total. IDs come from the
     document store. Thus a query reads them only for tied runs that start within the
     returned ranks or the phrase window, and it reads the IDs of every such run in one
     round. A tie further down cannot change what is returned, and keeps ordinal order.
   * **Pins** are applied in ascending order of requested rank. Pins with equal ranks
     occupy consecutive ranks in request order: two pins at rank 3 go to ranks 3 and 4. A
     pin whose rank is beyond the end of the list goes at the end. A request names each
     document at most one time, and each rank is from 1 to 1,000
     ([Request](query.md#request)). A pinned document must pass the same eligibility check
     as any other document: a pin never shows a caller a document that the caller is not
     permitted to see.
   * **Pin reads.** The engine finds a pinned document by its ID through the document ID
     map of each segment ([Document store](formats/document-store.md)). Every live entry
     with the hash of the ID is a candidate, and the `id` of its document store row
     confirms the match. A request with pins reads the whole ID map of each segment in
     round 1 (24 bytes per document, cached like any block), because a binary search by
     ranged reads would add dependent rounds. Requests without pins never read the map.
     Confirmation reads the row group of every pinned document in round 4, with the row
     groups of the page. This includes pins whose rank is outside the page, because their
     placement shifts the ranks on the page.
   * **Paging.** The page is ranks `from` + 1 through `from` + `k` of the final list. The
     order is total and depends only on the epoch, the knobs, and the depth. Thus pages
     fetched with the same epoch, the same knobs, and the same `depth` never repeat or
     skip a document. The depth is important because it sets how many documents each list
     keeps and how many vector rows are rescored. The default depth, max(100, `from` +
     `k`), grows when a page reaches past rank 100. Callers that page across requests pin
     the epoch that the first response reported
     ([Query execution](query.md#pinned-epochs)). They also send one explicit `depth` on
     every page. That `depth` is at least the `from` + `k` of the last page that they will
     fetch.
   * **Absolute ranks.** Each hit reports its rank in the full list, counting `from`. Thus
     downstream systems can merge results from several indexes or sources by rank.

## Determinism and exactness

### The requirement

Quarry's optimizations change which bytes a query reads, never what the query returns.
Specifically:

   * **Skipping must never change results relative to an exhaustive evaluation.** Term
     skipping (non-essential terms), block pruning, and any extra θ-raising round must
     return exactly the lexical list that scoring every posting of every searched term
     returns: the same documents, in the same order, with the same scores and the same
     best chunks.
   * **Prefilters must never change results.** The permission index, and indexed keyword
     filters when they are built, must return exactly what an evaluation of the permission
     predicate and every filter on every document returns.
   * **Caching, cold reads, and coalescing must never change results.** A cold worker, a
     warm worker, and a worker whose caches are partly evicted return identical responses
     (apart from `reads`) for the same request against the same epoch.
   * **Vector retrieval is approximate but deterministic.** Its result is a pure function
     of the epoch and the request, as specified above.
   * **Every score is reproducible.** All arithmetic is `f64` in the orders fixed above.
     Thus every score is bit-identical across implementations, except the recency factor,
     a `scoreShare` credit with a `shareExponent` other than 1, and an
     [alternative weight](#alternative-weight): their `pow` is bit-identical only in one
     implementation.

### How to test it

**Planned, not built:** this brute-force reference and the random comparisons below. The
suite today checks exactness only on selected cases ([testing](testing.md)).

To prove these properties, an implementation compares itself with a brute-force reference
on many random indexes. The reference is deliberately naive. It scores every posting of
every term into every unit and sums in plan order. It evaluates eligibility for every
document, collapses with the full formula, sorts, and fuses. It has no skipping, no
prefilters, and no caches. It is small enough to be obviously correct. It uses the same
`f64` arithmetic and the same `pow` as the engine under test.

   1. **Generate random indexes** from fixture transactions, built by the real builder.
      Vary these things:
      * The document count
      * A skewed (Zipf-like) vocabulary, so that some terms are very common and many are
        rare
      * Document-unit and chunk-unit fields
      * Documents with many chunks
      * Several field variants with different weights
      * Pair variants
      * Multiple segments (a base plus deltas)
      * Tombstones
      * Filter fields with missing values
      * Audiences with `exact` and `anyOf` attributes
      * Documents with no audiences under both `defaultVisibility` values
   2. **Force every code path.** Include these cases:
      * Posting lists of at most 128 postings, blocked lists under 32 KiB (read whole),
        and blocked lists over 32 KiB (head, then blocks)
      * Queries whose θ is 0 after round 1
      * Queries where all essential terms complete in round 1, and queries where they do
        not
      * Documents whose score equals θ, and bounds within a few units in the last place of
        θ
      * Breadth-bonus caps of 0 and greater than 0, with long chunk-unit lists so that a
        positive cap still prunes
      * Segments just under and over the 4,000-term limit, in queries where one segment is
        scored exhaustively while others skip
      * Boosts that reorder field weights
      * Requests with and without `fields`
      * Chunks whose postings span several blocks
      * Claims or filters that make most of the corpus ineligible, including most vector
        rows near the query
   3. **Generate random requests**: token counts from 1 to many, repeated tokens, filters,
      claims, pins (including equal ranks), `from` and `k` across the full range up to
      `from + k` = 1,000, `depth` across its full range and also omitted, both phrase
      modes, and requests with and without a vector.
   4. **Compare.** For every request, the engine's lexical list must equal the reference's
      list exactly: document IDs, order, scores bit for bit (given the fixed summation
      order above), and best chunks. The fused, phrase-adjusted, recency-adjusted,
      pinned, and paged response must equal the reference's response when the reference
      uses the engine's vector list. Separately, the engine's vector list must equal the
      list of a reference that skips ineligible rows, and then runs the vector algorithm
      above over fully loaded matrices without coalescing.
   5. **Repeat cold and warm.** Run each request on a fresh worker with empty caches and
      again on a warm worker. The responses must be identical.
   6. **Page.** For a sample of requests, fetch consecutive pages with one epoch and one
      explicit `depth`. Their concatenation must equal the corresponding ranks of a single
      request for the full range with the same `depth`.

Any mismatch is a bug in a skipping rule, a bound, or a tie-break. Random generation finds
edge cases that hand-written fixtures miss. For this reason, these tests run in CI on a
seeded generator, and a failure reports the seed so that the mismatch can be reproduced.
[Testing](testing.md) describes the test helpers. The property tests of the permission
predicate are in [Permissions](formats/permissions.md).
