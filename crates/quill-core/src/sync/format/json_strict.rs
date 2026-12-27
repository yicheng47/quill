//! Strict single-pass RFC 8259 JSON parser and Serde `Deserializer` for v2
//! wire metadata.
//!
//! Enforces invariants that permissive JSON decoders silently accept:
//! - Valid UTF-8 and bounded payload size / nesting depth.
//! - Zero duplicate keys at every nesting depth (after full `\uXXXX` and
//!   surrogate-pair decoding, compared by exact UTF-8 bytes without Unicode
//!   normalization).
//! - Exact base-10 integer literals within `i64::MIN..=i64::MAX` (rejects
//!   fractional numbers, scientific notation, `-0`, and leading zeros).
//! - Structs MUST be JSON objects (`deserialize_struct` rejects positional
//!   JSON arrays).
//! - Root must be a JSON object with no trailing tokens.

use std::collections::HashSet;
use std::fmt;

use serde::de::{
    self, DeserializeSeed, Deserializer, EnumAccess, IntoDeserializer, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};

use super::{
    verify_format_version, FormatError, FormatResult, ProtectionMode, MAX_JSON_DEPTH,
    MAX_METADATA_OBJECT_BYTES,
};

/// Parsed strict JSON value preserving exact integer values, raw UTF-8 strings,
/// and exact object member order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StrictJson {
    Null,
    Bool(bool),
    Int(i64),
    String(String),
    Array(Vec<StrictJson>),
    Object(Vec<(String, StrictJson)>),
}

/// Validate that `bytes` is a strict RFC 8259 UTF-8 JSON object with no
/// duplicate keys at any depth, exact `i64` integer syntax on all numbers,
/// bounded nesting depth, and no trailing content.
pub fn validate_strict_json_object(bytes: &[u8]) -> FormatResult<()> {
    let _ = parse_strict_json_object(bytes)?;
    Ok(())
}

/// Parse `bytes` into a strict `StrictJson::Object` tree in a single pass.
pub(crate) fn parse_strict_json_object(bytes: &[u8]) -> FormatResult<StrictJson> {
    if bytes.len() > MAX_METADATA_OBJECT_BYTES {
        return Err(FormatError::MetadataObjectTooLarge {
            actual: bytes.len(),
            max: MAX_METADATA_OBJECT_BYTES,
        });
    }
    let text = std::str::from_utf8(bytes).map_err(|_| FormatError::InvalidUtf8)?;
    let mut scanner = JsonScanner::new(text);
    scanner.skip_ws();
    if scanner.peek() != Some(b'{') {
        return Err(FormatError::MalformedJson {
            detail: "root JSON value must be an object".to_string(),
        });
    }
    let root = scanner.parse_object("$", 0)?;
    scanner.skip_ws();
    if !scanner.is_eof() {
        return Err(FormatError::MalformedJson {
            detail: format!("trailing content at byte offset {}", scanner.pos),
        });
    }
    Ok(root)
}

/// Inspect `format_version` and `protection_mode` on a parsed root JSON object
/// BEFORE full `deny_unknown_fields` deserialization so future format versions
/// or unsupported protection modes carrying new fields or shapes fail closed
/// with `UnsupportedFormatVersion` / `UnsupportedProtectionMode`.
pub(crate) fn probe_strict_header(root: &StrictJson) -> FormatResult<()> {
    let StrictJson::Object(entries) = root else {
        return Err(FormatError::MalformedJson {
            detail: "root JSON value must be an object".to_string(),
        });
    };

    for (key, value) in entries {
        if key == "format_version" {
            match value {
                StrictJson::Int(version) => {
                    let _ = verify_format_version(*version)?;
                }
                other => {
                    return Err(FormatError::MalformedJson {
                        detail: format!(
                            "format_version must be an integer, got {}",
                            other.type_name()
                        ),
                    });
                }
            }
        }
    }

    for (key, value) in entries {
        if key == "protection_mode" {
            match value {
                StrictJson::String(mode) => {
                    let _ = ProtectionMode::parse(mode)?;
                }
                other => {
                    return Err(FormatError::MalformedJson {
                        detail: format!(
                            "protection_mode must be a string, got {}",
                            other.type_name()
                        ),
                    });
                }
            }
        }
    }

    Ok(())
}

/// Deserialize a parsed `StrictJson` value into `T` using strict object-only
/// struct decoding (rejecting positional arrays for structs).
pub(crate) fn deserialize_strict<T>(value: StrictJson) -> FormatResult<T>
where
    T: serde::de::DeserializeOwned,
{
    T::deserialize(value).map_err(|e| FormatError::MalformedJson { detail: e.0 })
}

impl StrictJson {
    fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "boolean",
            Self::Int(_) => "integer",
            Self::String(_) => "string",
            Self::Array(_) => "array",
            Self::Object(_) => "object",
        }
    }
}

// -----------------------------------------------------------------------------
// Single-pass strict RFC 8259 scanner
// -----------------------------------------------------------------------------

struct JsonScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonScanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, path: &str, depth: usize) -> FormatResult<StrictJson> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(FormatError::MalformedJson {
                detail: format!("unexpected end of input at {path}"),
            });
        };
        match b {
            b'{' => self.parse_object(path, depth),
            b'[' => self.parse_array(path, depth),
            b'"' => self.parse_string(path).map(StrictJson::String),
            b't' => {
                self.expect_literal(b"true", path)?;
                Ok(StrictJson::Bool(true))
            }
            b'f' => {
                self.expect_literal(b"false", path)?;
                Ok(StrictJson::Bool(false))
            }
            b'n' => {
                self.expect_literal(b"null", path)?;
                Ok(StrictJson::Null)
            }
            b'-' | b'0'..=b'9' => self.parse_exact_integer(path).map(StrictJson::Int),
            _ => Err(FormatError::MalformedJson {
                detail: format!("unexpected byte 0x{b:02x} at {path}"),
            }),
        }
    }

    fn parse_object(&mut self, path: &str, depth: usize) -> FormatResult<StrictJson> {
        if depth >= MAX_JSON_DEPTH {
            return Err(FormatError::JsonDepthExceeded {
                max: MAX_JSON_DEPTH,
            });
        }
        debug_assert_eq!(self.peek(), Some(b'{'));
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(StrictJson::Object(Vec::new()));
        }

        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut entries: Vec<(String, StrictJson)> = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(FormatError::MalformedJson {
                    detail: format!("expected object key string at {path}"),
                });
            }
            let key = self.parse_string(path)?;
            if !seen_keys.insert(key.clone()) {
                return Err(FormatError::DuplicateJsonKey {
                    key,
                    path: path.to_string(),
                });
            }

            self.skip_ws();
            if self.next_byte() != Some(b':') {
                return Err(FormatError::MalformedJson {
                    detail: format!("expected ':' after key {key:?} at {path}"),
                });
            }

            let child_path = format!("{path}.{key}");
            let val = self.parse_value(&child_path, depth + 1)?;
            entries.push((key, val));
            self.skip_ws();
            match self.next_byte() {
                Some(b',') => continue,
                Some(b'}') => return Ok(StrictJson::Object(entries)),
                _ => {
                    return Err(FormatError::MalformedJson {
                        detail: format!("expected ',' or '}}' in object at {path}"),
                    });
                }
            }
        }
    }

    fn parse_array(&mut self, path: &str, depth: usize) -> FormatResult<StrictJson> {
        if depth >= MAX_JSON_DEPTH {
            return Err(FormatError::JsonDepthExceeded {
                max: MAX_JSON_DEPTH,
            });
        }
        debug_assert_eq!(self.peek(), Some(b'['));
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(StrictJson::Array(Vec::new()));
        }

        let mut items = Vec::new();
        let mut index = 0usize;
        loop {
            let elem_path = format!("{path}[{index}]");
            items.push(self.parse_value(&elem_path, depth + 1)?);
            index += 1;
            self.skip_ws();
            match self.next_byte() {
                Some(b',') => continue,
                Some(b']') => return Ok(StrictJson::Array(items)),
                _ => {
                    return Err(FormatError::MalformedJson {
                        detail: format!("expected ',' or ']' in array at {path}"),
                    });
                }
            }
        }
    }

    fn parse_string(&mut self, path: &str) -> FormatResult<String> {
        debug_assert_eq!(self.peek(), Some(b'"'));
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    let esc = self.next_byte().ok_or_else(|| FormatError::MalformedJson {
                        detail: format!("unterminated escape sequence at {path}"),
                    })?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code_unit = self.parse_hex4(path)?;
                            if (0xD800..=0xDBFF).contains(&code_unit) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(FormatError::MalformedJson {
                                        detail: format!("lone high UTF-16 surrogate at {path}"),
                                    });
                                }
                                self.pos += 2;
                                let low = self.parse_hex4(path)?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(FormatError::MalformedJson {
                                        detail: format!("invalid low UTF-16 surrogate at {path}"),
                                    });
                                }
                                let scalar = 0x10000
                                    + (((code_unit as u32 - 0xD800) << 10)
                                        | (low as u32 - 0xDC00));
                                let ch = char::from_u32(scalar).ok_or_else(|| {
                                    FormatError::MalformedJson {
                                        detail: format!("invalid Unicode scalar at {path}"),
                                    }
                                })?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code_unit) {
                                return Err(FormatError::MalformedJson {
                                    detail: format!("lone low UTF-16 surrogate at {path}"),
                                });
                            } else {
                                let ch = char::from_u32(code_unit as u32).ok_or_else(|| {
                                    FormatError::MalformedJson {
                                        detail: format!("invalid Unicode escape at {path}"),
                                    }
                                })?;
                                out.push(ch);
                            }
                        }
                        _ => {
                            return Err(FormatError::MalformedJson {
                                detail: format!("invalid escape '\\{}' at {path}", esc as char),
                            });
                        }
                    }
                    chunk_start = self.pos;
                }
                0x00..=0x1F => {
                    return Err(FormatError::MalformedJson {
                        detail: format!("unescaped control byte 0x{b:02x} in string at {path}"),
                    });
                }
                _ => {
                    self.pos += 1;
                }
            }
        }

        Err(FormatError::MalformedJson {
            detail: format!("unterminated JSON string at {path}"),
        })
    }

    fn parse_hex4(&mut self, path: &str) -> FormatResult<u16> {
        let Some(slice) = self.bytes.get(self.pos..self.pos + 4) else {
            return Err(FormatError::MalformedJson {
                detail: format!("truncated \\uXXXX escape at {path}"),
            });
        };
        let mut val = 0u16;
        for &b in slice {
            let nibble = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => {
                    return Err(FormatError::MalformedJson {
                        detail: format!("invalid hex digit in \\uXXXX escape at {path}"),
                    });
                }
            };
            val = (val << 4) | nibble;
        }
        self.pos += 4;
        Ok(val)
    }

    fn expect_literal(&mut self, expected: &[u8], path: &str) -> FormatResult<()> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(FormatError::MalformedJson {
                detail: format!("invalid literal at {path}"),
            })
        }
    }

    fn parse_exact_integer(&mut self, path: &str) -> FormatResult<i64> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(FormatError::MalformedJson {
                        detail: format!("leading zero in JSON number at {path}"),
                    });
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(FormatError::MalformedJson {
                    detail: format!("malformed JSON number at {path}"),
                });
            }
        }

        if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
            while let Some(b) = self.peek() {
                if matches!(b, b'.' | b'e' | b'E' | b'+' | b'-' | b'0'..=b'9') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            let raw = self.src[start..self.pos].to_string();
            return Err(FormatError::NonIntegerJsonNumber {
                raw,
                path: path.to_string(),
            });
        }

        let raw = &self.src[start..self.pos];
        if raw == "-0" {
            return Err(FormatError::NonIntegerJsonNumber {
                raw: raw.to_string(),
                path: path.to_string(),
            });
        }
        raw.parse::<i64>().map_err(|_| FormatError::IntegerOutOfBounds {
            field: "json_integer",
            detail: format!("{raw} at {path} is outside signed 64-bit integer range"),
        })
    }
}

// -----------------------------------------------------------------------------
// Strict Serde Deserializer (object-only structs, zero type coercion)
// -----------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct StrictDeError(String);

impl fmt::Display for StrictDeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StrictDeError {}

impl de::Error for StrictDeError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

impl<'de> Deserializer<'de> for StrictJson {
    type Error = StrictDeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Null => visitor.visit_unit(),
            Self::Bool(b) => visitor.visit_bool(b),
            Self::Int(i) => visitor.visit_i64(i),
            Self::String(s) => visitor.visit_string(s),
            Self::Array(items) => visitor.visit_seq(StrictSeqAccess(items.into_iter())),
            Self::Object(entries) => visitor.visit_map(StrictMapAccess {
                iter: entries.into_iter(),
                pending_value: None,
            }),
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Bool(b) => visitor.visit_bool(b),
            other => Err(StrictDeError(format!(
                "expected boolean, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_i64(visitor)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_i64(visitor)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_i64(visitor)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Int(i) => visitor.visit_i64(i),
            other => Err(StrictDeError(format!(
                "expected integer, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_u64(visitor)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_u64(visitor)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_u64(visitor)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Int(i) if i >= 0 => visitor.visit_u64(i as u64),
            Self::Int(i) => Err(StrictDeError(format!(
                "expected unsigned integer, got negative {i}"
            ))),
            other => Err(StrictDeError(format!(
                "expected integer, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_f32<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
        Err(StrictDeError("floating-point values are forbidden in v2 wire format".into()))
    }

    fn deserialize_f64<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
        Err(StrictDeError("floating-point values are forbidden in v2 wire format".into()))
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_string(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_string(visitor)
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::String(s) => visitor.visit_string(s),
            other => Err(StrictDeError(format!(
                "expected string, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
        Err(StrictDeError("raw bytes are not supported in JSON".into()))
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
        Err(StrictDeError("raw bytes are not supported in JSON".into()))
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Null => visitor.visit_none(),
            other => visitor.visit_some(other),
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Null => visitor.visit_unit(),
            other => Err(StrictDeError(format!(
                "expected null, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Array(items) => visitor.visit_seq(StrictSeqAccess(items.into_iter())),
            other => Err(StrictDeError(format!(
                "expected array, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Object(entries) => visitor.visit_map(StrictMapAccess {
                iter: entries.into_iter(),
                pending_value: None,
            }),
            other => Err(StrictDeError(format!(
                "expected JSON object, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        // Strictly reject positional JSON arrays for structs AND require every
        // declared field (including nullable fields, which must be explicit `null`).
        match self {
            Self::Object(entries) => {
                for &required in fields {
                    if !entries.iter().any(|(k, _)| k == required) {
                        return Err(StrictDeError(format!(
                            "missing required field `{required}` in {name}"
                        )));
                    }
                }
                visitor.visit_map(StrictMapAccess {
                    iter: entries.into_iter(),
                    pending_value: None,
                })
            }
            other => Err(StrictDeError(format!(
                "expected JSON object for {name}, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self {
            Self::String(s) => visitor.visit_enum(StrictUnitEnumAccess(s)),
            other => Err(StrictDeError(format!(
                "expected string enum variant for {name}, got {}",
                other.type_name()
            ))),
        }
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_string(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.deserialize_any(visitor)
    }
}

struct StrictSeqAccess(std::vec::IntoIter<StrictJson>);

impl<'de> SeqAccess<'de> for StrictSeqAccess {
    type Error = StrictDeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        match self.0.next() {
            Some(val) => seed.deserialize(val).map(Some),
            None => Ok(None),
        }
    }
}

struct StrictMapAccess {
    iter: std::vec::IntoIter<(String, StrictJson)>,
    pending_value: Option<StrictJson>,
}

impl<'de> MapAccess<'de> for StrictMapAccess {
    type Error = StrictDeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        match self.iter.next() {
            Some((k, v)) => {
                self.pending_value = Some(v);
                seed.deserialize(StrictJson::String(k)).map(Some)
            }
            None => Ok(None),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let val = self
            .pending_value
            .take()
            .ok_or_else(|| StrictDeError("map value requested without key".into()))?;
        seed.deserialize(val)
    }
}

struct StrictUnitEnumAccess(String);

impl<'de> EnumAccess<'de> for StrictUnitEnumAccess {
    type Error = StrictDeError;
    type Variant = StrictUnitVariantAccess;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Self::Error> {
        let val = seed.deserialize(self.0.into_deserializer())?;
        Ok((val, StrictUnitVariantAccess))
    }
}

struct StrictUnitVariantAccess;

impl<'de> VariantAccess<'de> for StrictUnitVariantAccess {
    type Error = StrictDeError;

    fn unit_variant(self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(
        self,
        _seed: T,
    ) -> Result<T::Value, Self::Error> {
        Err(StrictDeError("expected unit enum variant".into()))
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        _len: usize,
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        Err(StrictDeError("expected unit enum variant".into()))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        Err(StrictDeError("expected unit enum variant".into()))
    }
}
