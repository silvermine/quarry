//! JSON text in the engine's exact stored forms: RFC 8785 canonical JSON for hashing, and
//! the same text as JavaScript's `JSON.stringify` (ECMAScript number formatting, compact
//! or indented) for stored objects such as manifests.

use std::io;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::ser::{Formatter, PrettyFormatter};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::errors::{QuarryError, Result};
use crate::formats::lexical::pairs::compare_utf16;

/// A value that serializes exactly as `JSON.stringify` would serialize the JavaScript
/// value it was parsed into.
pub trait JsJson {
   fn write_js_json(&self, out: &mut String);

   fn to_js_json(&self) -> String {
      let mut out = String::new();

      self.write_js_json(&mut out);
      out
   }
}

impl JsJson for Value {
   fn write_js_json(&self, out: &mut String) {
      match self {
         Value::Null => out.push_str("null"),
         Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
         // Without arbitrary precision every number has an f64 form, and a JavaScript
         // number is that f64.
         Value::Number(number) => write_js_number(number.as_f64().unwrap_or(f64::NAN), out),
         Value::String(value) => write_js_string(value, out),
         Value::Array(items) => write_js_array(items, out, |item, out| item.write_js_json(out)),
         Value::Object(map) => map.write_js_json(out),
      }
   }
}

impl JsJson for Map<String, Value> {
   fn write_js_json(&self, out: &mut String) {
      write_js_object(self.iter(), out, |value, out| value.write_js_json(out));
   }
}

impl JsJson for str {
   fn write_js_json(&self, out: &mut String) {
      write_js_string(self, out);
   }
}

impl JsJson for String {
   fn write_js_json(&self, out: &mut String) {
      write_js_string(self, out);
   }
}

impl<T: JsJson> JsJson for [T] {
   fn write_js_json(&self, out: &mut String) {
      write_js_array(self, out, |item, out| item.write_js_json(out));
   }
}

impl<T: JsJson> JsJson for Vec<T> {
   fn write_js_json(&self, out: &mut String) {
      self.as_slice().write_js_json(out);
   }
}

impl JsJson for f64 {
   fn write_js_json(&self, out: &mut String) {
      write_js_number(*self, out);
   }
}

impl<V: JsJson> JsJson for IndexMap<String, V> {
   fn write_js_json(&self, out: &mut String) {
      write_js_object(self.iter(), out, |value, out| value.write_js_json(out));
   }
}

/// Format a number as JavaScript's `Number.prototype.toString` does: the shortest digits
/// that round-trip, in plain notation for exponents from -7 to 20, else in exponent
/// notation such as `1e+21`. Non-finite numbers are `null`, as in JSON.
pub fn write_js_number(value: f64, out: &mut String) {
   if !value.is_finite() {
      out.push_str("null");
      return;
   }

   if value == 0.0 {
      out.push('0');
      return;
   }

   if value < 0.0 {
      out.push('-');
   }

   let (digits, n) = get_shortest_digits(value.abs());
   let k = digits.len() as i32;

   if k <= n && n <= 21 {
      out.push_str(&digits);
      out.extend(std::iter::repeat_n('0', (n - k) as usize));
   } else if 0 < n && n <= 21 {
      out.push_str(&digits[..n as usize]);
      out.push('.');
      out.push_str(&digits[n as usize..]);
   } else if -6 < n && n <= 0 {
      out.push_str("0.");
      out.extend(std::iter::repeat_n('0', (-n) as usize));
      out.push_str(&digits);
   } else {
      out.push_str(&digits[..1]);

      if k > 1 {
         out.push('.');
         out.push_str(&digits[1..]);
      }

      out.push('e');
      out.push(if n - 1 < 0 { '-' } else { '+' });
      out.push_str(&(n - 1).abs().to_string());
   }
}

/// Get the shortest decimal digits that round-trip to a positive finite number, and the
/// exponent n such that the number is 0.digits x 10^n. Rust's exponent form prints the
/// shortest digits too, but when two are equally close it does not always pick the even
/// one, as JavaScript must, so an exact tie is settled here.
fn get_shortest_digits(value: f64) -> (String, i32) {
   let formatted = format!("{:e}", value);
   let (mantissa, exponent) = formatted.split_once('e').unwrap_or((&formatted, "0"));
   let mut digits: String = mantissa.chars().filter(|c| *c != '.').collect();
   let mut n = exponent.parse::<i32>().unwrap_or(0) + 1;
   let k = digits.len();
   let is_odd = digits.as_bytes()[k - 1] % 2 == 1;

   if !is_odd {
      return (digits, n);
   }

   // A tie means the number is exactly halfway between two k-digit decimals: its exact
   // expansion is k digits, then a 5, then nothing. Every f64 has at most 767
   // significant digits, so 780 shows the whole expansion.
   let exact = format!("{:.780e}", value);
   let exact_digits: String = exact.split_once('e').map_or("", |(mantissa, _)| mantissa).chars().filter(|c| *c != '.').collect();
   let (head, tail) = exact_digits.split_at(k);
   let is_tie = tail.as_bytes().first() == Some(&b'5') && tail.bytes().skip(1).all(|digit| digit == b'0');

   if !is_tie {
      return (digits, n);
   }

   if digits == head {
      // Round the truncation up to its even neighbor, carrying as far as needed.
      let mut bytes = digits.into_bytes();
      let mut at = bytes.len();

      loop {
         if at == 0 {
            bytes.insert(0, b'1');
            n += 1;
            break;
         }

         at -= 1;

         if bytes[at] == b'9' {
            bytes[at] = b'0';
         } else {
            bytes[at] += 1;
            break;
         }
      }

      digits = String::from_utf8(bytes).unwrap_or_default();
   } else {
      digits = head.to_string();
   }

   let trimmed = digits.trim_end_matches('0').len().max(1);

   digits.truncate(trimmed);
   (digits, n)
}

/// Quote a string as `JSON.stringify` does: escape the quote, the backslash, and control
/// characters, with the short escapes where JSON has them.
pub fn write_js_string(value: &str, out: &mut String) {
   const HEX: &[u8; 16] = b"0123456789abcdef";

   out.reserve(value.len() + 2);
   out.push('"');

   let mut start = 0;

   for (at, byte) in value.bytes().enumerate() {
      let escape = match byte {
         b'"' => "\\\"",
         b'\\' => "\\\\",
         0x08 => "\\b",
         0x0c => "\\f",
         b'\n' => "\\n",
         b'\r' => "\\r",
         b'\t' => "\\t",
         0x00..=0x1f => "",
         _ => continue,
      };

      out.push_str(&value[start..at]);

      if escape.is_empty() {
         out.push_str("\\u00");
         out.push(HEX[(byte >> 4) as usize] as char);
         out.push(HEX[(byte & 0xf) as usize] as char);
      } else {
         out.push_str(escape);
      }

      start = at + 1;
   }

   out.push_str(&value[start..]);
   out.push('"');
}

fn write_js_array<T>(items: &[T], out: &mut String, mut write_item: impl FnMut(&T, &mut String)) {
   out.push('[');

   for (index, item) in items.iter().enumerate() {
      if index > 0 {
         out.push(',');
      }

      write_item(item, out);
   }

   out.push(']');
}

/// The value of a key JavaScript treats as an array index (a canonical decimal integer
/// below 2^32 - 1); objects list those keys first, in ascending order.
fn get_array_index(key: &str) -> Option<u32> {
   let bytes = key.as_bytes();
   let is_canonical =
      !bytes.is_empty() && bytes.len() <= 10 && bytes.iter().all(u8::is_ascii_digit) && (bytes[0] != b'0' || bytes.len() == 1);

   if !is_canonical {
      return None;
   }

   key.parse::<u64>().ok().filter(|value| *value < 0xffff_ffff).map(|value| value as u32)
}

/// Write an object's entries in JavaScript property order: array-index keys ascending,
/// then the other keys in insertion order.
fn write_js_object<'a, V: 'a>(
   entries: impl Iterator<Item = (&'a String, &'a V)> + Clone,
   out: &mut String,
   mut write_value: impl FnMut(&V, &mut String),
) {
   let mut first = true;
   let mut write_entry = |key: &str, value: &V, out: &mut String| {
      if !first {
         out.push(',');
      }

      first = false;
      write_js_string(key, out);
      out.push(':');
      write_value(value, out);
   };

   out.push('{');

   if entries.clone().any(|(key, _value)| get_array_index(key).is_some()) {
      let mut indexed: Vec<(u32, &str, &V)> =
         entries.clone().filter_map(|(key, value)| get_array_index(key).map(|index| (index, key.as_str(), value))).collect();

      indexed.sort_by_key(|(index, _key, _value)| *index);

      for (_index, key, value) in indexed {
         write_entry(key, value, out);
      }

      for (key, value) in entries.filter(|(key, _value)| get_array_index(key).is_none()) {
         write_entry(key, value, out);
      }
   } else {
      for (key, value) in entries {
         write_entry(key, value, out);
      }
   }

   out.push('}');
}

/// Write an object key and its colon, after a comma unless it is the first key.
pub fn write_js_key(key: &str, first: bool, out: &mut String) {
   if !first {
      out.push(',');
   }

   write_js_string(key, out);
   out.push(':');
}

/// Formats a number as `write_js_number` writes it.
pub fn format_js_number(value: f64) -> String {
   let mut out = String::new();

   write_js_number(value, &mut out);
   out
}

fn write_canonical(value: &Value, out: &mut String) {
   match value {
      Value::Null => out.push_str("null"),
      Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
      Value::Number(number) => write_js_number(number.as_f64().unwrap_or(f64::NAN), out),
      Value::String(text) => write_js_string(text, out),
      Value::Array(items) => write_js_array(items, out, write_canonical),
      Value::Object(map) => {
         let mut entries: Vec<(&String, &Value)> = map.iter().collect();

         // RFC 8785 sorts keys by UTF-16 code units.
         entries.sort_by(|(a, _), (b, _)| compare_utf16(a, b));
         out.push('{');

         for (i, (key, item)) in entries.into_iter().enumerate() {
            write_js_key(key, i == 0, out);
            write_canonical(item, out);
         }

         out.push('}');
      }
   }
}

/// Serializes a JSON value canonically per RFC 8785 (JSON Canonicalization Scheme):
/// object keys sorted by UTF-16 code units, no whitespace, and ECMAScript number
/// formatting. A `Value` holds only finite numbers, so this never fails today; it returns
/// a `Result` because canonical JSON cannot represent every number.
pub fn canonicalize_json(value: &Value) -> Result<String> {
   let mut out = String::new();

   write_canonical(value, &mut out);
   Ok(out)
}

/// The hash of a JSON value's canonical form, written `sha256:` plus lowercase hex.
pub fn get_canonical_hash(value: &Value) -> Result<String> {
   Ok(format!("sha256:{}", hex::encode(Sha256::digest(canonicalize_json(value)?.as_bytes()))))
}

/// The canonical hash of any serializable value, through its JSON form.
pub fn get_canonical_hash_of<T: Serialize + ?Sized>(value: &T) -> Result<String> {
   let json = serde_json::to_value(value).map_err(|err| QuarryError::InvalidRequest(format!("not a JSON value: {err}")))?;

   get_canonical_hash(&json)
}

fn write_js_float<W: ?Sized + io::Write>(writer: &mut W, value: f64) -> io::Result<()> {
   writer.write_all(format_js_number(value).as_bytes())
}

/// A compact formatter whose doubles print as `JSON.stringify` prints them.
#[derive(Debug, Clone, Copy, Default)]
pub struct JsCompactFormatter;

impl Formatter for JsCompactFormatter {
   fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
      write_js_float(writer, value)
   }

   fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
      write_js_float(writer, f64::from(value))
   }
}

/// An indenting formatter that matches `JSON.stringify(value, null, indent)`.
pub struct JsPrettyFormatter<'a> {
   inner: PrettyFormatter<'a>,
}

impl<'a> JsPrettyFormatter<'a> {
   pub fn with_indent(indent: &'a [u8]) -> JsPrettyFormatter<'a> {
      JsPrettyFormatter { inner: PrettyFormatter::with_indent(indent) }
   }
}

impl Formatter for JsPrettyFormatter<'_> {
   fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
      write_js_float(writer, value)
   }

   fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
      write_js_float(writer, f64::from(value))
   }

   fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
      self.inner.begin_array(writer)
   }

   fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
      self.inner.end_array(writer)
   }

   fn begin_array_value<W: ?Sized + io::Write>(&mut self, writer: &mut W, first: bool) -> io::Result<()> {
      self.inner.begin_array_value(writer, first)
   }

   fn end_array_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
      self.inner.end_array_value(writer)
   }

   fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
      self.inner.begin_object(writer)
   }

   fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
      self.inner.end_object(writer)
   }

   fn begin_object_key<W: ?Sized + io::Write>(&mut self, writer: &mut W, first: bool) -> io::Result<()> {
      self.inner.begin_object_key(writer, first)
   }

   fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
      self.inner.begin_object_value(writer)
   }

   fn end_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
      self.inner.end_object_value(writer)
   }
}

/// `JSON.stringify(value)`: compact, keys in insertion order.
pub fn to_js_json<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
   let mut out = Vec::new();
   let mut serializer = serde_json::Serializer::with_formatter(&mut out, JsCompactFormatter);

   value.serialize(&mut serializer).map_err(QuarryError::other)?;
   Ok(out)
}

/// `JSON.stringify(value, null, indent)` with an indent of `indent` spaces.
pub fn to_js_json_pretty<T: Serialize + ?Sized>(value: &T, indent: usize) -> Result<Vec<u8>> {
   let spaces = vec![b' '; indent];
   let mut out = Vec::new();
   let mut serializer = serde_json::Serializer::with_formatter(&mut out, JsPrettyFormatter::with_indent(&spaces));

   value.serialize(&mut serializer).map_err(QuarryError::other)?;
   Ok(out)
}

#[cfg(test)]
mod tests {
   use super::*;
   use serde_json::json;

   #[test]
   fn formats_numbers_like_ecmascript() {
      let cases: [(f64, &str); 14] = [
         (2.0, "2"),
         (-0.0, "0"),
         (0.032, "0.032"),
         (1e-7, "1e-7"),
         (1.5e-7, "1.5e-7"),
         (0.000001, "0.000001"),
         (123456789.125, "123456789.125"),
         (1e21, "1e+21"),
         (1.25e22, "1.25e+22"),
         (1e20, "100000000000000000000"),
         (0.1 + 0.2, "0.30000000000000004"),
         (-41.7, "-41.7"),
         (5e-324, "5e-324"),
         (f64::MAX, "1.7976931348623157e+308"),
      ];

      for (value, expected) in cases {
         assert_eq!(format_js_number(value), expected, "{value}");
      }
   }

   #[test]
   fn canonicalizes_like_rfc_8785() {
      let value = json!({ "b": [1, 2.5, "x"], "a": { "\u{e9}": null, "Z": true }, "\u{1f600}": 1e-7, "\u{ffff}": 0 });

      assert_eq!(
         canonicalize_json(&value).unwrap(),
         "{\"a\":{\"Z\":true,\"\u{e9}\":null},\"b\":[1,2.5,\"x\"],\"\u{1f600}\":1e-7,\"\u{ffff}\":0}"
      );
   }

   #[test]
   fn stringifies_like_json_stringify() {
      let value = json!({ "a": 1.0, "b": [], "c": {}, "d": [1, { "e": 0.5 }] });

      assert_eq!(String::from_utf8(to_js_json(&value).unwrap()).unwrap(), "{\"a\":1,\"b\":[],\"c\":{},\"d\":[1,{\"e\":0.5}]}");
      assert_eq!(
         String::from_utf8(to_js_json_pretty(&value, 1).unwrap()).unwrap(),
         "{\n \"a\": 1,\n \"b\": [],\n \"c\": {},\n \"d\": [\n  1,\n  {\n   \"e\": 0.5\n  }\n ]\n}"
      );
   }

   fn js(text: &str) -> String {
      serde_json::from_str::<Value>(text).unwrap().to_js_json()
   }

   #[test]
   fn formats_numbers_like_javascript() {
      let cases = [
         ("1.0", "1"),
         ("-0", "0"),
         ("1E5", "100000"),
         ("1e21", "1e+21"),
         ("123456789012345678901", "123456789012345680000"),
         ("1e-7", "1e-7"),
         ("0.000001", "0.000001"),
         ("2.5e-5", "0.000025"),
         ("-1.5", "-1.5"),
         ("5e-324", "5e-324"),
         ("1.7976931348623157e308", "1.7976931348623157e+308"),
         ("18446744073709551615", "18446744073709552000"),
         ("0.30000000000000004", "0.30000000000000004"),
         // Exactly halfway between two shortest candidates: the even one wins.
         ("951352655420197.25", "951352655420197.2"),
      ];

      for (text, expected) in cases {
         assert_eq!(js(text), expected, "{}", text);
      }
   }

   #[test]
   fn orders_keys_and_escapes_strings_like_javascript() {
      let text = r#"{"b":1,"10":2,"2":3,"01":4,"4294967295":5,"4294967294":6,"z":[true,null,{}]}"#;

      assert_eq!(js(text), r#"{"2":3,"10":2,"4294967294":6,"b":1,"01":4,"4294967295":5,"z":[true,null,{}]}"#);
      assert_eq!("a\u{2028}\"\\\n\u{1}\u{7f}\u{8}é".to_js_json(), "\"a\u{2028}\\\"\\\\\\n\\u0001\u{7f}\\bé\"");
   }
}
