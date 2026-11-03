//! The engine's error type.

/// Every failure the engine reports.
#[derive(Debug, thiserror::Error)]
pub enum QuarryError {
   /// An object the engine expected does not exist (`NotFoundError`).
   #[error("not found: {0}")]
   NotFound(String),

   /// An object's bytes do not decode as its format (`CorruptDataError`).
   #[error("corrupt data: {0}")]
   CorruptData(String),

   /// A request the engine cannot answer (`InvalidRequestError` and similar).
   #[error("invalid request: {0}")]
   InvalidRequest(String),

   /// Two tokens a segment write met share one term key under its salt. A builder that
   /// writes with collisions fatal answers by trying the next salt; the message reads as
   /// an invalid request's.
   #[error("invalid request: {0}")]
   TermKeyCollision(String),

   /// Anything else, such as a storage or network failure.
   #[error("{0}")]
   Other(String),
}

pub type Result<T> = std::result::Result<T, QuarryError>;

impl QuarryError {
   pub fn other(err: impl std::fmt::Display) -> QuarryError {
      QuarryError::Other(err.to_string())
   }
}
