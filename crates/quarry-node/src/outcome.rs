//! How a call's result crosses into JavaScript. A napi `async` method rejects only with
//! napi's own status, so every native method resolves with a [`JsOutcome`]: the result as
//! JSON text, or Quarry's error as a value. `index.js` parses the first and rejects with
//! the second as an `Error` that carries `code`.

use napi_derive::napi;
use quarry::errors::QuarryError;
use quarry::producer::format::MAX_VERSION;
use serde::de::DeserializeOwned;
use serde::Serialize;

/// The binding refused an argument before the engine saw it.
const INVALID_ARG: &str = "InvalidArg";

#[napi(object, object_from_js = false)]
pub struct JsOutcome {
   /// The result as JSON text; absent when the call returns nothing.
   pub value: Option<String>,
   pub error: Option<JsQuarryError>,
}

#[napi(object, object_from_js = false)]
pub struct JsQuarryError {
   pub code: String,
   pub message: String,
}

/// A failed call: the JavaScript error's `code` and `message`.
#[derive(Debug)]
pub struct Failure {
   pub code: &'static str,
   pub message: String,
}

pub type Settled = Result<Option<String>, Failure>;

impl From<QuarryError> for Failure {
   fn from(error: QuarryError) -> Failure {
      let code = match &error {
         QuarryError::NotFound(_) => "NotFound",
         QuarryError::CorruptData(_) => "CorruptData",
         QuarryError::InvalidRequest(_) | QuarryError::TermKeyCollision(_) => "InvalidRequest",
         QuarryError::Other(_) => "Other",
      };

      Failure { code, message: error.to_string() }
   }
}

pub fn invalid_arg(message: impl Into<String>) -> Failure {
   Failure { code: INVALID_ARG, message: message.into() }
}

pub fn settle(settled: Settled) -> napi::Result<JsOutcome> {
   Ok(match settled {
      Ok(value) => JsOutcome { value, error: None },
      Err(failure) => JsOutcome { value: None, error: Some(JsQuarryError { code: failure.code.to_string(), message: failure.message }) },
   })
}

/// A result as the JSON text `index.js` parses.
pub fn to_json(value: &impl Serialize) -> Settled {
   serde_json::to_string(value).map(Some).map_err(|err| QuarryError::other(err).into())
}

/// An argument `index.js` passed as JSON text. `what` names it with its article, as in
/// "a search request".
pub fn from_json<T: DeserializeOwned>(text: &str, what: &str) -> Result<T, Failure> {
   serde_json::from_str(text).map_err(|err| QuarryError::InvalidRequest(format!("not {what}: {err}")).into())
}

/// A call's options, which are the binding's own and not the engine's.
pub fn options_from_json<T: DeserializeOwned>(text: &str, what: &str) -> Result<T, Failure> {
   serde_json::from_str(text).map_err(|err| invalid_arg(format!("not {what}: {err}")))
}

/// A version or epoch, which JavaScript holds as a double: a whole number from 0 through
/// 2^53 - 1.
pub fn to_integer(value: Option<f64>, name: &str) -> Result<Option<u64>, Failure> {
   let is_integer = |value: f64| value.fract() == 0.0 && (0.0..=MAX_VERSION as f64).contains(&value);

   match value {
      None => Ok(None),
      Some(value) if is_integer(value) => Ok(Some(value as u64)),
      Some(value) => Err(invalid_arg(format!("{name} must be a whole number from 0 through {MAX_VERSION}, not {value}"))),
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn takes_only_whole_numbers_a_double_holds_exactly() {
      assert_eq!(to_integer(None, "version").unwrap(), None);
      assert_eq!(to_integer(Some(0.0), "version").unwrap(), Some(0));
      assert_eq!(to_integer(Some(MAX_VERSION as f64), "version").unwrap(), Some(MAX_VERSION));

      for refused in [-1.0, 1.5, MAX_VERSION as f64 + 1.0, f64::NAN, f64::INFINITY] {
         assert_eq!(to_integer(Some(refused), "version").unwrap_err().code, INVALID_ARG);
      }
   }

   #[test]
   fn names_validation_apart_from_storage() {
      assert_eq!(Failure::from(QuarryError::InvalidRequest("x".to_string())).code, "InvalidRequest");
      assert_eq!(Failure::from(QuarryError::TermKeyCollision("x".to_string())).code, "InvalidRequest");
      assert_eq!(Failure::from(QuarryError::NotFound("x".to_string())).code, "NotFound");
      assert_eq!(Failure::from(QuarryError::Other("x".to_string())).code, "Other");
   }
}
