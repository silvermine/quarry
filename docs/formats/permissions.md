# Permissions

Some documents are not for everyone. Each document can have permission labels, called
audiences, that say who can see it: for example "members with the role `editor` in region
`r1`." Each searcher has labels of their own, called claims. The application derives the
claims from the verified credentials of the searcher.

A document is visible when at least one of the searcher's claims satisfies at least one of
the document's audiences. Quarry applies that rule exactly to every candidate, in the
collector. Thus a result list never includes a document that the searcher cannot see, and
it never silently omits a document that the searcher can see.

Document-level security is optional. An index whose [schema](../schema.md) declares no
`permission` field has no audiences, and every document that passes tombstones and filters
is visible. A schema declares at most one `permission` field.

## Design

This is attribute-based access control (ABAC): permissions are typed values with
qualifying attributes, not flat role names. An audience has a type, an optional value, and
attributes. Each attribute has one of two kinds:

   * **`exact`**: the audience names one string, and the claim must have the same string.
   * **`anyOf`**: the audience names a set of strings, and the claim must have one of
     them.

The stock match rule is subset-based. A claim must agree with an audience on type and
value, and it must satisfy every attribute that the audience specifies. A claim can have
more attributes than an audience requires, but never fewer.

Quarry has no concept of time in permissions. When a claim must stop working, for example
because a membership ended, the application stops issuing it or stops sending it.

The storage format makes it possible to apply the rule to every candidate at a low cost.
At build time, each distinct audience in a segment is compiled one time into a compact
binary record. Every string in the record is dictionary-encoded: a per-segment string
table maps each distinct string to a small integer. Records are grouped by audience type
and value, and each record has a Roaring bitmap of the documents that have that audience.

At query time, the query does these steps:

   1. It translates the claims of the searcher through the same table one time and puts
      them into a hash map.
   2. It reads only the groups whose type and value its claims name.
   3. It checks each distinct audience in those groups one time.
   4. It unions the bitmaps of the audiences that a claim satisfies into one bit per
      document.

The check of a candidate is then one bit test.

The groups are there for cold queries. Query workers are stateless and each one serves
every index. Thus a worker can never assume that an index is in its cache, and a fully
cold query must read only the data that it needs from object storage. With one record per
document, every cold query would read the permission data of the whole segment. The groups
that the claims of a searcher name hold only the audiences that those claims can satisfy.
The number of documents that have an audience changes only the size of its bitmap.

**The predicate is pluggable.** The schema's `predicate` names the implementation, and the
stock one is `subset-match`, specified below. A deployment with a different permission
grammar supplies its own predicate, compiled over its own stored format. For any predicate
that a deployment uses, the deployment should property-test the predicate of the engine
against its own reference implementation of its permission rules. The reference
implementation is the oracle. Then the two can never become different without a test
failure.

**Claims are trusted input.** The layer that calls Quarry must derive claims from the
verified credentials of the caller, never from request parameters that the end user
controls. Quarry does not authenticate anyone. It enforces exactly the claims that it
gets.

## Access entries

Some documents are in more than one place, and each place has its own audiences. For
example, one article can be on a public shelf for members and on a staff shelf for
editors. A search of the staff shelf must not return the article to a member.

A schema can declare `entryFields` on its permission field ([schema](../schema.md)). A
document of such a schema can hold a list of access entries. Each entry holds:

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
     on an entry field, unless the filter has `orMissing` ([Query](../query.md#request)).
   * An entry with no audiences follows `defaultVisibility`.
   * A document holds at most 65,535 entries, and an entry holds at most 65,535 audiences.
   * With entry fields, the audiences of a document go in its entries. An upsert with
     `audiences` of its own is refused.
   * A result reports the entries through which the caller reaches each document
     ([query](../query.md#response)).

**Storage.** A segment of such an index numbers its entries in document order, from 0. The
bitmaps of the audience groups and the unlabeled bitmap then mark entry numbers, not
document ordinals. Three more things are stored:

   * `aud/entries.bin` holds the number of entries of each document, in the format of the
     [child map](README.md#the-child-map-bscm). It is bundled into the
     [segment metadata](README.md#segment-metadata), and the manifest names it as
     `audiences.entries`.
   * Each entry field has a [keyword column](fast-values.md) with one record for each
     entry, `fast/{field}.bin`, and its string table. The manifest lists the column in
     `fast`, with the columns of the document fields.
   * The source row of a document holds its `entries`, so a merge writes them again.

**At query time** the visibility bitset has one bit for each entry. A second bitset, with
one bit for each document, marks the documents that have a visible entry. A request with
no entry filter tests only that bit. With an entry filter, the first test of a document
examines each of its entries, and the result is kept for the request.

## String table

`aud/strings.json` is a JSON array of strings in the segment. The ID of a string is its
index in the array. Audience types, values, and attribute values share the table. The
table and the index below are bundled into the
[segment metadata](README.md#segment-metadata).

## Index (BSPX)

`aud/index.bin` is the directory of the audience groups of a segment. It is small enough
that a query reads it whole. After the [file header](README.md#file-header) (record count
= groups), it holds:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 16 | 4 | u32 | Offset of the unlabeled bitmap in `aud/groups.bin` |
| 20 | 4 | u32 | Length of the unlabeled bitmap |
| 24 | 16 × groups | — | One entry per group, below |

Each group entry is 16 bytes. Entries are sorted by type string ID, then by value string
ID:

| Offset | Size | Type | Field |
| --- | --- | --- | --- |
| 0 | 4 | u32 | Type string ID |
| 4 | 4 | u32 | Value string ID; `0xFFFFFFFF` for the group of audiences that name no value |
| 8 | 4 | u32 | Offset of the group in `aud/groups.bin` |
| 12 | 4 | u32 | Length of the group in bytes |

A segment has one group per distinct (type, value) among its audiences, where "no value"
counts as a value of its own. The file is exactly 24 + 16 × groups bytes.

## Groups (BSPG)

`aud/groups.bin` holds the audiences and their bitmaps. After the
[file header](README.md#file-header) (record count 0), it holds the unlabeled bitmap, then
each group in index order. Every bitmap is a Roaring bitmap in the portable serialization
([tombstones](tombstones.md)) of segment-local document ordinals. In an index that has
[access entries](#access-entries), each bitmap holds entry numbers and not document
ordinals.

The **unlabeled bitmap** holds every document with no audiences. Such a document follows
the schema's `defaultVisibility`: `public` means that everyone can see it, and `none`
means that no one can see it.

A **group** is a `u32` audience count, then each of its distinct audiences, in ascending
byte order of their records, then their bitmaps. Each audience is its record, then the
location of its bitmap:

| Size | Type | Field |
| --- | --- | --- |
| varies | — | The audience record, below |
| 4 | u32 | Offset of the audience's bitmap, relative to the start of the group |
| 4 | u32 | Length of the audience's bitmap |

The bitmap holds every document that has the audience. Each distinct audience occurs one
time in a segment, for any number of documents that have it. An audience record is:

| Size | Type | Field |
| --- | --- | --- |
| 4 | u32 | Type string ID |
| 4 | u32 | Value string ID; `0xFFFFFFFF` when the audience names no value |
| 2 | u16 | Attribute mask; bit *i* set when attribute ID *i* is present |
| varies | — | Present attributes in ascending ID order: `exact` is a `u32` string ID; `anyOf` is `u16` *n* (1–65,535) then *n* distinct, ascending `u32` string IDs |

The schema gives each attribute an ID from 0 to 15 and a kind. Thus a schema declares at
most 16 attributes, and the reader gets the kind of each present attribute from the
schema. A document has at most 65,535 audiences, and an `anyOf` attribute has at least 1
and at most 65,535 values. Producer validation enforces these limits
([producers](../producers.md)): it rejects an empty `anyOf` list, and it removes duplicate
`anyOf` values before it checks the limit.

## Claim compilation

One time per query, the engine compiles the claims of the caller. Each claim has a `type`,
a `value`, and `attributes` that map attribute names to single strings:

```json
{ "type": "role", "value": "editor", "attributes": { "region": "r1", "office": "o7" } }
```

   1. Map attribute names to IDs through the schema. Ignore attributes that the schema
      does not declare, because an audience can never require them.
   2. Translate the type, the value, and each attribute value through the string table of
      each segment. A string that is not in the table cannot equal any stored string. Thus
      it fails only the audiences that require it, and it does not make the claim invalid.
   3. Put the claims into a hash map keyed by (type ID, value ID), and into a map keyed by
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
candidate enters the result ([ranking](../ranking.md#the-collector)). To do so, it tests
the bit of the document in the visibility bitset of the segment.

## Computing visibility

A query computes the visibility of each segment one time, as a bitset of one bit per
document:

   1. In round 1, read the index and the string table of the segment, and compile the
      claims against the table.
   2. List the groups that the claims can match: for each claim, the group of its type and
      value and the group of its type with no value. A group that the index does not list
      has no audiences in the segment, so skip it. When `defaultVisibility` is `public`,
      add the unlabeled bitmap.
   3. In a follow-up read in the same round, read only those byte ranges of the groups
      file. Merge ranges that at most 16 KiB separate into one ranged read.
   4. In each group, evaluate each audience against the claims for its type and value (or
      its type alone, for an audience that names no value). Union into the bitset the
      bitmaps of the audiences that a claim satisfies, and the unlabeled bitmap when it
      was read.

The bitset equals `visible(d)` for every document. Only a claim with the same type and
value can satisfy an audience, or a claim with the same type for an audience that names no
value. Thus every audience that can make a document visible is in a group that step 2
reads.

A worker can serve the same set of claims, compared as a set, on the same segment again.
The worker then uses the bitset that it computed before. It keeps bitsets for at most 16
claim sets per segment. Nothing depends on that reuse; it only saves work.
