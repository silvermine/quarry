//! Vector retrieval: partition probes over binary signatures, then int8 rescoring, per
//! segment, folded into one list (docs/ranking.md).

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use bytes::Bytes;
use futures::future::try_join_all;

use crate::errors::Result;
use crate::formats::vectors::{
   get_int8_dot, get_int8_similarity, get_query_planes, get_signature, get_weighted_hamming, hamming, quantize_int8, Centroids,
   PartitionDirectory, NO_CHUNK, QUERY_BITS,
};
use crate::manifest::segment_entry::VectorFieldRecord;
use crate::query::request::{NormalizedRequest, QueryVector, VectorScreening};
use crate::query::segment_reader::RowRange;
use crate::query::segment_state::SegmentState;

// Every request costs a worker processor time, and every byte shares its one network
// link, so each read merges across the gap that balances the two for what it reads
// (docs/query.md#the-cold-path).
const PROBE_FACTOR: f64 = 6.0;
const RESCORE_GAP_BYTES: usize = 32768;
const PROBE_GAP_BYTES: usize = 65536;
const ROW_MAP_GAP_BYTES: usize = 8192;

/// A read of a local copy has no request to save, but it copies the bytes between the
/// rows, so a narrower gap costs less.
const LOCAL_RESCORE_GAP_BYTES: usize = 16384;

/// Weighted screening calculates the full distance for this share of the probed rows, and
/// for at least this many times its budget of rows.
const FIRST_PASS_SHARE: f64 = 0.2;
const FIRST_PASS_FACTOR: usize = 2;

const ROW_OWNER_BYTES: usize = 8;
const INELIGIBLE: u16 = u16::MAX;

/// A document's vector score, with its best chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorScore {
   pub segment_index: usize,
   pub ordinal: u32,
   pub score: f64,
   pub best_row: u32,

   /// The best row's chunk index, or `None` for a document-level vector.
   pub best_chunk_index: Option<u32>,
}

/// A contiguous run of matrix rows: a probed partition, or every row of an unpartitioned
/// field.
pub type ProbeRange = RowRange;

/// A row chosen for rescoring, with its owner read from the probed row map entries.
struct SelectedRow {
   row: usize,
   document: u32,
   chunk: u32,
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
   rows_per_document: usize,
}

/// Pick the `limit` eligible rows nearest the query signature by Hamming distance, ties to
/// the lower row, keeping at most `rows_per_document` rows of any one document, so a few
/// documents with many near rows cannot fill the selection by themselves.
///
/// Each probed range's owners are read straight from its row map bytes, which gives the
/// same owners as laying them out at their row numbers without a buffer the size of the
/// whole field.
///
/// Returns the selected rows, ascending.
fn select_nearest_rows(selection: &RowSelection<'_>, mut is_eligible: impl FnMut(u32) -> bool) -> Vec<SelectedRow> {
   let RowSelection { ranges, scanned, owners, signature, width, limit, rows_per_document } = *selection;
   let total: usize = ranges.iter().map(|range| range.count).sum();
   let mut histogram = vec![0usize; (width * 8) + 1];
   let mut distances: Vec<u16> = Vec::with_capacity(total);

   for (index, range) in ranges.iter().enumerate() {
      let rows = &scanned[index][..range.count * width];
      let range_owners = owners[index];

      for (i, row) in rows.chunks_exact(width).enumerate() {
         if !is_eligible(u32_at(range_owners, i * ROW_OWNER_BYTES)) {
            distances.push(INELIGIBLE);
            continue;
         }

         let distance = hamming(row, signature);

         distances.push(distance as u16);
         histogram[distance as usize] += 1;
      }
   }

   let range_starts: Vec<usize> = ranges.iter().scan(0, |start, range| Some(std::mem::replace(start, *start + range.count))).collect();
   let owner_at = |position: usize| -> (usize, usize) {
      let index = range_starts.partition_point(|&start| start <= position) - 1;

      (index, (position - range_starts[index]) * ROW_OWNER_BYTES)
   };
   let document_at = |position: usize| {
      let (index, at) = owner_at(position);

      u32_at(owners[index], at)
   };

   pick_positions(&distances, &histogram, limit, rows_per_document, document_at)
      .into_iter()
      .map(|position| {
         let (index, at) = owner_at(position);

         SelectedRow {
            row: ranges[index].start + (at / ROW_OWNER_BYTES),
            document: u32_at(owners[index], at),
            chunk: u32_at(owners[index], at + 4),
         }
      })
      .collect()
}

/// The positions of the `limit` nearest eligible rows, at most `rows_per_document` of any
/// one document, in ascending order.
fn pick_positions<D: Hash + Eq>(
   distances: &[u16],
   histogram: &[usize],
   limit: usize,
   rows_per_document: usize,
   document_at: impl Fn(usize) -> D,
) -> Vec<usize> {
   let positions = list_nearest_positions(distances, histogram, limit);

   if is_over_limit(&positions, rows_per_document, &document_at) {
      return list_nearest_positions_per_document(distances, histogram, limit, rows_per_document, document_at);
   }

   positions
}

/// The probed rows of one segment.
struct ScannedRows {
   ranges: Vec<ProbeRange>,
   signatures: Vec<Bytes>,
   owners: Vec<Bytes>,
}

/// Pick the `limit` rows of all segments together that are nearest to the query's planes,
/// among the eligible ones, ties to the lower segment and row, with at most
/// `rows_per_document` rows of any one document (docs/ranking.md#weighted-screening).
///
/// Returns each segment's selected rows, ascending.
fn select_weighted_rows(
   scans: &[ScannedRows],
   planes: &[Vec<u8>; QUERY_BITS],
   limit: usize,
   rows_per_document: usize,
   is_eligible: impl Fn(usize, u32) -> bool,
) -> Vec<Vec<SelectedRow>> {
   let width = planes[0].len();
   let farthest = ((1usize << QUERY_BITS) - 1) * width * 8;

   // Each distance has 16 bits. Only vectors of more than 4,368 dimensions need the
   // shift, which drops the lowest bits of their distances.
   let shift = (0..).find(|shift| farthest >> shift < INELIGIBLE as usize).unwrap_or(0);
   let mut first_histogram = vec![0usize; (width * 8) + 1];
   let mut first_distances: Vec<u16> = Vec::new();

   // Where each probed range starts among the distances, with its segment and its place there.
   let mut starts: Vec<(usize, usize, usize)> = Vec::new();

   for (segment, scan) in scans.iter().enumerate() {
      for (index, range) in scan.ranges.iter().enumerate() {
         starts.push((first_distances.len(), segment, index));

         let rows = scan.signatures[index][..range.count * width].chunks_exact(width);

         first_distances.extend(rows.zip(scan.owners[index].chunks_exact(ROW_OWNER_BYTES)).map(|(row, owner)| {
            if !is_eligible(segment, u32_at(owner, 0)) {
               return INELIGIBLE;
            }

            let distance = hamming(row, &planes[QUERY_BITS - 1]);

            first_histogram[distance as usize] += 1;
            distance as u16
         }));
      }
   }

   let locate = |position: usize| -> (usize, SelectedRow) {
      let (start, segment, index) = starts[starts.partition_point(|&(start, _, _)| start <= position) - 1];
      let offset = position - start;
      let owners = &scans[segment].owners[index];
      let row = SelectedRow {
         row: scans[segment].ranges[index].start + offset,
         document: u32_at(owners, offset * ROW_OWNER_BYTES),
         chunk: u32_at(owners, (offset * ROW_OWNER_BYTES) + 4),
      };

      (segment, row)
   };
   let document_at = |position: usize| {
      let (segment, row) = locate(position);

      (segment, row.document)
   };
   let limit = limit.min(first_distances.len());
   let pick_within = |farthest_kept: usize| -> Vec<usize> {
      let mut histogram = vec![0usize; (farthest >> shift) + 1];
      let signatures = scans.iter().flat_map(|scan| {
         scan.ranges.iter().zip(&scan.signatures).flat_map(|(range, bytes)| bytes[..range.count * width].chunks_exact(width))
      });
      let distances: Vec<u16> = signatures
         .zip(&first_distances)
         .map(|(row, &first)| {
            if first as usize > farthest_kept {
               return INELIGIBLE;
            }

            let distance = get_weighted_hamming(row, planes) as usize >> shift;

            histogram[distance] += 1;
            distance as u16
         })
         .collect();

      pick_positions(&distances, &histogram, limit, rows_per_document, document_at)
   };
   let wanted = (FIRST_PASS_FACTOR * limit).max((FIRST_PASS_SHARE * first_distances.len() as f64) as usize);
   let farthest_kept = get_cutoff(&first_histogram, wanted);
   let mut positions = pick_within(farthest_kept);

   // The rows that the first pass kept can be of too few documents for the limit.
   if positions.len() < limit && first_histogram[farthest_kept + 1..].iter().any(|&count| count > 0) {
      positions = pick_within(width * 8);
   }

   let mut selected: Vec<Vec<SelectedRow>> = scans.iter().map(|_| Vec::new()).collect();

   for position in positions {
      let (segment, row) = locate(position);

      selected[segment].push(row);
   }

   selected
}

/// The lowest distance within which a histogram has `wanted` rows, or its last distance.
fn get_cutoff(histogram: &[usize], wanted: usize) -> usize {
   let mut within = 0;

   histogram
      .iter()
      .position(|count| {
         within += count;
         within >= wanted
      })
      .unwrap_or(histogram.len() - 1)
}

/// The positions of the `limit` nearest eligible rows, ties to the lower position, in
/// ascending order. Distances are small integers, so the histogram finds the cutoff
/// distance and one pass collects the rows, with no sort.
fn list_nearest_positions(distances: &[u16], histogram: &[usize], limit: usize) -> Vec<usize> {
   let mut cutoff = 0usize;
   let mut below = 0usize;

   while cutoff < histogram.len() && below + histogram[cutoff] < limit {
      below += histogram[cutoff];
      cutoff += 1;
   }

   let mut positions: Vec<usize> = Vec::with_capacity(limit);
   let mut at_cutoff = limit - below;

   for (position, &distance) in distances.iter().enumerate() {
      let distance = distance as usize;
      let is_taken = distance < cutoff || (distance == cutoff && at_cutoff > 0);

      if is_taken {
         if distance == cutoff {
            at_cutoff -= 1;
         }

         positions.push(position);
      }
   }

   positions
}

fn is_over_limit<D: Hash + Eq>(positions: &[usize], rows_per_document: usize, document_at: impl Fn(usize) -> D) -> bool {
   if positions.len() <= rows_per_document {
      return false;
   }

   let mut counts: HashMap<D, usize> = HashMap::with_capacity(positions.len());

   positions.iter().any(|&position| {
      let count = counts.entry(document_at(position)).or_insert(0);

      *count += 1;
      *count > rows_per_document
   })
}

/// As `list_nearest_positions`, but skipping each row past its document's first
/// `rows_per_document`. Rows are visited by distance, then position, through a counting
/// sort, so this runs only when the limit changes the result.
fn list_nearest_positions_per_document<D: Hash + Eq>(
   distances: &[u16],
   histogram: &[usize],
   limit: usize,
   rows_per_document: usize,
   document_at: impl Fn(usize) -> D,
) -> Vec<usize> {
   let mut starts: Vec<usize> = histogram.iter().scan(0, |start, &count| Some(std::mem::replace(start, *start + count))).collect();
   let mut by_distance = vec![0usize; histogram.iter().sum()];

   for (position, &distance) in distances.iter().enumerate() {
      if distance != INELIGIBLE {
         by_distance[starts[distance as usize]] = position;
         starts[distance as usize] += 1;
      }
   }

   let mut counts: HashMap<D, usize> = HashMap::with_capacity(limit);
   let mut positions: Vec<usize> = Vec::with_capacity(limit);

   for position in by_distance {
      if positions.len() == limit {
         break;
      }

      let count = counts.entry(document_at(position)).or_insert(0);

      if *count < rows_per_document {
         *count += 1;
         positions.push(position);
      }
   }

   positions.sort_unstable();
   positions
}

/// The query vector, with its signature, for ranking partitions.
struct ProbeQuery<'a> {
   values: &'a [f32],
   signature: &'a [u8],
}

/// Rank partitions nearest first, ties by partition: by Hamming distance to signature
/// centroids, or by descending dot product with int8 centroids.
fn rank_partitions(query: &ProbeQuery<'_>, centroids: &Centroids, count: usize) -> Vec<usize> {
   // Partitions are distinct, so each unstable sort by (key, partition) has one possible
   // result.
   let mut ranked: Vec<(i64, usize)> = match centroids {
      Centroids::Signatures(signatures) => {
         let width = query.signature.len();

         (0..count).map(|p| (i64::from(hamming(query.signature, &signatures[p * width..(p + 1) * width])), p)).collect()
      }
      Centroids::Int8(vectors) => {
         // The centroids have every dimension, so the query is quantized over all of them.
         let dims = query.values.len();
         let int8 = quantize_int8(query.values, dims);

         (0..count).map(|p| (-i64::from(get_int8_dot(&int8, &vectors[p * dims..(p + 1) * dims])), p)).collect()
      }
   };

   ranked.sort_unstable();
   ranked.into_iter().map(|(_key, p)| p).collect()
}

/// The nearest partitions until their row counts reach the probe target, ascending by
/// first row, or every row for an unpartitioned field.
fn get_probe_ranges(directory: Option<&PartitionDirectory>, rows: usize, query: &ProbeQuery<'_>, target: usize) -> Vec<ProbeRange> {
   let directory = match directory {
      Some(directory) => directory,
      None => return vec![ProbeRange { start: 0, count: rows }],
   };

   let mut ranges: Vec<ProbeRange> = Vec::new();
   let mut scanned = 0usize;

   for p in rank_partitions(query, &directory.centroids, directory.offsets.len() - 1) {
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
   query: &ProbeQuery<'_>,
   target: usize,
) -> Result<Vec<ProbeRange>> {
   let directory = segment.reader.get_partition_directory(record).await?;

   Ok(get_probe_ranges(directory.as_deref(), record.rows as usize, query, target))
}

/// The per-segment budgets: how many rows to keep for rescoring (the oversample) and how
/// many rows to probe. The epoch's budgets are shared by its segments in proportion to
/// their rows, so a query's work stays that of one segment however many segments a base
/// is split into.
fn get_budgets(rows: f64, depth: f64, factor: f64, vector_scan_target: f64, epoch_rows: f64) -> (usize, usize) {
   let share = if epoch_rows > 0.0 { rows / epoch_rows } else { 1.0 };
   let oversample = rows.min(depth.max((factor * depth * share).ceil()));
   let target = (PROBE_FACTOR * oversample).max((vector_scan_target * share).ceil());

   (oversample as usize, target as usize)
}

/// How a document's other rows add to its score: each row after the best counts for
/// `decay` raised to its place after the best, and only by how far it is above `floor`.
/// A list scored by similarity above a floor passes that floor, so each row earns what it
/// would earn alone, decayed; a ranked list passes 0.
#[derive(Debug, Clone, Copy)]
pub struct Breadth {
   pub decay: f64,
   pub floor: f64,
}

/// A document's breadth score: its best row's similarity, plus each further row's share
/// above the floor, best first, decayed. A row at or below the floor adds nothing, so more
/// rows never lower a document.
fn get_breadth_score(rows: &mut [f64], breadth: Breadth) -> f64 {
   rows.sort_by(|a, b| b.total_cmp(a));

   let mut total = rows[0];
   let mut weight = breadth.decay;

   for &score in &rows[1..] {
      total += weight * (score - breadth.floor).max(0.0);
      weight *= breadth.decay;
   }

   total
}

/// Rescore the selected rows, whose int8 rows are `rows` in the same order, and fold them
/// into documents by maximum similarity, keeping each document where it was first met. A
/// breadth decay above 0 adds the document's other rescored rows to its score
/// (docs/ranking.md#vector-retrieval).
fn fold_rows(
   selected: Vec<SelectedRow>,
   segment_index: usize,
   int8_query: &[i8],
   breadth: Breadth,
   rows: &[impl AsRef<[u8]>],
) -> Vec<VectorScore> {
   let mut by_document: HashMap<u32, usize> = HashMap::with_capacity(selected.len());
   let mut scores: Vec<VectorScore> = Vec::with_capacity(selected.len());
   let mut row_scores: Vec<Vec<f64>> = Vec::new();

   for (SelectedRow { row, document, chunk }, bytes) in selected.into_iter().zip(rows) {
      let score = get_int8_similarity(bytes.as_ref(), 0, int8_query);

      let best = VectorScore {
         segment_index,
         ordinal: document,
         score,
         best_row: row as u32,
         best_chunk_index: if chunk == NO_CHUNK { None } else { Some(chunk) },
      };

      let slot = match by_document.get(&document) {
         Some(&slot) => {
            if score > scores[slot].score {
               scores[slot] = best;
            }

            slot
         }
         None => {
            by_document.insert(document, scores.len());
            scores.push(best);
            scores.len() - 1
         }
      };

      if breadth.decay > 0.0 {
         row_scores.resize_with(scores.len(), Vec::new);
         row_scores[slot].push(score);
      }
   }

   if breadth.decay > 0.0 {
      for (best, rows) in scores.iter_mut().zip(&mut row_scores) {
         best.score = get_breadth_score(rows, breadth);
      }
   }

   scores
}

/// Read the signatures and owners of the rows that a query probes in one segment. They
/// come in the same round, and nearby partitions share reads.
async fn read_probed_rows(
   segment: &SegmentState,
   record: &VectorFieldRecord,
   query: &ProbeQuery<'_>,
   target: usize,
) -> Result<ScannedRows> {
   let ranges = choose_probe_ranges(segment, record, query, target).await?;
   let width = record.dims as usize / 8;
   let (signatures, owners) = futures::try_join!(
      segment.reader.read_matrix_ranges(&record.binary, width, &ranges, PROBE_GAP_BYTES / width),
      segment.reader.read_matrix_ranges(&record.rowmap, ROW_OWNER_BYTES, &ranges, ROW_MAP_GAP_BYTES / ROW_OWNER_BYTES),
   )?;

   Ok(ScannedRows { ranges, signatures, owners })
}

/// Rescore one segment's selected rows by int8 dot product, and fold them into documents.
async fn rescore_rows(
   segment: &SegmentState,
   segment_index: usize,
   record: &VectorFieldRecord,
   values: &[f32],
   selected: Vec<SelectedRow>,
   breadth: Breadth,
) -> Result<Vec<VectorScore>> {
   let int8_query = quantize_int8(values, record.i8_dims as usize);
   let wanted: Vec<usize> = selected.iter().map(|row| row.row).collect();
   let rows = read_rescore_rows(segment, record, &wanted).await?;

   Ok(fold_rows(selected, segment_index, &int8_query, breadth, &rows))
}

/// Retrieve vector candidates from every segment (docs/ranking.md#vector-retrieval): each
/// matched eligible document's best similarity, segment by segment.
pub async fn search_vectors(
   segments: &[Arc<SegmentState>],
   request: &NormalizedRequest,
   query: &QueryVector,
   breadth: Breadth,
) -> Result<Vec<VectorScore>> {
   let searched: Vec<(usize, &SegmentState, &VectorFieldRecord)> = segments
      .iter()
      .enumerate()
      .filter_map(|(index, segment)| segment.reader.entry.vectors.get(&query.field).map(|record| (index, &**segment, record)))
      .collect();
   let epoch_rows: u64 = searched.iter().map(|(_, _, record)| u64::from(record.rows)).sum();
   let per_segment = match request.vector_screening {
      VectorScreening::Hamming => {
         try_join_all(
            searched
               .iter()
               .map(|&(index, segment, record)| search_segment_vectors(segment, index, record, request, query, epoch_rows, breadth)),
         )
         .await?
      }
      VectorScreening::Weighted => search_weighted_vectors(&searched, request, query, epoch_rows, breadth).await?,
   };

   Ok(per_segment.into_iter().flatten().collect())
}

/// Search the segments with one budget: scan all of them, keep the nearest rows of the
/// epoch, then rescore those rows in each segment.
async fn search_weighted_vectors(
   searched: &[(usize, &SegmentState, &VectorFieldRecord)],
   request: &NormalizedRequest,
   query: &QueryVector,
   epoch_rows: u64,
   breadth: Breadth,
) -> Result<Vec<Vec<VectorScore>>> {
   let signature = get_signature(&query.values);
   let probe = ProbeQuery { values: &query.values, signature: &signature };
   let limit = (request.vector_oversample * request.vector_depth as f64).ceil();
   let target = (PROBE_FACTOR * limit).max(request.vector_scan_target as f64);
   let scans = try_join_all(searched.iter().map(|&(_, segment, record)| {
      let share = f64::from(record.rows) / epoch_rows.max(1) as f64;

      read_probed_rows(segment, record, &probe, (target * share).ceil() as usize)
   }))
   .await?;
   let selected =
      select_weighted_rows(&scans, &get_query_planes(&query.values), limit as usize, request.vector_rows_per_document, |at, ordinal| {
         searched[at].1.is_eligible(ordinal)
      });

   try_join_all(
      searched
         .iter()
         .zip(selected)
         .map(|(&(index, segment, record), rows)| rescore_rows(segment, index, record, &query.values, rows, breadth)),
   )
   .await
}

/// Retrieve vector candidates from one segment: probe partitions, keep the oversample of
/// nearest eligible signatures, rescore them by int8 dot product, and fold rows into
/// documents by maximum similarity.
///
/// Returns each matched eligible document's best similarity, in the order each document
/// was first met.
async fn search_segment_vectors(
   segment: &SegmentState,
   segment_index: usize,
   record: &VectorFieldRecord,
   request: &NormalizedRequest,
   query: &QueryVector,
   epoch_rows: u64,
   breadth: Breadth,
) -> Result<Vec<VectorScore>> {
   let signature = get_signature(&query.values);
   let (oversample, target) = get_budgets(
      record.rows as f64,
      request.vector_depth as f64,
      request.vector_oversample,
      request.vector_scan_target as f64,
      epoch_rows as f64,
   );

   let probe = ProbeQuery { values: &query.values, signature: &signature };
   let ScannedRows { ranges, signatures, owners } = read_probed_rows(segment, record, &probe, target).await?;
   let scanned: Vec<&[u8]> = signatures.iter().map(|bytes| &bytes[..]).collect();
   let owners: Vec<&[u8]> = owners.iter().map(|bytes| &bytes[..]).collect();
   let selection = RowSelection {
      ranges: &ranges,
      scanned: &scanned,
      owners: &owners,
      signature: &signature,
      width: record.dims as usize / 8,
      limit: oversample,
      rows_per_document: request.vector_rows_per_document,
   };
   let selected = select_nearest_rows(&selection, |ordinal| segment.is_eligible(ordinal));

   rescore_rows(segment, segment_index, record, &query.values, selected, breadth).await
}

/// Read rows of a field's int8 matrix, in the order of `rows`, which are ascending.
async fn read_rescore_rows(segment: &SegmentState, record: &VectorFieldRecord, rows: &[usize]) -> Result<Vec<Bytes>> {
   let i8_dims = record.i8_dims as usize;
   let gap_bytes = if segment.reader.is_local(&record.i8) { LOCAL_RESCORE_GAP_BYTES } else { RESCORE_GAP_BYTES };

   segment.reader.read_matrix_rows(&record.i8, i8_dims, rows, gap_bytes.checked_div(i8_dims).unwrap_or(usize::MAX)).await
}

/// A similarity above a floor, as a share of the rest of the range, from 0 to 1.
pub(crate) fn get_floored(similarity: f64, floor: f64) -> f64 {
   ((similarity - floor) / (1.0 - floor)).max(0.0)
}

/// Read rows of a field's int8 matrix with the merged reads of rescoring, and give each
/// row's similarity to the query, as rescoring calculates it.
pub(crate) async fn read_row_similarities(
   segment: &SegmentState,
   record: &VectorFieldRecord,
   values: &[f32],
   rows: &[usize],
) -> Result<HashMap<usize, f64>> {
   let i8_dims = record.i8_dims as usize;
   let read = read_rescore_rows(segment, record, rows).await?;
   let query = quantize_int8(values, i8_dims);

   Ok(rows.iter().zip(read).map(|(&row, bytes)| (row, get_int8_similarity(&bytes, 0, &query))).collect())
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::formats::header::HEADER_SIZE;
   use crate::formats::vectors::parse_partition_directory;
   use crate::schema::index_schema::QueryDefaults;

   fn select_capped(
      limit: usize,
      rows_per_document: usize,
      signatures: &[u8],
      owners: &[u8],
      width: usize,
      signature: &[u8],
   ) -> Vec<usize> {
      let count = owners.len() / ROW_OWNER_BYTES;
      let ranges = [ProbeRange { start: 0, count }];
      let selection =
         RowSelection { ranges: &ranges, scanned: &[signatures], owners: &[owners], signature, width, limit, rows_per_document };

      select_nearest_rows(&selection, |ordinal| ordinal != 1).into_iter().map(|row| row.row).collect()
   }

   fn select_all(limit: usize, signatures: &[u8], owners: &[u8], width: usize, signature: &[u8]) -> Vec<usize> {
      select_capped(limit, usize::MAX, signatures, owners, width, signature)
   }

   fn list_owners(ordinals: &[u32]) -> Vec<u8> {
      ordinals.iter().flat_map(|ordinal| [ordinal.to_le_bytes(), NO_CHUNK.to_le_bytes()].concat()).collect()
   }

   #[test]
   fn a_similarity_at_or_below_the_floor_floors_to_0() {
      assert_eq!(get_floored(0.2, 0.2), 0.0);
      assert_eq!(get_floored(0.1, 0.2), 0.0);
      assert_eq!(get_floored(0.75, 0.5), 0.5);
      assert_eq!(get_floored(1.0, 0.0), 1.0);
   }

   #[test]
   fn selects_nearest_eligible_rows_with_ties_to_the_lower_row() {
      // Rows at distances 3, 0 (ineligible), 1, 1, 0 from an all-zero query.
      let signatures = [7u8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
      let owners = list_owners(&[0, 1, 2, 3, 4]);

      assert_eq!(select_all(2, &signatures, &owners, 4, &[0; 4]), vec![2, 4]);
      assert_eq!(select_all(3, &signatures, &owners, 4, &[0; 4]), vec![2, 3, 4]);
      assert_eq!(select_all(9, &signatures, &owners, 4, &[0; 4]), vec![0, 2, 3, 4]);
      assert_eq!(select_all(0, &signatures, &owners, 4, &[0; 4]), Vec::<usize>::new());
   }

   #[test]
   fn keeps_at_most_the_allowed_rows_of_one_document() {
      // Document 0 owns the four nearest rows (distances 0, 0, 1, 1); documents 2 and 3 own
      // farther ones (distances 2 and 3).
      let signatures = [0u8, 0, 1, 1, 3, 7];
      let owners = list_owners(&[0, 0, 0, 0, 2, 3]);

      assert_eq!(select_capped(3, usize::MAX, &signatures, &owners, 1, &[0]), vec![0, 1, 2]);
      assert_eq!(select_capped(3, 2, &signatures, &owners, 1, &[0]), vec![0, 1, 4]);
      assert_eq!(select_capped(3, 1, &signatures, &owners, 1, &[0]), vec![0, 4, 5]);
      assert_eq!(select_capped(9, 1, &signatures, &owners, 1, &[0]), vec![0, 4, 5]);
   }

   #[test]
   fn both_selection_paths_agree_when_the_limit_does_not_bind() {
      let mut seed = 7u64;
      let mut next = || {
         seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
         (seed >> 33) as usize
      };

      for _ in 0..50 {
         let distances: Vec<u16> = (0..500).map(|_| if next() % 9 == 0 { INELIGIBLE } else { (next() % 17) as u16 }).collect();
         let mut histogram = vec![0usize; 17];

         distances.iter().filter(|&&distance| distance != INELIGIBLE).for_each(|&distance| histogram[distance as usize] += 1);

         let limit = next() % 600;

         assert_eq!(
            list_nearest_positions(&distances, &histogram, limit),
            list_nearest_positions_per_document(&distances, &histogram, limit, usize::MAX, |position| position as u32),
         );
      }
   }

   /// A segment of one range whose rows have the given owners. Each signature is one given
   /// byte, then three bytes that are the same in every row.
   fn scan(start: usize, signatures: &[u8], owners: &[u32]) -> ScannedRows {
      ScannedRows {
         ranges: vec![ProbeRange { start, count: owners.len() }],
         signatures: vec![Bytes::from(signatures.iter().flat_map(|&byte| [byte, 0xff, 0xff, 0xff]).collect::<Vec<u8>>())],
         owners: vec![Bytes::from(list_owners(owners))],
      }
   }

   #[test]
   fn weighted_screening_shares_one_budget_among_the_segments() {
      // The first component of the query weighs most, so a row that has only its sign wrong
      // is farther than a row that has the signs of three small components wrong.
      let planes = get_query_planes(&[&[1.0, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1][..], &[0.0; 24]].concat());
      let scans = [scan(10, &[0b1111_1110, 0b1111_0001], &[0, 1]), scan(0, &[0xff, 0xff, 0xff, 0b1111_1101], &[0, 0, 5, 1])];
      let select = |limit: usize, rows_per_document: usize| -> Vec<Vec<usize>> {
         select_weighted_rows(&scans, &planes, limit, rows_per_document, |segment, ordinal| (segment, ordinal) != (1, 5))
            .into_iter()
            .map(|rows| rows.into_iter().map(|row| row.row).collect())
            .collect()
      };

      // Row 2 of the second segment is not eligible, and the first segment gets no row until
      // the budget reaches it.
      assert_eq!(select(1, 9), [vec![], vec![0]]);
      assert_eq!(select(3, 9), [vec![], vec![0, 1, 3]]);
      assert_eq!(select(4, 9), [vec![11], vec![0, 1, 3]]);
      assert_eq!(select(9, 9), [vec![10, 11], vec![0, 1, 3]]);

      // Document 0 of each segment is another document.
      assert_eq!(select(9, 1), [vec![10, 11], vec![0, 3]]);
   }

   #[test]
   fn the_first_pass_of_weighted_screening_leaves_out_rows_with_many_wrong_signs() {
      // By weight, row 0 is nearest: its four wrong signs are of small components. By signs
      // alone, it is the farthest.
      let planes = get_query_planes(&[&[1.0, 1.0, 1.0, 1.0, 0.1, 0.1, 0.1, 0.1][..], &[0.0; 24]].concat());
      let select = |signatures: &[u8], owners: &[u32], rows_per_document: usize| -> Vec<usize> {
         select_weighted_rows(&[scan(0, signatures, owners)], &planes, 1, rows_per_document, |_, _| true)[0]
            .iter()
            .map(|row| row.row)
            .collect()
      };

      assert_eq!(select(&[0b0000_1111, 0b1111_1110], &[0, 1], 1), [0]);
      assert_eq!(select(&[0b0000_1111, 0b1111_1110, 0b1111_1101], &[0, 1, 2], 1), [1]);
   }

   #[test]
   fn weighted_screening_looks_past_its_first_pass_for_other_documents() {
      // The first pass keeps the four rows of document 0, and the limit is two rows.
      let planes = get_query_planes(&[&[1.0; 8][..], &[0.0; 24]].concat());
      let scans = [scan(0, &[0xff, 0xff, 0xff, 0xff, 0x0f, 0x00], &[0, 0, 0, 0, 1, 2])];
      let selected = select_weighted_rows(&scans, &planes, 2, 1, |_, _| true);

      assert_eq!(selected[0].iter().map(|row| row.row).collect::<Vec<_>>(), [0, 4]);
   }

   #[test]
   fn weighted_screening_gives_ties_to_the_lower_segment_and_then_the_lower_row() {
      let planes = get_query_planes(&[&[1.0; 8][..], &[0.0; 24]].concat());
      let scans = [scan(4, &[0x0f, 0xff, 0xff], &[0, 1, 2]), scan(0, &[0xff, 0xff], &[0, 1])];
      let select = |limit: usize| -> Vec<Vec<usize>> {
         select_weighted_rows(&scans, &planes, limit, 1, |_, _| true)
            .into_iter()
            .map(|rows| rows.into_iter().map(|row| row.row).collect())
            .collect()
      };

      assert_eq!(select(1), [vec![5], vec![]]);
      assert_eq!(select(3), [vec![5, 6], vec![0]]);
      assert_eq!(select(4), [vec![5, 6], vec![0, 1]]);
      assert_eq!(select(5), [vec![4, 5, 6], vec![0, 1]]);
   }

   #[test]
   fn weighted_screening_selects_what_a_plain_sort_of_the_rows_selects() {
      let mut seed = 13u64;
      let mut next = |below: usize| {
         seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
         (seed >> 33) as usize % below
      };

      for _ in 0..300 {
         let query: Vec<f32> = (0..32).map(|_| next(2001) as f32 / 1000.0 - 1.0).collect();
         let planes = get_query_planes(&query);
         let limit = 1 + next(40);
         let rows_per_document = 1 + next(4);

         // Few documents and few signatures, so that the limits bind and distances tie.
         let segments: Vec<(Vec<u8>, Vec<u32>)> = (0..1 + next(4))
            .map(|_| {
               let count = next(80);

               ((0..count).map(|_| next(24) as u8 * 11).collect(), (0..count).map(|_| next(12) as u32).collect())
            })
            .collect();
         let scans: Vec<ScannedRows> = segments.iter().map(|(signatures, owners)| scan(0, signatures, owners)).collect();
         let is_eligible = |segment: usize, ordinal: u32| (segment + ordinal as usize) % 5 != 0;
         let total: usize = segments.iter().map(|(_, owners)| owners.len()).sum();
         let mut rows: Vec<(u32, usize, usize, u32, u32)> = Vec::new();

         for (segment, (signatures, owners)) in segments.iter().enumerate() {
            for (row, (&byte, &owner)) in signatures.iter().zip(owners).enumerate().filter(|(_, (_, &owner))| is_eligible(segment, owner)) {
               let signature = [byte, 0xff, 0xff, 0xff];

               rows.push((get_weighted_hamming(&signature, &planes), segment, row, owner, hamming(&signature, &planes[QUERY_BITS - 1])));
            }
         }

         let mut first: Vec<u32> = rows.iter().map(|&(.., first)| first).collect();

         first.sort_unstable();
         rows.sort_unstable();

         let wanted = (2 * limit.min(total)).max(total / 5);
         let farthest = wanted.checked_sub(1).and_then(|last| first.get(last).copied()).unwrap_or(u32::MAX);
         let take = |farthest: u32| -> Vec<(usize, usize)> {
            let mut counts: HashMap<(usize, u32), usize> = HashMap::new();
            let mut taken: Vec<(usize, usize)> = rows
               .iter()
               .filter(|&&(.., first)| first <= farthest)
               .filter(|&&(_, segment, _, owner, _)| {
                  let count = counts.entry((segment, owner)).or_default();

                  *count += 1;
                  *count <= rows_per_document
               })
               .take(limit)
               .map(|&(_, segment, row, _, _)| (segment, row))
               .collect();

            taken.sort_unstable();
            taken
         };
         let kept = take(farthest);
         let expected = if kept.len() < limit { take(u32::MAX) } else { kept };
         let selected: Vec<(usize, usize)> = select_weighted_rows(&scans, &planes, limit, rows_per_document, is_eligible)
            .into_iter()
            .enumerate()
            .flat_map(|(segment, rows)| rows.into_iter().map(move |row| (segment, row.row)))
            .collect();

         assert_eq!(selected, expected);
      }
   }

   #[test]
   fn weighted_screening_takes_vectors_whose_distances_pass_16_bits() {
      let query = vec![1.0f32; 8192];
      let scans = [ScannedRows {
         ranges: vec![ProbeRange { start: 0, count: 2 }],
         signatures: vec![Bytes::from([vec![0u8; 1024], vec![0xff; 1024]].concat())],
         owners: vec![Bytes::from(list_owners(&[0, 1]))],
      }];
      let selected = select_weighted_rows(&scans, &get_query_planes(&query), 1, 4, |_, _| true);

      assert_eq!(selected[0].iter().map(|row| row.row).collect::<Vec<_>>(), [1]);
   }

   #[test]
   fn ranks_int8_centroids_by_descending_dot_product_with_ties_to_the_lower_partition() {
      // The query quantizes to (114, -57), so the dot products are 57, 399, 399, and -171.
      let query = ProbeQuery { values: &[2.0, -1.0], signature: &[0; 4] };
      let centroids = Centroids::Int8(vec![1, 1, 3, -1, 4, 1, -1, 1]);

      assert_eq!(rank_partitions(&query, &centroids, 4), vec![1, 2, 0, 3]);

      // Signature centroids from segments built before int8 centroids still rank by
      // Hamming distance: 2, 0, 1, and 0 bits from the query.
      let signatures = Centroids::Signatures([[0b11, 0, 0, 0], [0; 4], [0b100, 0, 0, 0], [0; 4]].concat());

      assert_eq!(rank_partitions(&query, &signatures, 4), vec![1, 3, 2, 0]);
   }

   #[test]
   fn probes_the_nearest_partitions_until_the_target_in_row_order() {
      let directory = PartitionDirectory { offsets: vec![0, 2, 5, 9], centroids: Centroids::Int8(vec![-1, 0, 1, 0, 0, 1]) };
      let query = ProbeQuery { values: &[1.0, 0.0], signature: &[0; 4] };
      let starts = |target| get_probe_ranges(Some(&directory), 9, &query, target).iter().map(|r| (r.start, r.count)).collect::<Vec<_>>();

      // The query quantizes to (127, 0): dot products -127, 127, and 0, so partition 1,
      // then 2, then 0.
      assert_eq!(starts(1), vec![(2, 3)]);
      assert_eq!(starts(4), vec![(2, 3), (5, 4)]);
      assert_eq!(starts(9), vec![(0, 2), (2, 3), (5, 4)]);
      assert_eq!(get_probe_ranges(None, 9, &query, 1).len(), 1);
   }

   #[test]
   fn reads_both_directory_versions_and_probes_each_its_own_way() {
      use crate::formats::vectors::encode_partition_directory;

      let offsets = vec![0, 2, 5];
      // Version 1: signature centroids 0 and 3 bits from the query, so partition 0 first.
      let signatures =
         PartitionDirectory { offsets: offsets.clone(), centroids: Centroids::Signatures([[0u8; 4], [0b111, 0, 0, 0]].concat()) };
      // Version 2: int8 centroids with dot products -127 x 3 and 127 x 3, so partition 1.
      let int8 = PartitionDirectory { offsets, centroids: Centroids::Int8([[-3i8; 32], [3i8; 32]].concat()) };
      let values = [1.0f32; 32];
      let query = ProbeQuery { values: &values, signature: &[0; 4] };

      for (directory, version, nearest) in [(signatures, 1u16, 0usize), (int8, 2, 2)] {
         let bytes = encode_partition_directory(&directory);
         let parsed = parse_partition_directory(&bytes, 32).unwrap();
         let first = get_probe_ranges(Some(&parsed), 5, &query, 1)[0].start;

         assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), version);
         assert_eq!(parsed, directory);
         assert_eq!(first, nearest);
      }
   }

   #[test]
   fn folds_rows_into_documents_by_maximum_similarity_in_first_met_order() {
      let selected = vec![
         SelectedRow { row: 0, document: 5, chunk: 0 },
         SelectedRow { row: 1, document: 2, chunk: NO_CHUNK },
         SelectedRow { row: 2, document: 5, chunk: 1 },
         SelectedRow { row: 3, document: 5, chunk: 2 },
      ];
      let rows: [&[u8]; 4] = [&[1], &[0], &[2], &[2]];
      let scores = fold_rows(selected, 4, &[1], Breadth { decay: 0.0, floor: 0.0 }, &rows);

      assert_eq!(scores.len(), 2);
      assert_eq!((scores[0].ordinal, scores[0].best_row, scores[0].best_chunk_index), (5, 2, Some(1)));
      assert_eq!((scores[1].ordinal, scores[1].score, scores[1].best_chunk_index), (2, 0.0, None));
   }

   #[test]
   fn a_breadth_score_adds_the_other_rows_best_first_and_ignores_negative_ones() {
      let ranked = Breadth { decay: 0.5, floor: 0.0 };
      let floored = Breadth { decay: 0.5, floor: 0.5 };

      assert_eq!(get_breadth_score(&mut [0.25, 1.0, -1.0, 0.5], ranked), 1.0 + (0.5 * 0.5) + (0.25 * 0.25));
      assert_eq!(get_breadth_score(&mut [0.75], ranked), 0.75);
      assert_eq!(get_breadth_score(&mut [0.75, 0.25, 0.625], floored), 0.75 + (0.5 * 0.125));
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
            let (oversample, target) = get_budgets(rows as f64, depth, QueryDefaults::default().vector_oversample, 48000.0, epoch_rows);
            let ranges = get_probe_ranges(Some(&directory), rows, &ProbeQuery { values: &queries[qi], signature: &signature }, target);
            let scanned: Vec<&[u8]> =
               ranges.iter().map(|r| &binary[HEADER_SIZE + r.start * width..HEADER_SIZE + (r.start + r.count) * width]).collect();
            let owners: Vec<&[u8]> =
               ranges.iter().map(|r| &rowmap[HEADER_SIZE + r.start * 8..HEADER_SIZE + (r.start + r.count) * 8]).collect();
            let selection = RowSelection {
               ranges: &ranges,
               scanned: &scanned,
               owners: &owners,
               signature: &signature,
               width,
               limit: oversample,
               rows_per_document: usize::MAX,
            };
            let selected = select_nearest_rows(&selection, |ordinal| ordinal % 7 != 3);
            let int8_query = quantize_int8(&queries[qi], i8_dims);
            let rows: Vec<&[u8]> =
               selected.iter().map(|row| &i8_rows[HEADER_SIZE + row.row * i8_dims..HEADER_SIZE + (row.row + 1) * i8_dims]).collect();
            let scores = fold_rows(selected, 0, &int8_query, Breadth { decay: 0.0, floor: 0.0 }, &rows);
            let actual: Vec<serde_json::Value> = scores
               .iter()
               .map(|s| serde_json::json!([s.ordinal, hex::encode(s.score.to_le_bytes()), s.best_row, s.best_chunk_index]))
               .collect();

            assert_eq!(&actual, result["scores"].as_array().unwrap(), "segment {} query {}", id, qi);
            compared += actual.len();
         }
      }

      assert!(compared > 0);
      eprintln!("compared {} vector scores", compared);
   }
}
