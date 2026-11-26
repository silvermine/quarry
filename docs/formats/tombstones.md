# Tombstones

Segments are immutable, so Quarry never removes a document from a segment. Quarry marks
the ordinal of the document as deleted in a tombstone file, and queries skip that ordinal.
An update is a tombstone on the old ordinal plus the new version in a delta segment. A
delete is a tombstone alone. A later merge writes a new base segment without the
tombstoned documents, and the tombstones go away with the old segments.

## Format

A tombstone file holds the deleted segment-local ordinals of one segment as a Roaring
bitmap. Roaring is a compressed bitmap format that stores sparse sets as sorted arrays and
dense ranges as bitmaps. The file is in the
[Roaring portable serialization format][roaring-spec] for 32-bit values. That format is a
standard format, so the file has no Quarry [file header](README.md#file-header).

Tombstone files are stored at `tombstones/{ksuid}/{segmentId}.roar`. Each builder attempt
that writes tombstone files has its own folder, so two attempts never write the same name.
For each segment that has tombstones, the `tombstones` map of the manifest gives the key
of the file, the number of tombstoned documents (`count`), and the number of children that
those documents have (`childCount`) ([manifest](manifest.md#tombstone-entries)).

## Rules

   * Each segment has at most one tombstone file per epoch. The file holds every
     tombstoned ordinal of that segment, not only the new ones. A builder that tombstones
     more documents of a segment writes a new file that holds the union of the set of the
     parent and its own set. The builder leaves the file of the parent for garbage
     collection.
   * A segment whose tombstones did not change keeps the file and the entry of the parent.
   * Tombstone files are copied to the serving tier with the segments, because queries
     read them.
   * The collector drops a candidate whose ordinal is set, in the same step as filters and
     the permission predicate. Vector retrieval skips the rows of the document before its
     Hamming selection ([ranking](../ranking.md#vector-retrieval)).
   * `stats.docCount` and `stats.childCount` exclude tombstoned documents and their
     children ([recomputing stats](manifest.md#recomputing-stats)).

[roaring-spec]: https://github.com/RoaringBitmap/RoaringFormatSpec
