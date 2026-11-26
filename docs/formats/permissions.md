# Permissions

Some documents are not for everyone. Each document can carry permission labels, called
audiences, that say who may see it: for example "members with the role `editor` in region
`r1`." Each searcher arrives with labels of their own, called claims, which the
application derives from the searcher's verified credentials. A document is visible when
at least one of the searcher's claims satisfies at least one of the document's audiences.
Quarry applies that rule exactly to every candidate, inside the collector, so a result
list never includes a document the searcher may not see and never quietly drops one they
may.

Document-level security is optional. An index whose [schema](../schema.md) declares no
`permission` field has no audiences, and every document that passes tombstones and filters
is visible. A schema declares at most one `permission` field.

## Design

This is attribute-based access control (ABAC): permissions expressed as typed values with
qualifying attributes, rather than flat role names. An audience has a type, an optional
value, and attributes. Each attribute has one of two kinds:

   * **`exact`**: the audience names one string, and the claim must carry the same string.
   * **`anyOf`**: the audience names a set of strings, and the claim must carry one of
     them.

The stock match rule is subset-based: a claim must agree with an audience on type and
value, and must satisfy every attribute the audience specifies. A claim may carry more
attributes than an audience requires, never fewer.

Quarry has no notion of time in permissions. When a claim should stop working, for example
because a membership ended, the application stops issuing or sending it.

Applying the rule to every candidate is affordable because of the storage format. At build
time each distinct audience in a segment is compiled once into a compact binary record
with every string dictionary-encoded: each distinct string is mapped to a small integer
through a per-segment string table. Records are grouped by audience type and value, and
each record carries a Roaring bitmap of the documents that carry that audience. At query
time the searcher's claims are translated through the same table once and organized into
a hash map. The query reads only the groups whose type and value its claims name, checks
each distinct audience in them once, and unions the bitmaps of the audiences some claim
satisfies into one bit per document. Checking a candidate is then a single bit test.

The grouping exists for cold queries. Query workers are stateless and each one serves
every index, so a worker can never count on an index being cached, and a totally cold
query must read only what it needs from object storage. A record per document would make
every cold query read the permission data of the whole segment. The groups a searcher's
claims name hold only the audiences those claims could satisfy, and how many documents
carry an audience changes only the size of its bitmap.

**The predicate is pluggable.** The schema's `predicate` names the implementation, and the
stock one is `subset-match`, specified below. A deployment with a different permission
grammar supplies its own predicate, compiled over its own stored format. Whatever
predicate a deployment uses, it should property-test the engine's predicate against its
own reference implementation of its permission rules, using that implementation as the
oracle, so the two can never drift apart silently.

**Claims are trusted input.** The layer that calls Quarry must derive claims from the
caller's verified credentials, never from request parameters the end user controls. Quarry
does not authenticate anyone; it enforces exactly the claims it is given.

## Access entries

Some documents appear in more than one place, and each place has its own audiences. For
example, one article can be on a public shelf for members and on a staff shelf for
editors. A search of the staff shelf must not return the article to a member.

A schema that declares `entryFields` on its permission field ([schema](../schema.md)) lets
a document hold a list of access entries. Each entry holds:

   * Its own audiences.
   * Its own values for the entry fields. An entry field is a keyword field that only
     entries hold, such as the shelf and the path of the place.

**The rule:** a document is eligible when one entry passes all of these tests together:

   * A claim of the request satisfies one audience of the entry, by the predicate.
   * The entry passes each filter of the request that names an entry field.

A match of the claims on one entry and a match of a filter on a different entry does not
make the document eligible. This applies to `noneOf` also: the document passes when one
entry that the claims can see holds none of the values. Filters on the fields of the
document are not changed, and all of them must pass too.

Other rules:

   * A document with no entries is stored as one entry with no audiences and no values, so
     `defaultVisibility` decides it. Such an entry fails an `anyOf` or `startsWith` filter
     on an entry field.
   * An entry with no audiences follows `defaultVisibility`.
   * A document holds at most 65,535 entries, and an entry at most 65,535 audiences.
   * With entry fields, a document's audiences go in its entries. An upsert with
     `audiences` of its own is refused.
   * A result reports the entries through which the caller reaches each document
     ([query](../query.md#response)).

**Storage.** A segment of such an index numbers its entries in document order, from 0. The
bitmaps of the audience groups and the unlabeled bitmap then mark entry numbers, not
document ordinals. Three more things are stored:

   * `aud/entries.bin` holds the number of entries of each document, in the format of the
     [child map](document-store.md). It is bundled into the
     [segment metadata](README.md#segment-metadata), and the manifest names it as
     `audiences.entries`.
   * Each entry field has a [keyword column](fast-values.md) with one record for each
     entry, `fast/{field}.bin`, and its string table. The manifest lists the column in
     `fast`, with the columns of the document fields.
   * The source row of a document holds its `entries`, so a merge writes them again.

**At query time** the visibility bitset has one bit for each entry. A second bitset, one
bit for each document, marks the documents that have a visible entry, and a request with
no entry filter tests only that bit. With an entry filter, the first test of a document
looks at each of its entries, and the result is kept for the request.

## String table

`aud/strings.json` is a JSON array of strings in the segment; a string's ID is its index
in the array. Audience types, values, and attribute values share the table. The table and
the index below are bundled into the [segment metadata](README.md#segment-metadata).

## Index (BSPX)

`aud/index.bin` is the directory of a segment's audience groups, small enough that a query
reads it whole. After the [file header](README.md#file-header) (record count = groups), it
holds:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 16 | 4 | u32 | Offset of the unlabeled bitmap in `aud/groups.bin` |
| 20 | 4 | u32 | Length of the unlabeled bitmap |
| 24 | 16 × groups | — | One entry per group, below |

Each group entry is 16 bytes, and entries are sorted by type string ID, then by value
string ID:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 4 | u32 | Type string ID |
| 4 | 4 | u32 | Value string ID; `0xFFFFFFFF` for the group of audiences that name no value |
| 8 | 4 | u32 | Offset of the group in `aud/groups.bin` |
| 12 | 4 | u32 | Length of the group in bytes |

A segment has one group per distinct (type, value) among its audiences, counting "no
value" as a value of its own, and the file is exactly 24 + 16 × groups bytes.

## Groups (BSPG)

`aud/groups.bin` holds the audiences and their bitmaps. After the
[file header](README.md#file-header) (record count 0), it holds the unlabeled bitmap, then
each group in index order. Every bitmap is a Roaring bitmap in the portable serialization
([tombstones](tombstones.md)) of segment-local document ordinals.

The **unlabeled bitmap** holds every document with no audiences. Such a document follows
the schema's `defaultVisibility`: `public` means everyone may see it, and `none` means no
one may.

A **group** is a `u32` audience count, then each of its distinct audiences, in ascending
byte order of their records, then their bitmaps. Each audience is its record followed by
its bitmap's place:

| Size | Type | Field |
| --- | --- | --- |
| varies | — | The audience record, below |
| 4 | u32 | Offset of the audience's bitmap, relative to the start of the group |
| 4 | u32 | Length of the audience's bitmap |

The bitmap holds every document that carries the audience. Each distinct audience appears
once in a segment, however many documents carry it. An audience record is:

| Size | Type | Field |
| --- | --- | --- |
| 4 | u32 | Type string ID |
| 4 | u32 | Value string ID; `0xFFFFFFFF` when the audience names no value |
| 2 | u16 | Attribute mask; bit *i* set when attribute ID *i* is present |
| varies | — | Present attributes in ascending ID order: `exact` is a `u32` string ID; `anyOf` is `u16` *n* (1–65,535) then *n* distinct, ascending `u32` string IDs |

The schema assigns each attribute an ID from 0 to 15 and a kind, so a schema declares at
most 16 attributes, and the reader takes each present attribute's kind from the schema. A
document has at most 65,535 audiences, and an `anyOf` attribute at least 1 and at most
65,535 values. Producer validation enforces these limits
([producers](../producers.md)): an empty `anyOf` list is rejected, and duplicate `anyOf`
values are removed before the limit is checked.

## Claim compilation

Once per query, the engine compiles the caller's claims. Each claim has a `type`, a
`value`, and `attributes` mapping attribute names to single strings:

```json
{ "type": "role", "value": "editor", "attributes": { "region": "r1", "office": "o7" } }
```

   1. Map attribute names to IDs through the schema. Attributes the schema does not
      declare are ignored, since an audience can never require them.
   2. Translate the type, the value, and each attribute value through each segment's
      string table. A string missing from the table cannot equal any stored string, so it
      fails only the audiences that require it; it does not invalidate the claim.
   3. Put the claims into a hash map keyed by (type ID, value ID), plus a map keyed by
      type ID alone, for audiences that name no value.

## Stock predicate (`subset-match`)

```text
visible(d) =
   if d has no audiences: defaultVisibility == "public"
   else any audience a of d such that
      any claim c in claims[a.type, a.value] (claims[a.type] if a names no value) such that
         for every attribute x in a.mask:
            exact:  c.attr[x] is present and c.attr[x] == a.attr[x]
            anyOf:  c.attr[x] is present and c.attr[x] ∈ a.attr[x]
```

The collector evaluates `visible(d)` in the same step as tombstones and filters, before a
candidate enters the result ([ranking](../ranking.md#the-collector)), by testing the
document's bit in the segment's visibility bitset.

## Computing visibility

A query computes each segment's visibility once, as a bitset of one bit per document:

   1. In round 1, read the segment's index and string table, and compile the claims
      against the table.
   2. List the groups the claims could match: for each claim, the group of its type and
      value and the group of its type with no value. A group the index does not list has
      no audiences in the segment and is skipped. When `defaultVisibility` is `public`,
      add the unlabeled bitmap.
   3. In a follow-up read in the same round, read just those byte ranges of the groups
      file, merging ranges separated by at most 16 KiB into one ranged read.
   4. In each group, evaluate each audience against the claims for its type and value (or
      its type alone, for an audience that names no value), and union the bitmaps of the
      audiences some claim satisfies, and the unlabeled bitmap when it was read, into the
      bitset.

The bitset equals `visible(d)` for every document. An audience can be satisfied only by a
claim with the same type and value, or with the same type for an audience that names no
value, so every audience that could make a document visible is in a group step 2 reads.

A worker that serves the same set of claims, compared as a set, on the same segment again
reuses the bitset it computed, keeping bitsets for at most 16 claim sets per segment.
Nothing relies on that reuse; it only saves work.
