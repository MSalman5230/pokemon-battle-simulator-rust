//! A JSON-safe binary value stream for `battle-delta-v4` observations.
//!
//! Each game reply is a single JSON string starting with `$battle_delta_v4:`.
//! Decoders rebuild exactly the value
//! that `serde_json` would have written and a JSON parser would have read.
//! Strings are interned per game, so the table is reset with a new snapshot.
//!
//! The stream only uses printable ASCII without `"` or `\`. Unsigned integers
//! are base-32, most significant digit first. Continuation digits are
//! `]`..=`|` and the final digit is `#`..=`B`. Other values start with a tag:
//!
//! - `N` null, `T` true, `F` false
//! - `M` followed by the magnitude of a negative integer
//! - `D` followed by the high and low 32 bits of an IEEE-754 double
//! - `L` followed by a decimal string for integers outside 53 bits
//! - `S` followed by a string ID
//! - `[` values `~` for an array, `O` (key-ID value)* `~` for an object
//!
//! A string definition is a length followed by its characters. An even
//! length `2n` precedes `n` raw characters. An odd length `2n + 1` precedes
//! `n` UTF-16 code units, each written as an unsigned integer.

use serde::{
    Serialize,
    ser::{self, Impossible},
};
use serde_json::Value;
use std::{
    collections::HashMap,
    fmt::Display,
    hash::{BuildHasherDefault, Hasher},
};

pub(super) const TERMINAL: u8 = b'#';
pub(super) const CONTINUATION: u8 = b']';
const MAX_SAFE: u64 = (1 << 53) - 1;
const RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

#[derive(Debug)]
pub struct Error(String);

impl Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl ser::Error for Error {
    fn custom<T: Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

impl From<Error> for serde_json::Error {
    fn from(error: Error) -> Self {
        <serde_json::Error as ser::Error>::custom(error.0)
    }
}

/// Word-at-a-time multiplicative hashing for short identifier strings.
#[derive(Default)]
pub(super) struct FastHasher(u64);

impl Hasher for FastHasher {
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0xf135_7aea_2e62_a9c5;
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            let word = u64::from_le_bytes(*chunk);
            self.0 = (self.0.rotate_left(26) ^ word).wrapping_mul(K);
        }
        if !rest.is_empty() {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.0 = (self.0.rotate_left(26) ^ u64::from_le_bytes(word)).wrapping_mul(K);
        }
    }

    fn write_u8(&mut self, byte: u8) {
        self.0 = (self.0.rotate_left(26) ^ u64::from(byte)).wrapping_mul(0xf135_7aea_2e62_a9c5);
    }

    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

const RECENT: usize = 256;

/// The strings already defined in one game's stream.
pub(super) struct Interner {
    ids: HashMap<Box<str>, u32, BuildHasherDefault<FastHasher>>,
    strings: Vec<Box<str>>,
    // Most observed strings are borrowed from long-lived battle or dex data.
    // Cache IDs by address, and confirm every hit by comparing the text.
    recent: Box<[(usize, u32); RECENT]>,
}

impl Default for Interner {
    fn default() -> Self {
        Self {
            ids: HashMap::default(),
            strings: Vec::new(),
            recent: Box::new([(0, u32::MAX); RECENT]),
        }
    }
}

impl Interner {
    pub(super) fn len(&self) -> usize {
        self.strings.len()
    }

    #[inline]
    pub(super) fn id(&mut self, text: &str) -> u32 {
        let address = text.as_ptr() as usize;
        let slot = (address.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) % RECENT;
        let (cached, id) = self.recent[slot];
        if cached == address
            && let Some(known) = self.strings.get(id as usize)
            && **known == *text
        {
            return id;
        }
        let id = self.lookup(text);
        self.recent[slot] = (address, id);
        id
    }

    fn lookup(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.ids.get(text) {
            return id;
        }
        let id = u32::try_from(self.strings.len()).expect("string table overflow");
        self.ids.insert(text.into(), id);
        self.strings.push(text.into());
        id
    }

    /// Write every string defined since `start`, preceded by their count.
    pub(super) fn write_definitions(&self, out: &mut Vec<u8>, start: usize) {
        uint(out, (self.strings.len() - start) as u64);
        for text in &self.strings[start..] {
            definition(out, text);
        }
    }
}

#[inline]
pub(super) fn uint(out: &mut Vec<u8>, value: u64) {
    if value < 32 {
        out.push(TERMINAL + value as u8);
    } else if value < 1024 {
        out.extend_from_slice(&[
            CONTINUATION + (value >> 5) as u8,
            TERMINAL + (value & 31) as u8,
        ]);
    } else {
        long_uint(out, value);
    }
}

fn long_uint(out: &mut Vec<u8>, value: u64) {
    let digits = (64 - value.leading_zeros()).div_ceil(5) as usize;
    let mut buffer = [0; 13];
    for (i, byte) in buffer[..digits].iter_mut().enumerate() {
        let shift = 5 * (digits - 1 - i);
        *byte = CONTINUATION + ((value >> shift) & 31) as u8;
    }
    buffer[digits - 1] = TERMINAL + (value & 31) as u8;
    out.extend_from_slice(&buffer[..digits]);
}

fn raw_safe(text: &str) -> bool {
    text.bytes()
        .all(|byte| (0x20..0x7f).contains(&byte) && byte != b'"' && byte != b'\\')
}

/// Define a string inline, for game keys and the string table.
pub(super) fn definition(out: &mut Vec<u8>, text: &str) {
    if raw_safe(text) {
        uint(out, 2 * text.len() as u64);
        out.extend_from_slice(text.as_bytes());
    } else {
        uint(out, 2 * text.encode_utf16().count() as u64 + 1);
        for unit in text.encode_utf16() {
            uint(out, u64::from(unit));
        }
    }
}

pub(super) fn write<T: Serialize + ?Sized>(
    out: &mut Vec<u8>,
    strings: &mut Interner,
    value: &T,
) -> Result<(), Error> {
    value.serialize(&mut Encoder { out, strings })
}

pub(super) struct Encoder<'a> {
    pub(super) out: &'a mut Vec<u8>,
    pub(super) strings: &'a mut Interner,
}

impl Encoder<'_> {
    fn unsigned(&mut self, value: u64) {
        if value > MAX_SAFE {
            self.out.push(b'L');
            definition(self.out, &value.to_string());
        } else {
            uint(self.out, value);
        }
    }

    fn signed(&mut self, value: i64) {
        if value >= 0 {
            self.unsigned(value as u64);
        } else if value.unsigned_abs() > MAX_SAFE {
            self.out.push(b'L');
            definition(self.out, &value.to_string());
        } else {
            self.out.push(b'M');
            uint(self.out, value.unsigned_abs());
        }
    }

    fn double(&mut self, value: f64) {
        if !value.is_finite() {
            // serde_json writes non-finite numbers as null.
            self.out.push(b'N');
            return;
        }
        let bits = value.to_bits();
        self.out.push(b'D');
        uint(self.out, bits >> 32);
        uint(self.out, bits & 0xffff_ffff);
    }

    fn string(&mut self, text: &str) {
        self.out.push(b'S');
        let id = self.strings.id(text);
        uint(self.out, u64::from(id));
    }

    fn key(&mut self, text: &str) {
        let id = self.strings.id(text);
        uint(self.out, u64::from(id));
    }
}

pub(super) struct Compound<'a, 'b> {
    encoder: &'a mut Encoder<'b>,
    raw: bool,
}

impl<'a, 'b> ser::Serializer for &'a mut Encoder<'b> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Compound<'a, 'b>;
    type SerializeTuple = Compound<'a, 'b>;
    type SerializeTupleStruct = Compound<'a, 'b>;
    type SerializeTupleVariant = Compound<'a, 'b>;
    type SerializeMap = Compound<'a, 'b>;
    type SerializeStruct = Compound<'a, 'b>;
    type SerializeStructVariant = Compound<'a, 'b>;

    fn serialize_bool(self, v: bool) -> Result<(), Error> {
        self.out.push(if v { b'T' } else { b'F' });
        Ok(())
    }

    fn serialize_i8(self, v: i8) -> Result<(), Error> {
        self.signed(v.into());
        Ok(())
    }

    fn serialize_i16(self, v: i16) -> Result<(), Error> {
        self.signed(v.into());
        Ok(())
    }

    fn serialize_i32(self, v: i32) -> Result<(), Error> {
        self.signed(v.into());
        Ok(())
    }

    fn serialize_i64(self, v: i64) -> Result<(), Error> {
        self.signed(v);
        Ok(())
    }

    fn serialize_i128(self, v: i128) -> Result<(), Error> {
        if let Ok(v) = i64::try_from(v) {
            self.signed(v);
        } else {
            self.out.push(b'L');
            definition(self.out, &v.to_string());
        }
        Ok(())
    }

    fn serialize_u8(self, v: u8) -> Result<(), Error> {
        uint(self.out, v.into());
        Ok(())
    }

    fn serialize_u16(self, v: u16) -> Result<(), Error> {
        uint(self.out, v.into());
        Ok(())
    }

    fn serialize_u32(self, v: u32) -> Result<(), Error> {
        uint(self.out, v.into());
        Ok(())
    }

    fn serialize_u64(self, v: u64) -> Result<(), Error> {
        self.unsigned(v);
        Ok(())
    }

    fn serialize_u128(self, v: u128) -> Result<(), Error> {
        if let Ok(v) = u64::try_from(v) {
            self.unsigned(v);
        } else {
            self.out.push(b'L');
            definition(self.out, &v.to_string());
        }
        Ok(())
    }

    fn serialize_f32(self, v: f32) -> Result<(), Error> {
        // JSON stores the shortest f32 decimal, which a reader parses as f64.
        if v.is_finite() {
            let text = serde_json::to_string(&v).map_err(|e| Error(e.to_string()))?;
            self.double(text.parse().map_err(|_| Error("invalid f32".into()))?);
        } else {
            self.out.push(b'N');
        }
        Ok(())
    }

    fn serialize_f64(self, v: f64) -> Result<(), Error> {
        self.double(v);
        Ok(())
    }

    fn serialize_char(self, v: char) -> Result<(), Error> {
        self.string(v.encode_utf8(&mut [0; 4]));
        Ok(())
    }

    fn serialize_str(self, v: &str) -> Result<(), Error> {
        self.string(v);
        Ok(())
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
        self.out.push(b'[');
        for &byte in v {
            uint(self.out, byte.into());
        }
        self.out.push(b'~');
        Ok(())
    }

    fn serialize_none(self) -> Result<(), Error> {
        self.out.push(b'N');
        Ok(())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Error> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), Error> {
        self.out.push(b'N');
        Ok(())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<(), Error> {
        self.string(variant);
        Ok(())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.out.push(b'O');
        self.key(variant);
        value.serialize(&mut *self)?;
        self.out.push(b'~');
        Ok(())
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        self.out.push(b'[');
        Ok(Compound {
            encoder: self,
            raw: false,
        })
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Error> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        self.out.push(b'O');
        self.key(variant);
        self.out.push(b'[');
        Ok(Compound {
            encoder: self,
            raw: false,
        })
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        self.out.push(b'O');
        Ok(Compound {
            encoder: self,
            raw: false,
        })
    }

    fn serialize_struct(
        self,
        name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        let raw = name == RAW_VALUE_TOKEN;
        if !raw {
            self.out.push(b'O');
        }
        Ok(Compound { encoder: self, raw })
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        self.out.push(b'O');
        self.key(variant);
        self.out.push(b'O');
        Ok(Compound {
            encoder: self,
            raw: false,
        })
    }
}

impl ser::SerializeSeq for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.encoder)
    }

    fn end(self) -> Result<(), Error> {
        self.encoder.out.push(b'~');
        Ok(())
    }
}

impl ser::SerializeTuple for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.encoder)
    }

    fn end(self) -> Result<(), Error> {
        self.encoder.out.push(b'~');
        Ok(())
    }
}

impl ser::SerializeTupleStruct for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.encoder)
    }

    fn end(self) -> Result<(), Error> {
        self.encoder.out.push(b'~');
        Ok(())
    }
}

impl ser::SerializeTupleVariant for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.encoder)
    }

    fn end(self) -> Result<(), Error> {
        self.encoder.out.extend_from_slice(b"~~");
        Ok(())
    }
}

impl ser::SerializeMap for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Error> {
        key.serialize(KeyEncoder(&mut *self.encoder))
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.encoder)
    }

    fn end(self) -> Result<(), Error> {
        self.encoder.out.push(b'~');
        Ok(())
    }
}

impl ser::SerializeStruct for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        if self.raw {
            // Re-encode embedded JSON text as the value it represents.
            let text = value.serialize(RawText)?;
            let value: Value = serde_json::from_str(&text).map_err(|e| Error(e.to_string()))?;
            return value.serialize(&mut *self.encoder);
        }
        self.encoder.key(key);
        value.serialize(&mut *self.encoder)
    }

    fn end(self) -> Result<(), Error> {
        if !self.raw {
            self.encoder.out.push(b'~');
        }
        Ok(())
    }
}

impl ser::SerializeStructVariant for Compound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.encoder.key(key);
        value.serialize(&mut *self.encoder)
    }

    fn end(self) -> Result<(), Error> {
        self.encoder.out.extend_from_slice(b"~~");
        Ok(())
    }
}

/// JSON object keys are strings. Like `serde_json`, accept integer, boolean,
/// and character keys and store their text.
struct KeyEncoder<'a, 'b>(&'a mut Encoder<'b>);

fn key_error() -> Error {
    Error("key must be a string".into())
}

impl ser::Serializer for KeyEncoder<'_, '_> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Impossible<(), Error>;
    type SerializeTuple = Impossible<(), Error>;
    type SerializeTupleStruct = Impossible<(), Error>;
    type SerializeTupleVariant = Impossible<(), Error>;
    type SerializeMap = Impossible<(), Error>;
    type SerializeStruct = Impossible<(), Error>;
    type SerializeStructVariant = Impossible<(), Error>;

    fn serialize_bool(self, v: bool) -> Result<(), Error> {
        self.0.key(if v { "true" } else { "false" });
        Ok(())
    }
    fn serialize_i8(self, v: i8) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_i16(self, v: i16) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_i32(self, v: i32) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_i64(self, v: i64) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_i128(self, v: i128) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_u8(self, v: u8) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_u16(self, v: u16) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_u32(self, v: u32) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_u64(self, v: u64) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_u128(self, v: u128) -> Result<(), Error> {
        self.0.key(&v.to_string());
        Ok(())
    }
    fn serialize_f32(self, _v: f32) -> Result<(), Error> {
        Err(key_error())
    }
    fn serialize_f64(self, _v: f64) -> Result<(), Error> {
        Err(key_error())
    }
    fn serialize_char(self, v: char) -> Result<(), Error> {
        self.0.key(v.encode_utf8(&mut [0; 4]));
        Ok(())
    }
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        self.0.key(v);
        Ok(())
    }
    fn serialize_bytes(self, _v: &[u8]) -> Result<(), Error> {
        Err(key_error())
    }
    fn serialize_none(self) -> Result<(), Error> {
        Err(key_error())
    }
    fn serialize_some<T: Serialize + ?Sized>(self, _value: &T) -> Result<(), Error> {
        Err(key_error())
    }
    fn serialize_unit(self) -> Result<(), Error> {
        Err(key_error())
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
        Err(key_error())
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<(), Error> {
        self.0.key(variant);
        Ok(())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<(), Error> {
        Err(key_error())
    }
    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        Err(key_error())
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Error> {
        Err(key_error())
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        Err(key_error())
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        Err(key_error())
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        Err(key_error())
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        Err(key_error())
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        Err(key_error())
    }
}

/// Extract the JSON text carried by `serde_json::value::RawValue`.
struct RawText;

impl ser::Serializer for RawText {
    type Ok = String;
    type Error = Error;
    type SerializeSeq = Impossible<String, Error>;
    type SerializeTuple = Impossible<String, Error>;
    type SerializeTupleStruct = Impossible<String, Error>;
    type SerializeTupleVariant = Impossible<String, Error>;
    type SerializeMap = Impossible<String, Error>;
    type SerializeStruct = Impossible<String, Error>;
    type SerializeStructVariant = Impossible<String, Error>;

    fn serialize_str(self, v: &str) -> Result<String, Error> {
        Ok(v.to_owned())
    }
    fn serialize_bool(self, _v: bool) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_i8(self, _v: i8) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_i16(self, _v: i16) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_i32(self, _v: i32) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_i64(self, _v: i64) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_u8(self, _v: u8) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_u16(self, _v: u16) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_u32(self, _v: u32) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_u64(self, _v: u64) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_f32(self, _v: f32) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_f64(self, _v: f64) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_char(self, _v: char) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_bytes(self, _v: &[u8]) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_none(self) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_some<T: Serialize + ?Sized>(self, _value: &T) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_unit(self) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
    ) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _value: &T,
    ) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<String, Error> {
        Err(raw_error())
    }
    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        Err(raw_error())
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Error> {
        Err(raw_error())
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        Err(raw_error())
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        Err(raw_error())
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        Err(raw_error())
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        Err(raw_error())
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        Err(raw_error())
    }
}

fn raw_error() -> Error {
    Error("expected embedded JSON text".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn integers_use_base32_digits() {
        let mut out = Vec::new();
        for value in [0, 31, 32, 1023, 1024, MAX_SAFE] {
            out.clear();
            uint(&mut out, value);
            let (last, rest) = out.split_last().unwrap();
            let mut decoded = 0u64;
            for digit in rest {
                assert!((CONTINUATION..CONTINUATION + 32).contains(digit));
                decoded = decoded * 32 + u64::from(digit - CONTINUATION);
            }
            assert!((TERMINAL..TERMINAL + 32).contains(last));
            assert_eq!(decoded * 32 + u64::from(last - TERMINAL), value);
        }
    }

    #[test]
    fn stream_is_json_string_safe() {
        let mut strings = Interner::default();
        let mut out = Vec::new();
        let value = json!({"a": [1.5, -3, null, true, "Flabébé\"\\"], "b": {}, "c": u64::MAX});
        write(&mut out, &mut strings, &value).unwrap();
        strings.write_definitions(&mut out, 0);
        assert!(
            out.iter()
                .all(|b| (0x20..0x7f).contains(b) && *b != b'"' && *b != b'\\')
        );
        assert_eq!(strings.len(), 4);
    }
}
