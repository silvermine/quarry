//! Term keys: the 64-bit hash naming a token in a field variant, salted per index so a
//! builder can pick a salt under which no two of a segment's tokens collide; and the field
//! and variant name rules the key input relies on.

use md5::{Digest, Md5};

use crate::errors::{QuarryError, Result};

/// Check a field name: letters and digits starting with a letter. Names starting with an
/// underscore, such as `_aud`, are reserved for the engine and allowed only when
/// `is_engine_field` is true.
pub fn is_valid_field_name(name: &str, is_engine_field: bool) -> bool {
   let bytes = name.as_bytes();

   if is_engine_field {
      // /^_[a-z][a-z0-9]*$/
      return bytes.len() >= 2
         && bytes[0] == b'_'
         && bytes[1].is_ascii_lowercase()
         && bytes[2..].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
   }

   // /^[A-Za-z][A-Za-z0-9]*$/
   !bytes.is_empty() && bytes[0].is_ascii_alphabetic() && bytes[1..].iter().all(u8::is_ascii_alphanumeric)
}

/// /^[a-z][a-z0-9_]*$/
pub fn is_valid_variant_name(name: &str) -> bool {
   let bytes = name.as_bytes();

   !bytes.is_empty()
      && bytes[0].is_ascii_lowercase()
      && bytes[1..].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Get the key input string for a token in a field variant: `{field}.{variant}:{token}`,
/// prefixed with `{salt}:` when the index's term-key salt is not zero.
pub fn get_term_key_input(field_variant: &str, token: &str, salt: u64) -> String {
   let input = format!("{}:{}", field_variant, token);

   if salt == 0 {
      input
   } else {
      format!("{}:{}", salt, input)
   }
}

/// Get the 64-bit term key for a token: the first eight bytes of the MD5 digest of the
/// key input, read big-endian. The salt's type rules out negative and fractional salts,
/// which are invalid.
pub fn get_term_key(field_variant: &str, token: &str, salt: u64) -> u64 {
   let mut hasher = Md5::new();

   // Hash the key input's pieces in order rather than building the string, since query
   // planning computes many keys.
   if salt != 0 {
      hasher.update(salt.to_string().as_bytes());
      hasher.update(b":");
   }
   hasher.update(field_variant.as_bytes());
   hasher.update(b":");
   hasher.update(token.as_bytes());

   let digest = hasher.finalize();
   let mut first = [0u8; 8];

   first.copy_from_slice(&digest[..8]);
   u64::from_be_bytes(first)
}

/// Format a term key the way manifests write `firstKey` and `lastKey`: 16 lowercase
/// hexadecimal digits.
/// The engine's own posting space for an indexed keyword field.
pub fn get_keyword_variant(field: &str) -> String {
   format!("{field}.kw")
}

pub fn format_term_key(key: u64) -> String {
   format!("{:016x}", key)
}

pub fn parse_term_key(hex: &str) -> Result<u64> {
   let is_valid = hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));

   if !is_valid {
      return Err(QuarryError::InvalidRequest(format!("term key must be 16 lowercase hexadecimal digits: {}", hex)));
   }

   u64::from_str_radix(hex, 16).map_err(QuarryError::other)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn hashes_the_key_input() {
      let unsalted = get_term_key("title.std", "storm", 0);
      let salted = get_term_key("title.std", "storm", 7);

      assert_ne!(unsalted, salted);
      assert_eq!(get_term_key_input("title.std", "storm", 7), "7:title.std:storm");

      let digest = Md5::digest(b"7:title.std:storm");

      assert_eq!(format_term_key(salted), hex::encode(&digest[..8]));
   }

   #[test]
   fn formats_and_parses_keys() {
      assert_eq!(format_term_key(0xab), "00000000000000ab");
      assert_eq!(parse_term_key("00000000000000ab").unwrap(), 0xab);
      assert!(parse_term_key("00000000000000AB").is_err());
      assert!(parse_term_key("ab").is_err());
   }

   #[test]
   fn validates_names() {
      assert!(is_valid_field_name("title2", false));
      assert!(!is_valid_field_name("_aud", false));
      assert!(is_valid_field_name("_aud", true));
      assert!(!is_valid_field_name("_Aud", true));
      assert!(!is_valid_field_name("", false));
      assert!(is_valid_variant_name("std_2"));
      assert!(!is_valid_variant_name("Std"));
   }
}
