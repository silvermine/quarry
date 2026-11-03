//! Reads an epoch's shared dictionary at the keys its manifest names, finding a term's
//! entry in every covered segment with one block read.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::OnceCell;

use crate::cache::lru_cache::LruCache;
use crate::errors::{QuarryError, Result};
use crate::formats::lexical::dictionary::{find_block_range, parse_dictionary_index, DictionaryBlockRange, DictionaryEntry};
use crate::formats::lexical::shared_dictionary::SharedDictionaryBlock;
use crate::manifest::manifest::SharedDictionaryRef;
use crate::query::segment_reader::{CachedObject, TieredStore};
use crate::storage::blob_store::ByteRange;

/// Each covered segment's entry for one term, by segment ID.
pub type SharedTermEntries = Arc<HashMap<String, DictionaryEntry>>;

/// Reads an epoch's shared dictionary: one lookup finds a term's entry in every segment
/// the dictionary covers, in one block read instead of one read per segment.
pub struct SharedDictionary {
   store: Arc<TieredStore>,
   prefix: String,
   shared_ref: SharedDictionaryRef,
   cache: Arc<LruCache<CachedObject>>,
   positions: HashMap<String, usize>,
   lookups: Mutex<HashMap<u64, Arc<OnceCell<SharedTermEntries>>>>,
}

fn unexpected_cached_type(key: &str) -> QuarryError {
   QuarryError::Other(format!("cached object under {key} has an unexpected type"))
}

impl SharedDictionary {
   pub fn new(
      store: Arc<TieredStore>,
      prefix: &str,
      shared_ref: SharedDictionaryRef,
      cache: Arc<LruCache<CachedObject>>,
   ) -> SharedDictionary {
      let positions = shared_ref.segments.iter().enumerate().map(|(position, id)| (id.clone(), position)).collect();

      SharedDictionary { store, prefix: prefix.to_string(), shared_ref, cache, positions, lookups: Mutex::new(HashMap::new()) }
   }

   /// Load the block index, so lookups need only their block reads.
   pub async fn load(&self) -> Result<()> {
      self.get_ranges().await?;
      Ok(())
   }

   /// Whether the dictionary covers a segment, so its lookups go here instead.
   pub fn is_covering(&self, segment_id: &str) -> bool {
      self.positions.contains_key(segment_id)
   }

   /// Find a term in every covered segment: each covered segment's entry by segment ID;
   /// segments without the term are absent.
   pub async fn find_term(&self, term_key: u64) -> Result<SharedTermEntries> {
      // Every covered segment asks for the same key; one query's instance answers once.
      let cell = {
         let mut lookups = self.lookups.lock().unwrap();

         Arc::clone(lookups.entry(term_key).or_default())
      };

      cell.get_or_try_init(|| self.look_up(term_key)).await.cloned()
   }

   async fn look_up(&self, term_key: u64) -> Result<SharedTermEntries> {
      let ranges = self.get_ranges().await?;
      let mut result = HashMap::new();
      let range = match find_block_range(&ranges, term_key) {
         Some(range) => *range,
         None => return Ok(Arc::new(result)),
      };
      let key = format!("{}{}", self.prefix, self.shared_ref.blocks);
      let cache_key = format!("{}#{}", key, range.offset);

      let cached = self
         .cache
         .get_or_load(&cache_key, || async {
            let bytes = self.store.get(&key, Some(ByteRange { offset: range.offset as u64, length: range.length as u64 })).await?;
            let size = bytes.len() as u64;
            let block: CachedObject = Arc::new(SharedDictionaryBlock::new(bytes)?);

            Ok((block, size))
         })
         .await?;
      let block = cached.downcast_ref::<SharedDictionaryBlock>().ok_or_else(|| unexpected_cached_type(&cache_key))?;

      for (position, entry) in block.find(term_key)? {
         let segment = self
            .shared_ref
            .segments
            .get(position as usize)
            .ok_or_else(|| QuarryError::CorruptData(format!("shared dictionary names segment position {position} it does not cover")))?;

         result.insert(segment.clone(), entry);
      }

      Ok(Arc::new(result))
   }

   async fn get_ranges(&self) -> Result<Arc<Vec<DictionaryBlockRange>>> {
      let key = format!("{}{}", self.prefix, self.shared_ref.index);

      let cached = self
         .cache
         .get_or_load(&key, || async {
            let bytes = self.store.get(&key, None).await?;
            let size = bytes.len().max(1024) as u64;
            let ranges: CachedObject = Arc::new(parse_dictionary_index(&bytes)?);

            Ok((ranges, size))
         })
         .await?;

      cached.downcast::<Vec<DictionaryBlockRange>>().map_err(|_| unexpected_cached_type(&key))
   }
}
