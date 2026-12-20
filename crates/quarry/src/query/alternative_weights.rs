//! The alternative weight of matched positions at search time
//! (docs/ranking.md#alternative-weight): chunk scores and phrase rescoring weigh a match at
//! a position by how many tokens the position holds, from the segment's alternative counts.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::try_join;

use crate::errors::{QuarryError, Result};
use crate::formats::lexical::alternatives::{get_position_count, AlternativeGroup, PositionCount};
use crate::query::phrase::PREFETCH_GAP_BYTES;
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::{IndexSchema, Unit, WeightTable};

/// One field variant's alternative counts in some units of a segment, with its weights.
pub(crate) struct UnitWeights {
   weights: Arc<WeightTable>,

   /// The field variant's index in its store.
   field: usize,
   units_per_group: u32,

   /// The store's groups that hold the loaded units, by group index, which every field
   /// variant of the store shares.
   groups: Arc<HashMap<u32, Arc<AlternativeGroup>>>,
}

impl UnitWeights {
   /// A unit's positions that hold several tokens, with their counts, ascending: empty when
   /// every position of the unit holds one token, or the unit was not loaded.
   pub(crate) fn get_counts(&self, unit: u32) -> &[PositionCount] {
      match self.groups.get(&(unit / self.units_per_group)) {
         Some(group) => group.get_counts(unit % self.units_per_group, self.field),
         None => &[],
      }
   }

   /// The weight of a match at a position, from a unit's counts.
   pub(crate) fn get_weight(&self, counts: &[PositionCount], position: u32) -> f64 {
      self.weights[get_position_count(counts, position)]
   }
}

/// A field variant whose alternative counts a search may read: its weights by count,
/// made once for each search, `None` when it weighs every match the same.
pub(crate) struct WeightedField {
   field: String,
   variant: String,
   is_chunk: bool,
   weights: Option<Arc<WeightTable>>,
}

/// Plan the weights of some field variants, each a (field, variant), for one search.
pub(crate) fn plan_weighted_fields<'a>(schema: &IndexSchema, fields: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<WeightedField> {
   fields
      .map(|(field, variant)| WeightedField {
         field: field.to_string(),
         variant: variant.to_string(),
         is_chunk: schema.get_unit(field) == Some(Unit::Chunk),
         weights: schema.get_alternative_weight(field, variant).map(|curve| Arc::new(curve.list_weights())),
      })
      .collect()
}

/// Load the alternative counts of some field variants for the units of the ranges that
/// `get_ranges` gives for a unit kind. A range is a start and an end, and the range stops
/// before the end. Each store is read once for all of its field variants. A field variant
/// gets `None` when it weighs every match the same, or when the segment was built without
/// the counts, as before version 0.10, so that its matches all weigh 1.
pub(crate) async fn load_field_weights(
   segment: &SegmentState,
   fields: &[WeightedField],
   get_ranges: impl Fn(Unit) -> Vec<(u32, u32)>,
) -> Result<Vec<Option<UnitWeights>>> {
   let entry = &segment.reader.entry;
   let load = |unit: Unit| {
      let is_chunk = unit == Unit::Chunk;
      let store = if is_chunk { entry.chunk_alternatives.as_ref() } else { entry.alternatives.as_ref() };
      let is_needed = fields.iter().any(|field| field.is_chunk == is_chunk && field.weights.is_some());
      let ranges = store.filter(|_| is_needed).map(|store| (store, get_ranges(unit)));

      async move {
         let Some((store, ranges)) = ranges else {
            return Ok::<_, QuarryError>(None);
         };
         let groups = segment.reader.get_alternative_groups(store, &ranges, PREFETCH_GAP_BYTES).await?;

         Ok(Some((store, Arc::new(groups.into_iter().collect::<HashMap<_, _>>()))))
      }
   };
   let (documents, chunks) = try_join(load(Unit::Document), load(Unit::Chunk)).await?;

   Ok(fields
      .iter()
      .map(|field| {
         let weights = field.weights.as_ref()?;
         let (store, groups) = if field.is_chunk { chunks.as_ref() } else { documents.as_ref() }?;

         Some(UnitWeights {
            weights: weights.clone(),
            field: store.get_field_index(&field.field, &field.variant)?,
            units_per_group: store.units_per_group,
            groups: groups.clone(),
         })
      })
      .collect())
}
