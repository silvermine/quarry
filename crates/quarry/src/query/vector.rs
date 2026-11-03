//! Vector retrieval: partition probes over binary signatures, then int8 rescoring, per
//! segment, folded into one list (docs/ranking.md).

use std::collections::HashMap;

use crate::errors::Result;
use crate::formats::vectors::{get_int8_similarity, get_signature, hamming, quantize_int8, PartitionDirectory, NO_CHILD};
use crate::manifest::segment_entry::VectorFieldRecord;
use crate::query::request::NormalizedRequest;
use crate::query::segment_reader::RowRange;
use crate::query::segment_state::SegmentState;

// Every request costs a worker processor time, and every byte shares its one network
// link, so each read merges across the gap that balances the two for what it reads
// (docs/query.md#the-cold-path).
const OVERSAMPLE_FACTOR: f64 = 8.0;
const PROBE_FACTOR: f64 = 6.0;
const RESCORE_GAP_BYTES: usize = 32768;
const PROBE_GAP_BYTES: usize = 65536;
const ROW_MAP_GAP_BYTES: usize = 8192;
const ROW_OWNER_BYTES: usize = 8;

/// A document's vector score, with its best child.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorScore {
   pub segment_index: usize,
   pub ordinal: u32,
   pub score: f64,
   pub best_row: u32,

   /// The best row's child index, or `None` for a document-level vector.
   pub best_child_index: Option<u32>,
}

/// A contiguous run of matrix rows: a probed partition, or every row of an unpartitioned
/// field.
pub type ProbeRange = RowRange;

/// A row chosen for rescoring, with its owner read from the probed row map entries.
struct SelectedRow {
   row: usize,
   document: u32,
   child: u32,
}

#[inline]
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
   u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

struct RowSelection<'a> {
   ranges: &'a [ProbeRange],
   scanned: &'a [&'a [u8]],
   owners: &'a [&'a [u8]],
   signature: &'a [u8],
   width: usize,
   limit: usize,
}

/// Pick the `limit` eligible rows nearest the query signature by Hamming distance, ties to
/// the lower row. Distances are small integers, so a histogram finds the cutoff distance
/// in one pass and a second pass collects rows in ascending row order, with no sort.
///
/// Each probed range's owners are read straight from its row map bytes, which gives the
/// same owners as laying them out at their row numbers without a buffer the size of the
/// whole field.
///
/// Returns the selected rows, ascending.
fn select_nearest_rows(selection: &RowSelection<'_>, mut is_eligible: impl FnMut(u32) -> bool) -> Vec<SelectedRow> {
   let RowSelection { ranges, scanned, owners, signature, width, limit } = *selection;
   let total: usize = ranges.iter().map(|range| range.count).sum();
   let mut histogram = vec![0u32; (width * 8) + 1];
   let mut distances: Vec<u16> = Vec::with_capacity(total);

   for (index, range) in ranges.iter().enumerate() {
      let rows = &scanned[index][..range.count * width];
      let range_owners = owners[index];

      for (i, row) in rows.chunks_exact(width).enumerate() {
         if !is_eligible(u32_at(range_owners, i * ROW_OWNER_BYTES)) {
            distances.push(0xffff);
            continue;
         }

         let distance = hamming(row, signature);

         distances.push(distance as u16);
         histogram[distance as usize] += 1;
      }
   }

   let mut cutoff = 0usize;
   let mut below = 0usize;

   while cutoff < histogram.len() && below + (histogram[cutoff] as usize) < limit {
      below += histogram[cutoff] as usize;
      cutoff += 1;
   }

   let mut selected: Vec<SelectedRow> = Vec::with_capacity(limit);
   let mut at_cutoff = limit - below;
   let mut position = 0usize;

   for (index, range) in ranges.iter().enumerate() {
      let range_owners = owners[index];

      for i in 0..range.count {
         let distance = distances[position] as usize;

         position += 1;

         let take = if distance < cutoff {
            true
         } else if distance == cutoff && at_cutoff > 0 {
            at_cutoff -= 1;
            true
         } else {
            false
         };

         if take {
            let at = i * ROW_OWNER_BYTES;

            selected.push(SelectedRow { row: range.start + i, document: u32_at(range_owners, at), child: u32_at(range_owners, at + 4) });
         }
      }
   }

   selected
}

fn rank_partitions(signature: &[u8], centroids: &[u8], offsets: &[u32], width: usize) -> Vec<usize> {
   let count = offsets.len() - 1;
   let mut ranked: Vec<(u32, usize)> = (0..count).map(|p| (hamming(signature, &centroids[p * width..(p + 1) * width]), p)).collect();

   // Partitions are distinct, so the unstable sort by (distance, partition) has one
   // possible result: nearest first, ties by partition.
   ranked.sort_unstable();
   ranked.into_iter().map(|(_distance, p)| p).collect()
}

/// The nearest partitions until their row counts reach the probe target, ascending by
/// first row, or every row for an unpartitioned field.
fn get_probe_ranges(directory: Option<&PartitionDirectory>, rows: usize, signature: &[u8], width: usize, target: usize) -> Vec<ProbeRange> {
   let directory = match directory {
      Some(directory) => directory,
      None => return vec![ProbeRange { start: 0, count: rows }],
   };

   let mut ranges: Vec<ProbeRange> = Vec::new();
   let mut scanned = 0usize;

   for p in rank_partitions(signature, &directory.centroids, &directory.offsets, width) {
      if scanned >= target {
         break;
      }

      let count = (directory.offsets[p + 1] - directory.offsets[p]) as usize;

      ranges.push(ProbeRange { start: directory.offsets[p] as usize, count });
      scanned += count;
   }

   // Stable, so an empty partition that shares its start with the next keeps its place.
   ranges.sort_by_key(|range| range.start);
   ranges
}

/// Choose the row ranges to scan: the nearest partitions until their row counts reach the
/// probe target, or every row for an unpartitioned field.
async fn choose_probe_ranges(
   segment: &SegmentState,
   record: &VectorFieldRecord,
   signature: &[u8],
   target: usize,
) -> Result<Vec<ProbeRange>> {
   let directory = segment.reader.get_partition_directory(record).await?;

   Ok(get_probe_ranges(directory.as_deref(), record.rows as usize, signature, record.dims as usize / 8, target))
}

/// The per-segment budgets: how many rows to keep for rescoring (the oversample) and how
/// many rows to probe. The epoch's budgets are shared by its segments in proportion to
/// their rows, so a query's work stays that of one segment however many segments a base
/// is split into.
fn get_budgets(rows: f64, depth: f64, vector_scan_target: f64, epoch_rows: f64) -> (usize, usize) {
   let share = if epoch_rows > 0.0 { rows / epoch_rows } else { 1.0 };
   let oversample = rows.min(depth.max((OVERSAMPLE_FACTOR * depth * share).ceil()));
   let target = (PROBE_FACTOR * oversample).max((vector_scan_target * share).ceil());

   (oversample as usize, target as usize)
}

/// Rescore the selected rows and fold them into documents by maximum similarity, keeping
/// each document where it was first met.
fn fold_rows<'a>(
   selected: Vec<SelectedRow>,
   segment_index: usize,
   int8_query: &[i8],
   row_bytes: impl Fn(usize) -> Option<&'a [u8]>,
) -> Vec<VectorScore> {
   let mut by_document: HashMap<u32, usize> = HashMap::with_capacity(selected.len());
   let mut scores: Vec<VectorScore> = Vec::with_capacity(selected.len());

   for SelectedRow { row, document, child } in selected {
      // A row the read did not return scores as an all-zero vector would.
      let score = match row_bytes(row) {
         Some(bytes) => get_int8_similarity(bytes, 0, int8_query),
         None => 0.0,
      };

      let best = VectorScore {
         segment_index,
         ordinal: document,
         score,
         best_row: row as u32,
         best_child_index: if child == NO_CHILD { None } else { Some(child) },
      };

      match by_document.get(&document) {
         Some(&slot) => {
            if score > scores[slot].score {
               scores[slot] = best;
            }
         }
         None => {
            by_document.insert(document, scores.len());
            scores.push(best);
         }
      }
   }

   scores
}

/// Retrieve vector candidates from one segment (docs/ranking.md#vector-retrieval): probe
/// partitions, keep the oversample of nearest eligible signatures, rescore them by int8
/// dot product, and fold rows into documents by maximum similarity.
///
/// Returns each matched eligible document's best similarity, in the order each document
/// was first met.
pub async fn search_segment_vectors(
   segment: &SegmentState,
   segment_index: usize,
   request: &NormalizedRequest,
   epoch_rows: u64,
) -> Result<Vec<VectorScore>> {
   let query = match &request.vector {
      Some(query) => query,
      None => return Ok(Vec::new()),
   };

   let record = match segment.reader.entry.vectors.get(&query.field) {
      Some(record) => record,
      None => return Ok(Vec::new()),
   };

   let width = record.dims as usize / 8;
   let i8_dims = record.i8_dims as usize;
   let signature = get_signature(&query.values);
   let (oversample, target) = get_budgets(record.rows as f64, request.depth as f64, request.vector_scan_target as f64, epoch_rows as f64);

   let ranges = choose_probe_ranges(segment, record, &signature, target).await?;

   // The probed rows' owners come with their signatures, in the same round, and nearby
   // partitions share reads.
   let (scanned, owner_bytes) = futures::try_join!(
      segment.reader.read_matrix_ranges(&record.binary, width, &ranges, PROBE_GAP_BYTES / width),
      segment.reader.read_matrix_ranges(&record.rowmap, ROW_OWNER_BYTES, &ranges, ROW_MAP_GAP_BYTES / ROW_OWNER_BYTES),
   )?;

   let scanned: Vec<&[u8]> = scanned.iter().map(|bytes| &bytes[..]).collect();
   let owners: Vec<&[u8]> = owner_bytes.iter().map(|bytes| &bytes[..]).collect();
   let selection = RowSelection { ranges: &ranges, scanned: &scanned, owners: &owners, signature: &signature, width, limit: oversample };
   let selected = select_nearest_rows(&selection, |ordinal| segment.is_eligible(ordinal));

   let int8_query = quantize_int8(&query.values, i8_dims);
   let wanted: Vec<usize> = selected.iter().map(|row| row.row).collect();
   let rescore_gap = RESCORE_GAP_BYTES.checked_div(i8_dims).unwrap_or(usize::MAX);
   let rescore_rows = segment.reader.read_matrix_rows(&record.i8, i8_dims, &wanted, rescore_gap).await?;

   Ok(fold_rows(selected, segment_index, &int8_query, |row| rescore_rows.get(&row).map(|bytes| &bytes[..])))
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::formats::header::HEADER_SIZE;
   use crate::formats::vectors::parse_partition_directory;

   fn select_all(limit: usize, signatures: &[u8], owners: &[u8], width: usize, signature: &[u8]) -> Vec<usize> {
      let count = owners.len() / ROW_OWNER_BYTES;
      let ranges = [ProbeRange { start: 0, count }];
      let selection = RowSelection { ranges: &ranges, scanned: &[signatures], owners: &[owners], signature, width, limit };

      select_nearest_rows(&selection, |ordinal| ordinal != 1).into_iter().map(|row| row.row).collect()
   }

   #[test]
   fn selects_nearest_eligible_rows_with_ties_to_the_lower_row() {
      // Rows at distances 3, 0 (ineligible), 1, 1, 0 from an all-zero query.
      let signatures = [7u8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
      let mut owners = Vec::new();

      for ordinal in [0u32, 1, 2, 3, 4] {
         owners.extend_from_slice(&ordinal.to_le_bytes());
         owners.extend_from_slice(&NO_CHILD.to_le_bytes());
      }

      assert_eq!(select_all(2, &signatures, &owners, 4, &[0; 4]), vec![2, 4]);
      assert_eq!(select_all(3, &signatures, &owners, 4, &[0; 4]), vec![2, 3, 4]);
      assert_eq!(select_all(9, &signatures, &owners, 4, &[0; 4]), vec![0, 2, 3, 4]);
      assert_eq!(select_all(0, &signatures, &owners, 4, &[0; 4]), Vec::<usize>::new());
   }

   #[test]
   fn folds_rows_into_documents_by_maximum_similarity_in_first_met_order() {
      let selected = vec![
         SelectedRow { row: 0, document: 5, child: 0 },
         SelectedRow { row: 1, document: 2, child: NO_CHILD },
         SelectedRow { row: 2, document: 5, child: 1 },
         SelectedRow { row: 3, document: 5, child: 2 },
      ];
      let rows: [&[u8]; 4] = [&[1], &[3], &[2], &[2]];
      let scores = fold_rows(selected, 4, &[1], |row| if row == 1 { None } else { Some(rows[row]) });

      assert_eq!(scores.len(), 2);
      assert_eq!((scores[0].ordinal, scores[0].best_row, scores[0].best_child_index), (5, 2, Some(1)));
      assert_eq!((scores[1].ordinal, scores[1].score, scores[1].best_child_index), (2, 0.0, None));
   }

   /// Replays golden per-segment vector search results dumped over a real index: set
   /// QUARRY_VECTOR_GOLDEN to its output directory and QUARRY_VECTOR_SEGMENTS to the
   /// index's serving segments directory.
   #[test]
   #[ignore]
   fn matches_the_golden_results_on_a_real_index() {
      let golden = std::path::PathBuf::from(std::env::var("QUARRY_VECTOR_GOLDEN").unwrap());
      let segments = std::path::PathBuf::from(std::env::var("QUARRY_VECTOR_SEGMENTS").unwrap());
      let expected: serde_json::Value = serde_json::from_slice(&std::fs::read(golden.join("expected.json")).unwrap()).unwrap();
      let epoch_rows = expected["epochRows"].as_f64().unwrap();
      let queries: Vec<Vec<f32>> = (0..expected["queries"].as_array().unwrap().len())
         .map(|qi| {
            std::fs::read(golden.join(format!("q{}.f32", qi)))
               .unwrap()
               .chunks_exact(4)
               .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
               .collect()
         })
         .collect();

      for (qi, query) in expected["queries"].as_array().unwrap().iter().enumerate() {
         assert_eq!(hex::encode(get_signature(&queries[qi])), query["signature"].as_str().unwrap());

         let int8: Vec<i8> = query["int8"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap() as i8).collect();

         assert_eq!(quantize_int8(&queries[qi], 1024), int8);
      }

      let mut compared = 0;

      for segment in expected["segments"].as_array().unwrap() {
         let id = segment["id"].as_str().unwrap();
         let dir = segments.join(id).join("vec/contentVector");
         let rows = segment["rows"].as_u64().unwrap() as usize;
         let dims = segment["dims"].as_u64().unwrap() as usize;
         let i8_dims = segment["i8Dims"].as_u64().unwrap() as usize;
         let width = dims / 8;
         let directory = parse_partition_directory(&std::fs::read(golden.join(format!("{}.partitions.bin", id))).unwrap(), dims).unwrap();
         let binary = std::fs::read(dir.join("binary.bin")).unwrap();
         let rowmap = std::fs::read(dir.join("rowmap.bin")).unwrap();
         let i8_rows = std::fs::read(dir.join("i8.bin")).unwrap();
         let offsets: Vec<u32> = segment["offsets"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u32).collect();

         assert_eq!(directory.offsets, offsets);

         for (qi, result) in segment["results"].as_array().unwrap().iter().enumerate() {
            let depth = result["depth"].as_f64().unwrap();
            let signature = get_signature(&queries[qi]);
            let (oversample, target) = get_budgets(rows as f64, depth, 48000.0, epoch_rows);
            let ranges = get_probe_ranges(Some(&directory), rows, &signature, width, target);
            let scanned: Vec<&[u8]> =
               ranges.iter().map(|r| &binary[HEADER_SIZE + r.start * width..HEADER_SIZE + (r.start + r.count) * width]).collect();
            let owners: Vec<&[u8]> =
               ranges.iter().map(|r| &rowmap[HEADER_SIZE + r.start * 8..HEADER_SIZE + (r.start + r.count) * 8]).collect();
            let selection =
               RowSelection { ranges: &ranges, scanned: &scanned, owners: &owners, signature: &signature, width, limit: oversample };
            let selected = select_nearest_rows(&selection, |ordinal| ordinal % 7 != 3);
            let int8_query = quantize_int8(&queries[qi], i8_dims);
            let scores =
               fold_rows(selected, 0, &int8_query, |row| Some(&i8_rows[HEADER_SIZE + row * i8_dims..HEADER_SIZE + (row + 1) * i8_dims]));
            let actual: Vec<serde_json::Value> = scores
               .iter()
               .map(|s| serde_json::json!([s.ordinal, hex::encode(s.score.to_le_bytes()), s.best_row, s.best_child_index]))
               .collect();

            assert_eq!(&actual, result["scores"].as_array().unwrap(), "segment {} query {}", id, qi);
            compared += actual.len();
         }
      }

      assert!(compared > 0);
      eprintln!("compared {} vector scores", compared);
   }
}
