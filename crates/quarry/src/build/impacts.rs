//! BM25 scoring and impact quantization: how the builder turns a term's frequency in a
//! unit into the one-byte impact a posting stores (docs/formats/lexical.md).

use crate::js_math::js_log;
use crate::schema::index_schema::Bm25;

pub const MAX_IMPACT: u8 = 255;

/// BM25 inverse document frequency: ln(1 + (N - df + 0.5) / (df + 0.5)), with df capped
/// at N so a delta's summed document frequency never makes it negative.
pub fn get_idf(unit_count: f64, document_frequency: f64) -> f64 {
   let df = document_frequency.min(unit_count);

   js_log(1.0 + ((unit_count - df + 0.5) / (df + 0.5)))
}

/// The BM25 score of a term in one unit, before quantization. `average_length` is 1 when
/// the variant has no non-empty units.
#[inline]
pub fn get_bm25_score(idf: f64, term_frequency: f64, unit_length: f64, average_length: f64, parameters: &Bm25) -> f64 {
   let normalized_length = 1.0 - parameters.b + (parameters.b * (unit_length / average_length));

   idf * ((term_frequency * (parameters.k1 + 1.0)) / (term_frequency + (parameters.k1 * normalized_length)))
}

/// Get a segment's impact scale: 255 divided by its largest score, so the largest score
/// maps to 255 and no impact ever clamps. A segment with no scored postings uses 1.
pub fn get_impact_scale(max_score: f64) -> f64 {
   if max_score > 0.0 {
      f64::from(MAX_IMPACT) / max_score
   } else {
      1.0
   }
}

/// Round to the nearest integer with ties toward positive infinity, without the error
/// `floor(x + 0.5)` makes just below one half.
#[inline]
fn round_half_up(value: f64) -> f64 {
   let floor = value.floor();

   if value - floor >= 0.5 {
      floor + 1.0
   } else {
      floor
   }
}

/// Quantize a score to its one-byte impact: min(255, max(1, round(score x scale))).
#[inline]
pub fn quantize_impact(score: f64, impact_scale: f64) -> u8 {
   let rounded = round_half_up(score * impact_scale);

   f64::from(MAX_IMPACT).min(rounded.max(1.0)) as u8
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn rounds_halves_up_and_clamps() {
      assert_eq!(round_half_up(0.49999999999999994), 0.0);
      assert_eq!(round_half_up(2.5), 3.0);
      assert_eq!(quantize_impact(0.0, 10.0), 1);
      assert_eq!(quantize_impact(1000.0, 10.0), 255);
      assert_eq!(quantize_impact(12.45, 1.0), 12);
      assert_eq!(get_impact_scale(0.0), 1.0);
   }

   #[test]
   fn caps_document_frequency() {
      assert_eq!(get_idf(10.0, 20.0), get_idf(10.0, 10.0));
      assert!(get_idf(10.0, 10.0) > 0.0);
   }
}
