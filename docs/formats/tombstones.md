# Tombstones

Segments are immutable, so Quarry never removes a document from one. Instead, it marks the
document's ordinal as deleted in a tombstone file, and queries skip it. An update is a
tombstone on the old ordinal plus the new version in a delta segment; a delete is a
tombstone alone. A merge later writes a new base segment without the tombstoned documents,
and the tombstones go with the old segments.

## Format

A tombstone file holds one segment's deleted segment-local ordinals as a Roaring bitmap, a
compressed bitmap format that stores sparse sets as sorted arrays and dense ranges as
bitmaps, in the [Roaring portable serialization format][roaring-spec] for 32-bit values.
It is a standard format, so it carries no Quarry [file header](README.md#file-header).

Tombstone files are stored at `tombstones/{ksuid}/{segmentId}.roar`, one folder per
builder attempt that writes them, so two attempts never write the same name. The
manifest's `tombstones` map gives, for each segment that has any, the file's key, the
number of tombstoned documents (`count`), and the number of children those documents have
(`childCount`) ([manifest](manifest.md#tombstone-entries)).

## Rules

   * Each segment has at most one tombstone file per epoch, and it holds every tombstoned
     ordinal of that segment, not just the new ones. A builder that tombstones more of a
     segment's documents writes a new file holding the union of the parent's set and its
     own, and leaves the parent's file for garbage collection.
   * A segment whose tombstones did not change keeps the parent's file and entry.
   * Tombstone files are copied to the serving tier with the segments, because queries
     read them.
   * The collector drops a candidate whose ordinal is set, in the same step as filters and
     the permission predicate, and vector retrieval skips the document's rows before its
     Hamming selection ([ranking](../ranking.md#vector-retrieval)).
   * `stats.docCount` and `stats.childCount` exclude tombstoned documents and their
     children ([recomputing stats](manifest.md#recomputing-stats)).

[roaring-spec]: https://github.com/RoaringBitmap/RoaringFormatSpec
