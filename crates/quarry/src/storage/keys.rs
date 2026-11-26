//! Storage keys: validation, UTF-8 byte ordering, and the paged-listing semantics every
//! store shares.

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::errors::{QuarryError, Result};
use crate::storage::blob_store::{ListEntry, ListResult};

/// Compare two keys by their UTF-8 bytes, the order every listing uses. Rust's string
/// order is already byte order; this names the rule at call sites.
pub fn compare_keys(a: &str, b: &str) -> Ordering {
   a.as_bytes().cmp(b.as_bytes())
}

fn is_safe_segment(segment: &str) -> bool {
   let is_charset =
      !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'_' || byte == b'-');

   is_charset && segment != "." && segment != ".."
}

/// Check that a key is safe to use as a relative path in every store: slash-separated
/// segments of letters, digits, dot, underscore, and dash, with no empty, `.`, or `..`
/// segments.
pub fn assert_valid_key(key: &str) -> Result<()> {
   if key.split('/').all(is_safe_segment) {
      return Ok(());
   }

   Err(QuarryError::InvalidRequest(format!("invalid storage key: \"{key}\"")))
}

/// Check that an index ID is one safe key segment, so no index ID can name a path outside
/// the folder of its index.
pub fn assert_valid_index_id(index_id: &str) -> Result<()> {
   if is_safe_segment(index_id) {
      return Ok(());
   }

   Err(QuarryError::InvalidRequest(format!("invalid index ID: \"{index_id}\"")))
}

/// Check that a listing prefix is safe: a key that can stop in its last segment or after
/// a slash.
pub fn assert_valid_prefix(prefix: &str) -> Result<()> {
   let (folders, last) = prefix.rsplit_once('/').unwrap_or(("", prefix));
   let is_last_safe = last != ".." && (last.is_empty() || last == "." || is_safe_segment(last));

   if is_last_safe && (folders.is_empty() || folders.split('/').all(is_safe_segment)) {
      return Ok(());
   }

   Err(QuarryError::InvalidRequest(format!("invalid storage prefix: \"{prefix}\"")))
}

/// Get the `startAfter` that continues a listing past a rolled-up prefix: the prefix with
/// its trailing delimiter replaced by the next character (for `/`, the character `0`).
pub fn get_start_after_prefix(prefix: &str, delimiter: &str) -> String {
   let mut stem: Vec<u16> = prefix.encode_utf16().collect();
   let last = delimiter.encode_utf16().last().unwrap_or(0);

   stem.pop();
   stem.push(last.wrapping_add(1));

   String::from_utf16_lossy(&stem)
}

struct Row<'a> {
   name: String,
   item: Option<&'a ListEntry>,
}

/// Apply listing semantics to a complete set of keys under a prefix: `startAfter`,
/// delimiter roll-up into prefixes, and a limit counting entries and prefixes together, in
/// UTF-8 byte order. Stores that can enumerate everything under a prefix share this so
/// their listings behave exactly like S3's.
pub fn page_listing(items: &[ListEntry], prefix: &str, start_after: Option<&str>, delimiter: Option<&str>, limit: usize) -> ListResult {
   let mut rows: Vec<Row> = Vec::new();
   let mut seen_prefixes: HashSet<String> = HashSet::new();

   for item in items {
      let rest = item.key.get(prefix.len()..).unwrap_or("");
      let delimiter = delimiter.filter(|value| !value.is_empty());
      let cut = delimiter.and_then(|value| rest.find(value).map(|at| at + value.len()));

      match cut {
         Some(end) => {
            let rolled_up = format!("{prefix}{}", &rest[..end]);

            if seen_prefixes.insert(rolled_up.clone()) {
               rows.push(Row { name: rolled_up, item: None });
            }
         }
         None => rows.push(Row { name: item.key.clone(), item: Some(item) }),
      }
   }

   rows.sort_by(|a, b| compare_keys(&a.name, &b.name));

   let after: Vec<Row> =
      rows.into_iter().filter(|row| start_after.is_none_or(|start| compare_keys(&row.name, start) == Ordering::Greater)).collect();

   let truncated = after.len() > limit;
   let page = &after[..after.len().min(limit)];
   let mut result = ListResult { truncated, ..ListResult::default() };

   for row in page {
      match row.item {
         Some(item) => result.entries.push(item.clone()),
         None => result.prefixes.push(row.name.clone()),
      }
   }

   let Some(last) = page.last().filter(|_| truncated) else {
      return result;
   };

   let delimiter = delimiter.filter(|value| !value.is_empty());

   result.next_start_after = Some(match (last.item, delimiter) {
      (None, Some(value)) => get_start_after_prefix(&last.name, value),
      _ => last.name.clone(),
   });

   result
}

#[cfg(test)]
mod tests {
   use super::*;

   fn entry(key: &str) -> ListEntry {
      ListEntry { key: key.to_string(), last_modified: 0 }
   }

   #[test]
   fn validates_index_ids_and_prefixes() {
      assert!(assert_valid_index_id("news-2.en_US").is_ok());

      for bad in ["", ".", "..", "a/b", "../x", "a b", "a\\b"] {
         assert!(assert_valid_index_id(bad).is_err(), "{bad} was accepted");
      }

      for good in ["", "indexes/", "indexes/a/log/", "indexes/a/log/0000", "indexes/a/segments/.tmp-"] {
         assert!(assert_valid_prefix(good).is_ok(), "{good} was refused");
      }

      for bad in ["indexes/../x/", "indexes/..", "../", "indexes//log/", "indexes/a b/"] {
         assert!(assert_valid_prefix(bad).is_err(), "{bad} was accepted");
      }
   }

   #[test]
   fn validates_keys() {
      assert!(assert_valid_key("indexes/a-b/log/000000000001.json").is_ok());
      assert!(assert_valid_key("a//b").is_err());
      assert!(assert_valid_key("a/../b").is_err());
      assert!(assert_valid_key("a/b c").is_err());
      assert!(assert_valid_key("").is_err());
   }

   #[test]
   fn rolls_up_and_pages_in_byte_order() {
      let items = vec![entry("p/b/2"), entry("p/a"), entry("p/b/1"), entry("p/c"), entry("p/B")];
      let first = page_listing(&items, "p/", None, Some("/"), 2);

      assert_eq!(first.entries.iter().map(|item| item.key.as_str()).collect::<Vec<_>>(), vec!["p/B", "p/a"]);
      assert!(first.truncated);
      assert_eq!(first.next_start_after.as_deref(), Some("p/a"));

      let second = page_listing(&items, "p/", first.next_start_after.as_deref(), Some("/"), 1);

      assert_eq!(second.prefixes, vec!["p/b/"]);
      assert_eq!(second.next_start_after.as_deref(), Some("p/b0"));

      let third = page_listing(&items, "p/", second.next_start_after.as_deref(), Some("/"), 5);

      assert_eq!(third.entries.iter().map(|item| item.key.as_str()).collect::<Vec<_>>(), vec!["p/c"]);
      assert!(!third.truncated);
      assert_eq!(third.next_start_after, None);
   }
}
