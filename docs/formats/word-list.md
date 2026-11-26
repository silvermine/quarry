# Word lists

Term keys are hashes. Thus a dictionary can look up a word, but it cannot list the words
near that word. A word list keeps the words of each listed variant in plain text. With a
word list, a query can find the words that start with a prefix or that are a few edits
from a misspelling. Each segment writes its own list when the schema has
[`wordList`](../schema.md#word-lists). A query merges the lists of the segments of the
epoch one time per epoch.

## Counting

   * A word counts a document one time when the document, or any of its children, holds
     the word in any text field that has the variant.
   * With the [scope](../schema.md#word-lists) `claims`, a document counts only when the
     claims in `wordList.claims` can see it, under the same rules that a query uses
     ([permissions](permissions.md)). A word that only other documents hold is not listed.
     With the scope `all`, every document counts.
   * For each keyword field in `wordList.facets`, a word also counts documents per field
     value. A document with several values counts toward each value. The field can be an
     [entry field](permissions.md#access-entries). A document then counts toward the
     values of its entries that `wordList.claims` can see, or toward the values of all its
     entries with the scope `all`.
   * A merged count adds the counts of the segments. An updated document also counts in
     its old segment until a merge removes the old version, so counts are approximate
     between merges.

## Format (`BSWL`)

The object is `words.bin` in the folder of the segment. Its content comes after the
[file header](README.md#file-header), whose record count is the number of variants.
Integers are unsigned LEB128 varints. A string is its UTF-8 byte length, then its bytes.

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

Words are distinct and in ascending byte order within a variant. A reader rejects:

   * Words that are out of order.
   * A shared length that is longer than the word before.
   * A facet key that is out of range.
