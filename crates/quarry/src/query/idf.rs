//! Inverse document frequency, as scoring and synonym weighting compute it
//! (docs/ranking.md).

use crate::js_math::js_log;

/// Get a term's query-time IDF, ln(1 + (N - df + 0.5) / (df + 0.5)), with N raised to df
/// when a count runs ahead of the unit total.
pub fn get_idf(document_frequency: f64, unit_count: f64) -> f64 {
   let count = unit_count.max(document_frequency);

   js_log(1.0 + ((count - document_frequency + 0.5) / (document_frequency + 0.5)))
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn raises_the_unit_count_to_the_document_frequency() {
      assert_eq!(get_idf(10.0, 5.0), get_idf(10.0, 10.0));
      assert_eq!(get_idf(1.0, 1.0), (1.0f64 + (0.5 / 1.5)).ln());
   }
}
