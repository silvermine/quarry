//! KSUIDs: a 4-byte big-endian count of seconds since the KSUID epoch, then 16 random
//! bytes, encoded as 27 base62 characters so that string order is creation-time order.

use std::fmt;

use crate::clock::Clock;
use crate::errors::{QuarryError, Result};

const KSUID_EPOCH_SECONDS: i64 = 1_400_000_000;
const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const ENCODED_LENGTH: usize = 27;
const BYTE_LENGTH: usize = 20;
const PAYLOAD_LENGTH: usize = 16;
const MAX_TIMESTAMP_SECONDS: i64 = 0xffff_ffff;

/// A source of random bytes, injectable so tests can make identifiers reproducible.
pub trait RandomSource: Send + Sync {
   fn fill(&self, buf: &mut [u8]);
}

/// Cryptographic randomness from the operating system.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRandom;

impl RandomSource for SystemRandom {
   fn fill(&self, buf: &mut [u8]) {
      getrandom::fill(buf).expect("the operating system's random source failed");
   }
}

pub static SYSTEM_RANDOM: SystemRandom = SystemRandom;

/// A well-formed KSUID. Ordering is string order, which is creation-time order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ksuid(String);

impl Ksuid {
   /// Parses a KSUID, rejecting anything that is not 27 base62 characters within the
   /// 160-bit range.
   pub fn parse(value: &str) -> Result<Ksuid> {
      if !is_ksuid(value) {
         return Err(QuarryError::InvalidRequest(format!("not a KSUID: {value}")));
      }

      Ok(Ksuid(value.to_string()))
   }

   pub fn as_str(&self) -> &str {
      &self.0
   }

   pub fn into_string(self) -> String {
      self.0
   }

   /// The creation time this KSUID carries, in milliseconds since the Unix epoch, to the
   /// second.
   pub fn time_millis(&self) -> i64 {
      let bytes = decode_base62(&self.0).expect("a parsed KSUID always decodes");
      let seconds = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);

      (i64::from(seconds) + KSUID_EPOCH_SECONDS) * 1000
   }
}

impl fmt::Display for Ksuid {
   fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str(&self.0)
   }
}

impl AsRef<str> for Ksuid {
   fn as_ref(&self) -> &str {
      &self.0
   }
}

impl From<Ksuid> for String {
   fn from(ksuid: Ksuid) -> String {
      ksuid.0
   }
}

impl std::str::FromStr for Ksuid {
   type Err = QuarryError;

   fn from_str(value: &str) -> Result<Ksuid> {
      Ksuid::parse(value)
   }
}

impl serde::Serialize for Ksuid {
   fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
      serializer.serialize_str(&self.0)
   }
}

impl<'de> serde::Deserialize<'de> for Ksuid {
   fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Ksuid, D::Error> {
      let value = String::deserialize(deserializer)?;

      Ksuid::parse(&value).map_err(serde::de::Error::custom)
   }
}

fn encode_base62(bytes: &[u8; BYTE_LENGTH]) -> String {
   // Long division of the 160-bit big-endian value by 62, over five 32-bit limbs.
   let mut limbs: [u32; 5] =
      std::array::from_fn(|i| u32::from_be_bytes([bytes[i * 4], bytes[i * 4 + 1], bytes[i * 4 + 2], bytes[i * 4 + 3]]));
   let mut encoded = [b'0'; ENCODED_LENGTH];
   let mut position = ENCODED_LENGTH;

   while limbs.iter().any(|&limb| limb != 0) {
      let mut remainder: u64 = 0;

      for limb in limbs.iter_mut() {
         let value = (remainder << 32) | u64::from(*limb);

         *limb = (value / 62) as u32;
         remainder = value % 62;
      }

      position -= 1;
      encoded[position] = ALPHABET[remainder as usize];
   }

   encoded.iter().map(|&byte| byte as char).collect()
}

fn get_digit_value(character: u8) -> Option<u64> {
   match character {
      b'0'..=b'9' => Some(u64::from(character - b'0')),
      b'A'..=b'Z' => Some(u64::from(character - b'A') + 10),
      b'a'..=b'z' => Some(u64::from(character - b'a') + 36),
      _ => None,
   }
}

fn decode_base62(encoded: &str) -> Option<[u8; BYTE_LENGTH]> {
   // Little-endian 32-bit limbs; the sixth limb catches values past 160 bits.
   let mut limbs = [0u32; 6];

   for character in encoded.bytes() {
      let mut carry = get_digit_value(character)?;

      for limb in limbs.iter_mut() {
         let value = u64::from(*limb) * 62 + carry;

         *limb = value as u32;
         carry = value >> 32;
      }

      if carry != 0 {
         return None;
      }
   }

   if limbs[5] != 0 {
      return None;
   }

   let mut bytes = [0u8; BYTE_LENGTH];

   for (i, limb) in limbs[..5].iter().rev().enumerate() {
      bytes[i * 4..i * 4 + 4].copy_from_slice(&limb.to_be_bytes());
   }

   Some(bytes)
}

fn to_seconds(time_millis: i64) -> Result<u32> {
   let seconds = time_millis.div_euclid(1000) - KSUID_EPOCH_SECONDS;

   if !(0..=MAX_TIMESTAMP_SECONDS).contains(&seconds) {
      return Err(QuarryError::InvalidRequest(format!("time is outside the KSUID range: {time_millis}")));
   }

   Ok(seconds as u32)
}

fn from_parts(seconds: u32, payload: &[u8; PAYLOAD_LENGTH]) -> Ksuid {
   let mut bytes = [0u8; BYTE_LENGTH];

   bytes[..4].copy_from_slice(&seconds.to_be_bytes());
   bytes[4..].copy_from_slice(payload);

   Ksuid(encode_base62(&bytes))
}

/// Checks whether a string is a well-formed KSUID: 27 base62 characters within the
/// 160-bit range.
pub fn is_ksuid(value: &str) -> bool {
   value.len() == ENCODED_LENGTH && decode_base62(value).is_some()
}

/// Generates a KSUID for a time in milliseconds since the Unix epoch.
pub fn generate_ksuid_at(time_millis: i64, random: &dyn RandomSource) -> Result<Ksuid> {
   let mut payload = [0u8; PAYLOAD_LENGTH];

   random.fill(&mut payload);

   Ok(from_parts(to_seconds(time_millis)?, &payload))
}

/// Generates a KSUID for the clock's current time.
pub fn generate_ksuid(clock: &dyn Clock, random: &dyn RandomSource) -> Result<Ksuid> {
   generate_ksuid_at(clock.now(), random)
}

/// The smallest KSUID that can carry a given time, used as a listing start point: every
/// KSUID created at or after that second sorts at or after it.
pub fn get_minimum_ksuid(time_millis: i64) -> Result<Ksuid> {
   let clamped = time_millis.max(KSUID_EPOCH_SECONDS * 1000);

   Ok(from_parts(to_seconds(clamped)?, &[0u8; PAYLOAD_LENGTH]))
}

/// The greatest KSUID of a second (in seconds since the Unix epoch, clamped to the KSUID
/// range): its timestamp, then 16 bytes of `0xFF`. Listing after it starts at the next
/// second.
pub fn get_maximum_ksuid(seconds: i64) -> Ksuid {
   let since_epoch = (seconds - KSUID_EPOCH_SECONDS).clamp(0, MAX_TIMESTAMP_SECONDS) as u32;

   from_parts(since_epoch, &[0xff; PAYLOAD_LENGTH])
}

/// The creation time a KSUID string carries, in milliseconds since the Unix epoch, to the
/// second.
pub fn get_ksuid_time(ksuid: &str) -> Result<i64> {
   Ok(Ksuid::parse(ksuid)?.time_millis())
}

/// The creation time a KSUID string carries, in whole seconds since the Unix epoch.
pub fn get_ksuid_timestamp_seconds(ksuid: &str) -> Result<i64> {
   Ok(get_ksuid_time(ksuid)? / 1000)
}

#[cfg(test)]
mod tests {
   use super::*;

   struct Counting;

   impl RandomSource for Counting {
      fn fill(&self, buf: &mut [u8]) {
         for (i, byte) in buf.iter_mut().enumerate() {
            *byte = i as u8;
         }
      }
   }

   #[test]
   fn round_trips_and_orders() {
      let a = generate_ksuid_at(1_700_000_000_123, &Counting).unwrap();
      let b = generate_ksuid_at(1_700_000_001_000, &Counting).unwrap();

      assert_eq!(a.as_str().len(), 27);
      assert!(a < b);
      assert_eq!(a.time_millis(), 1_700_000_000_000);
      assert_eq!(get_ksuid_timestamp_seconds(b.as_str()).unwrap(), 1_700_000_001);
      assert!(generate_ksuid_at(0, &Counting).is_err());
   }

   #[test]
   fn matches_reference_values() {
      assert_eq!(get_minimum_ksuid(0).unwrap().as_str(), "000000000000000000000000000");
      assert_eq!(get_minimum_ksuid(1_700_000_000_500).unwrap().as_str(), "2YBXZHqCHEdmhp5sdLmoTEW73NQ");
      assert_eq!(generate_ksuid_at(1_700_000_000_500, &Counting).unwrap().as_str(), "2YBXZHqCjn9u9XPqNaTCk9OXKKF");
      assert!(is_ksuid("aWgEPTl1tmebfsQzFP4bxwgy80V"));
      assert!(!is_ksuid("aWgEPTl1tmebfsQzFP4bxwgy80W"));
      assert!(!is_ksuid("zzzzzzzzzzzzzzzzzzzzzzzzzzz"));
      assert!(!is_ksuid("0000000000000000000000000-0"));
   }

   #[test]
   fn the_maximum_ksuid_sorts_after_every_name_of_its_second() {
      let seconds = 1_793_460_000;
      let maximum = get_maximum_ksuid(seconds);
      let name_at = |seconds: i64| generate_ksuid_at(seconds * 1000, &Counting).unwrap();

      assert_eq!(maximum.as_str(), "3LSut34UuQkWtMDOVfRBVEuCOCN");
      assert!(name_at(seconds) < maximum);
      assert!(maximum < name_at(seconds + 1));
      assert_eq!(get_maximum_ksuid(0), get_maximum_ksuid(KSUID_EPOCH_SECONDS));
      assert_eq!(get_maximum_ksuid(0).as_str(), "000007n42DGM5Tflk9n8mt7Fhc7");
      assert_eq!(get_maximum_ksuid(i64::MAX).as_str(), "aWgEPTl1tmebfsQzFP4bxwgy80V");
   }
}
