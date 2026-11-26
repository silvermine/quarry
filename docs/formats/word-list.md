# Word lists

Term keys are hashes, so a dictionary can look a word up but can't list the words near
it. A word list keeps each listed variant's words in plain text, so a query can find the
words that start with a prefix or lie a few edits from a misspelling. Each segment writes
its own list when the schema has [`wordList`](../schema.md#word-lists), and a query merges
the lists of the epoch's segments once per epoch.

## Counting

   * A word counts a document once when the document, or any of its children, holds the
     word in any text field that has the variant.
   * With the [scope](../schema.md#word-lists) `claims`, a document counts only when the
     claims in `wordList.claims` can see it, under the same rules a query uses
     ([permissions](permissions.md)). A word that only other documents hold is not
     listed. With the scope `all`, every document counts.
   * For each keyword field in `wordList.facets`, a word also counts documents per field
     value. A document with several values counts toward each. The field can be an
     [entry field](permissions.md#access-entries). A document then counts toward the
     values of its entries that `wordList.claims` can see, or of all its entries with the
     scope `all`.
   * A merged count adds the segments' counts. An updated document counts in its old
     segment too until a merge drops the old version, so counts are approximate between
     merges.

## Format (`BSWL`)

The object is `words.bin` in the segment's folder, after the [file
header](README.md#file-header), whose record count is the number of variants. Integers are
unsigned LEB128 varints, and a string is its UTF-8 byte length then its bytes.

```text
facetKeyCount
facetKeyCount × (field: string, value: string)
per variant:
   name: string
   wordCount
   wordCount × (
      shared       bytes this word shares with the word before, at a character boundary
      suffix       string: the rest of the word
      documents    counted documents that hold the word
      facetCount
      facetCount × (facetKey, documents)   facet keys ascending
   )
```

Words are distinct and in ascending byte order within a variant. A reader rejects words
out of order, a shared length past the word before, and a facet key out of range.
