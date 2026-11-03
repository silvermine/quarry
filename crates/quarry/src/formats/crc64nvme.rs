//! CRC-64/NVME checksums, in the base64 form object stores report them.
//!
//! CRC-64/NVME uses the reflected polynomial 0x9a6c9329ac4bc9b5 with an initial value and
//! final XOR of all ones. S3 computes it by default for new objects, so a checksum
//! computed here can be compared with what S3 reports.

use base64::Engine;

const REFLECTED_POLY: u64 = 0x9a6c_9329_ac4b_c9b5;

const TABLE: [u64; 256] = build_table();

const fn build_table() -> [u64; 256] {
   let mut table = [0u64; 256];
   let mut i = 0;

   while i < 256 {
      let mut value = i as u64;
      let mut bit = 0;

      while bit < 8 {
         value = if (value & 1) == 1 { (value >> 1) ^ REFLECTED_POLY } else { value >> 1 };
         bit += 1;
      }

      table[i] = value;
      i += 1;
   }

   table
}

/// Incremental CRC-64/NVME calculator, for checksumming data that arrives in pieces.
#[derive(Debug, Clone, Copy)]
pub struct Crc64Nvme {
   state: u64,
}

impl Default for Crc64Nvme {
   fn default() -> Crc64Nvme {
      Crc64Nvme::new()
   }
}

impl Crc64Nvme {
   pub fn new() -> Crc64Nvme {
      Crc64Nvme { state: u64::MAX }
   }

   /// Add the next bytes of the data.
   pub fn update(&mut self, bytes: &[u8]) -> &mut Self {
      let mut state = self.state;

      for &byte in bytes {
         state = (state >> 8) ^ TABLE[((state ^ u64::from(byte)) & 0xff) as usize];
      }

      self.state = state;
      self
   }

   /// The checksum of every byte added so far.
   pub fn digest(&self) -> u64 {
      self.state ^ u64::MAX
   }

   /// The checksum as S3 reports it: base64 of the big-endian 8-byte value.
   pub fn digest_base64(&self) -> String {
      base64::engine::general_purpose::STANDARD.encode(self.digest().to_be_bytes())
   }
}

/// Compute the CRC-64/NVME checksum of some bytes, as base64 of the big-endian value.
pub fn crc64nvme_base64(bytes: &[u8]) -> String {
   Crc64Nvme::new().update(bytes).digest_base64()
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn matches_the_standard_check_value() {
      assert_eq!(Crc64Nvme::new().update(b"123456789").digest(), 0xae8b_1486_0a79_9888);
   }

   #[test]
   fn checksums_incrementally_and_in_base64() {
      let mut pieces = Crc64Nvme::new();

      pieces.update(b"1234").update(b"").update(b"56789");
      assert_eq!(pieces.digest(), 0xae8b_1486_0a79_9888);
      assert_eq!(crc64nvme_base64(b"123456789"), "rosUhgp5mIg=");
      assert_eq!(crc64nvme_base64(b""), "AAAAAAAAAAA=");
   }
}
