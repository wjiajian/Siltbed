//! Reading the few needed fields out of a line of JSON.
//!
//! Undeclared fields are skipped without being stored. A declared field that holds another type
//! than expected does not fail the line by itself, but it can be told apart from an absent one:
//! what decides about an author must not fall back to a default because of it.

use std::fmt;
use std::marker::PhantomData;

use serde::de::value::MapAccessDeserializer;
use serde::de::{self, DeserializeOwned, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use siltbed_core::ingest::{MAX_ALIAS_PATH_BYTES, MAX_VENDOR_META_STR_CHARS};
use siltbed_core::model::MAX_NATIVE_SESSION_ID_LEN;

use crate::reader::BadLine;

/// Upper bound on elements materialized from any JSON array or map to prevent memory amplification
/// on pathological 16 MiB lines (e.g. millions of tiny objects or keys).
pub(crate) const MAX_COLLECTION_ELEMENTS: usize = 10_000;

/// Maximum character length for allowlisted metadata, author markers, versions, and enums (§3.12).
pub(crate) const MAX_SHORT_FIELD_CHARS: usize = MAX_VENDOR_META_STR_CHARS;

/// Parse a line that must be a JSON object.
pub(crate) fn parse<T: Record>(line: &[u8]) -> Result<T, BadLine> {
    let line = std::str::from_utf8(line).map_err(|_| BadLine("invalid_utf8"))?;
    match serde_json::from_str::<Field<T>>(line) {
        Ok(record) => record.required(),
        // Such as a duplicate field or a parsed collection exceeding `MAX_COLLECTION_ELEMENTS`.
        Err(err) if err.is_data() => Err(BadLine::UNEXPECTED_SHAPE),
        Err(_) => Err(BadLine("invalid_json")),
    }
}

/// A struct read from a JSON object, field by field.
pub(crate) trait Record: DeserializeOwned {}

/// What one JSON value is read as. A kind of value that is not handled is a wrong type.
pub(crate) trait FromJson: Sized {
    fn from_str(_: &str) -> Option<Self> {
        None
    }

    fn from_i64(_: i64) -> Option<Self> {
        None
    }

    fn from_bool(_: bool) -> Option<Self> {
        None
    }

    fn from_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Option<Self>, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn from_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<Option<Self>, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

impl<T: Record> FromJson for T {
    fn from_map<'de, A: MapAccess<'de>>(map: A) -> Result<Option<Self>, A::Error> {
        let mut bounded = BoundedMapAccess {
            inner: map,
            seen: 0,
        };
        let value = T::deserialize(MapAccessDeserializer::new(&mut bounded))?;
        Ok(Some(value))
    }
}

struct BoundedMapAccess<A> {
    inner: A,
    seen: usize,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for BoundedMapAccess<A> {
    type Error = A::Error;

    fn next_key_seed<K: de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        if self.seen >= MAX_COLLECTION_ELEMENTS {
            if self.inner.next_key::<IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("collection limit exceeded"));
            }
            return Ok(None);
        }
        let key = self.inner.next_key_seed(seed)?;
        if key.is_some() {
            self.seen += 1;
        }
        Ok(key)
    }

    fn next_value_seed<V: de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.next_value_seed(seed)
    }
}

/// Read up to [`MAX_COLLECTION_ELEMENTS`] entries from a JSON map. Exceeding the cap returns a
/// deserialization data error so the enclosing line is rejected as `unexpected_shape` (§3.12).
pub(crate) fn read_bounded_map<'de, A, V, F>(mut map: A, mut on_entry: F) -> Result<(), A::Error>
where
    A: MapAccess<'de>,
    V: Deserialize<'de>,
    F: FnMut(String, V),
{
    let mut count = 0usize;
    while let Some(key) = map.next_key::<String>()? {
        count += 1;
        if count > MAX_COLLECTION_ELEMENTS {
            return Err(de::Error::custom("collection limit exceeded"));
        }
        let value = map.next_value::<V>()?;
        on_entry(key, value);
    }
    Ok(())
}

/// A short string field capped at [`MAX_SHORT_FIELD_CHARS`] Unicode scalar values. Overlong values
/// become [`Field::WrongType`] without allocating or retaining the raw string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShortString(String);

impl ShortString {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl FromJson for ShortString {
    fn from_str(value: &str) -> Option<Self> {
        if value.len() <= MAX_SHORT_FIELD_CHARS || value.chars().count() <= MAX_SHORT_FIELD_CHARS {
            Some(Self(value.to_owned()))
        } else {
            None
        }
    }
}

/// A UTF-8 string field capped at `MAX_BYTES` bytes. Overlong values become [`Field::WrongType`]
/// without allocating or retaining the raw string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundedBytes<const MAX_BYTES: usize>(String);

pub(crate) type PathString = BoundedBytes<MAX_ALIAS_PATH_BYTES>;
pub(crate) type SessionIdString = BoundedBytes<MAX_NATIVE_SESSION_ID_LEN>;

impl<const MAX_BYTES: usize> BoundedBytes<MAX_BYTES> {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl<const MAX_BYTES: usize> FromJson for BoundedBytes<MAX_BYTES> {
    fn from_str(value: &str) -> Option<Self> {
        (value.len() <= MAX_BYTES).then(|| Self(value.to_owned()))
    }
}

impl FromJson for String {
    fn from_str(value: &str) -> Option<Self> {
        Some(value.to_owned())
    }
}

impl FromJson for i64 {
    fn from_i64(value: i64) -> Option<Self> {
        Some(value)
    }
}

impl FromJson for bool {
    fn from_bool(value: bool) -> Option<Self> {
        Some(value)
    }
}

/// Every element must have the expected type, and the array must stay within
/// [`MAX_COLLECTION_ELEMENTS`]. Exceeding the cap returns a deserialization data error so the
/// enclosing line is rejected as `unexpected_shape` (§3.12).
impl<T: FromJson> FromJson for Vec<T> {
    fn from_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Option<Self>, A::Error> {
        let mut items = Self::new();
        let mut seen = 0usize;
        let mut wrong_type = false;
        while seen < MAX_COLLECTION_ELEMENTS {
            if wrong_type {
                if seq.next_element::<IgnoredAny>()?.is_none() {
                    return Ok(None);
                }
            } else {
                let Some(item) = seq.next_element::<Field<T>>()? else {
                    return Ok(Some(items));
                };
                if let Field::Valid(item) = item {
                    items.push(item);
                } else {
                    items.clear();
                    wrong_type = true;
                }
            }
            seen += 1;
        }
        if seq.next_element::<IgnoredAny>()?.is_some() {
            return Err(de::Error::custom("collection limit exceeded"));
        }
        Ok((!wrong_type).then_some(items))
    }
}

/// A list that vendors may shorten to a plain string.
#[derive(Debug)]
pub(crate) enum TextOrList<T> {
    Text(String),
    List(Vec<T>),
}

impl<T: FromJson> FromJson for TextOrList<T> {
    fn from_str(value: &str) -> Option<Self> {
        Some(Self::Text(value.to_owned()))
    }

    fn from_seq<'de, A: SeqAccess<'de>>(seq: A) -> Result<Option<Self>, A::Error> {
        Ok(Vec::from_seq(seq)?.map(Self::List))
    }
}

/// A field that need not be there or hold what is expected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Field<T> {
    #[default]
    Missing,
    Null,
    WrongType,
    Valid(T),
}

impl<T> Field<T> {
    /// The value of a field the line is useless without.
    pub fn required(self) -> Result<T, BadLine> {
        self.valid().ok_or(BadLine::UNEXPECTED_SHAPE)
    }

    /// The value of a field that may be absent or `null`.
    pub fn optional(self) -> Result<Option<T>, BadLine> {
        match self {
            Self::Missing | Self::Null => Ok(None),
            Self::WrongType => Err(BadLine::UNEXPECTED_SHAPE),
            Self::Valid(value) => Ok(Some(value)),
        }
    }

    pub fn valid(self) -> Option<T> {
        match self {
            Self::Valid(value) => Some(value),
            _ => None,
        }
    }

    pub const fn as_ref(&self) -> Field<&T> {
        match self {
            Self::Missing => Field::Missing,
            Self::Null => Field::Null,
            Self::WrongType => Field::WrongType,
            Self::Valid(value) => Field::Valid(value),
        }
    }
}

impl Field<String> {
    /// Like [`Field::required`], and not empty either.
    pub fn required_text(self) -> Result<String, BadLine> {
        self.text().ok_or(BadLine::UNEXPECTED_SHAPE)
    }

    /// The text, if there is any.
    pub fn text(self) -> Option<String> {
        self.valid().filter(|text| !text.is_empty())
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_ref().valid().map(String::as_str)
    }
}

impl Field<ShortString> {
    /// The text, if present and non-empty.
    pub fn text(self) -> Option<String> {
        self.valid()
            .map(ShortString::into_inner)
            .filter(|text| !text.is_empty())
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_ref().valid().map(ShortString::as_str)
    }
}

impl<const MAX_BYTES: usize> Field<BoundedBytes<MAX_BYTES>> {
    /// The text, if present and non-empty.
    pub fn text(self) -> Option<String> {
        self.valid()
            .map(BoundedBytes::into_inner)
            .filter(|text| !text.is_empty())
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_ref().valid().map(BoundedBytes::as_str)
    }
}

impl<'de, T: FromJson> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(FieldVisitor(PhantomData))
    }
}

struct FieldVisitor<T>(PhantomData<T>);

fn typed<T>(value: Option<T>) -> Field<T> {
    value.map_or(Field::WrongType, Field::Valid)
}

impl<'de, T: FromJson> Visitor<'de> for FieldVisitor<T> {
    type Value = Field<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Field::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(typed(T::from_bool(value)))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(typed(T::from_i64(value)))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(typed(i64::try_from(value).ok().and_then(T::from_i64)))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(Field::WrongType)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(typed(T::from_str(value)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        T::from_seq(seq).map(typed)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        T::from_map(map).map(typed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(default)]
    struct Sample {
        text: Field<String>,
        number: Field<i64>,
        flag: Field<bool>,
        list: Field<Vec<String>>,
        objects: Field<Vec<Inner>>,
        inner: Field<Inner>,
    }

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(default)]
    struct Inner {
        text: Field<String>,
    }

    impl Record for Sample {}
    impl Record for Inner {}

    fn sample(line: &str) -> Sample {
        parse(line.as_bytes()).unwrap()
    }

    #[test]
    fn declared_fields_are_read_and_others_skipped() {
        let line = r#"{"other": [{"text": 1}], "text": "a\nb", "number": -3, "flag": true,
            "list": ["x", "y"], "inner": {"text": "c", "more": {"text": 2}}}"#;
        let expected = Sample {
            text: Field::Valid("a\nb".into()),
            number: Field::Valid(-3),
            flag: Field::Valid(true),
            list: Field::Valid(vec!["x".into(), "y".into()]),
            objects: Field::Missing,
            inner: Field::Valid(Inner {
                text: Field::Valid("c".into()),
            }),
        };
        assert_eq!(sample(line), expected);
        assert_eq!(sample("{}"), Sample::default());
    }

    #[test]
    fn a_wrong_type_is_neither_absent_nor_fatal() {
        let wrong = [
            "1",
            "-1",
            "1.5",
            "true",
            r#""s""#,
            "[1, [2]]",
            r#"{"a": {}}"#,
        ];
        for (field, fits) in [
            ("text", r#""s""#),
            ("number", "1"),
            ("flag", "true"),
            ("list", ""),
            ("inner", r#"{"a": {}}"#),
        ] {
            for value in wrong {
                if value == fits || (field == "number" && value == "-1") {
                    continue;
                }
                // The inner object shows that the rest of the line is still read.
                let after = if field == "inner" { "text" } else { "inner" };
                let read = sample(&format!(r#"{{"{field}": {value}, "{after}": null}}"#));
                let is_wrong = match field {
                    "text" => read.text == Field::WrongType,
                    "number" => read.number == Field::WrongType,
                    "flag" => read.flag == Field::WrongType,
                    "list" => read.list == Field::WrongType,
                    _ => read.inner == Field::WrongType,
                };
                assert!(is_wrong, "{field}: {value}");
                let null = match after {
                    "text" => read.text == Field::Null,
                    _ => read.inner == Field::Null,
                };
                assert!(null, "{field}: {value}");
            }
        }
        let too_big = sample(r#"{"number": 9223372036854775808}"#);
        assert_eq!(too_big.number, Field::WrongType);
        let mixed = sample(r#"{"list": ["x", 1, "y"], "flag": false}"#);
        assert_eq!(
            (mixed.list, mixed.flag),
            (Field::WrongType, Field::Valid(false))
        );
    }

    #[test]
    fn arrays_exceeding_element_cap_fail_the_line_as_unexpected_shape() {
        let exact = format!(
            r#"{{"objects":[{}],"flag":true}}"#,
            vec!["{}"; MAX_COLLECTION_ELEMENTS].join(",")
        );
        let ok = sample(&exact);
        assert_eq!(ok.flag, Field::Valid(true));
        assert_eq!(ok.objects.valid().unwrap().len(), MAX_COLLECTION_ELEMENTS);

        let over = format!(
            r#"{{"objects":[{}],"flag":true}}"#,
            vec!["{}"; MAX_COLLECTION_ELEMENTS + 1].join(",")
        );
        assert_eq!(
            parse::<Sample>(over.as_bytes()),
            Err(BadLine::UNEXPECTED_SHAPE)
        );

        // Even if the first element has the wrong type, exceeding the cap still fails the line.
        let mut wrong_then_over = String::from(r#"{"list":[1"#);
        for _ in 0..MAX_COLLECTION_ELEMENTS {
            wrong_then_over.push_str(r#","x""#);
        }
        wrong_then_over.push_str(r#"],"flag":true}"#);
        assert_eq!(
            parse::<Sample>(wrong_then_over.as_bytes()),
            Err(BadLine::UNEXPECTED_SHAPE)
        );

        // 16 MiB array of `{}` (~5.5 million elements) aborts at the cap without allocating tail.
        let count = (16 * 1024 * 1024 - 64) / 3;
        let mut huge = String::with_capacity(16 * 1024 * 1024);
        huge.push_str(r#"{"objects":["#);
        for i in 0..count {
            if i > 0 {
                huge.push(',');
            }
            huge.push_str("{}");
        }
        huge.push_str(r#"],"flag":true}"#);
        assert_eq!(
            parse::<Sample>(huge.as_bytes()),
            Err(BadLine::UNEXPECTED_SHAPE)
        );
    }

    #[test]
    fn short_and_bounded_byte_strings_reject_overlong_values() {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct WithShort {
            tag: Field<ShortString>,
            path: Field<PathString>,
            sid: Field<SessionIdString>,
            flag: Field<bool>,
        }
        impl Record for WithShort {}

        for ok in [
            "a".repeat(MAX_SHORT_FIELD_CHARS),
            "字".repeat(MAX_SHORT_FIELD_CHARS),
        ] {
            let line = format!(r#"{{"tag":"{ok}","flag":true}}"#);
            let parsed: WithShort = parse(line.as_bytes()).unwrap();
            assert_eq!(parsed.tag.as_str(), Some(ok.as_str()));
            assert_eq!(parsed.flag, Field::Valid(true));
        }
        for bad in [
            "a".repeat(MAX_SHORT_FIELD_CHARS + 1),
            "字".repeat(MAX_SHORT_FIELD_CHARS + 1),
        ] {
            let line = format!(r#"{{"tag":"{bad}","flag":true}}"#);
            let parsed: WithShort = parse(line.as_bytes()).unwrap();
            assert_eq!(parsed.tag, Field::WrongType);
            assert_eq!(parsed.flag, Field::Valid(true));
        }

        let ok_path = "p".repeat(MAX_ALIAS_PATH_BYTES);
        let bad_path = "p".repeat(MAX_ALIAS_PATH_BYTES + 1);
        let ok_sid = "s".repeat(MAX_NATIVE_SESSION_ID_LEN);
        let bad_sid = "s".repeat(MAX_NATIVE_SESSION_ID_LEN + 1);

        let parsed: WithShort =
            parse(format!(r#"{{"path":"{ok_path}","sid":"{ok_sid}","flag":true}}"#).as_bytes())
                .unwrap();
        assert_eq!(parsed.path.as_str(), Some(ok_path.as_str()));
        assert_eq!(parsed.sid.as_str(), Some(ok_sid.as_str()));

        let parsed: WithShort =
            parse(format!(r#"{{"path":"{bad_path}","sid":"{bad_sid}","flag":true}}"#).as_bytes())
                .unwrap();
        assert_eq!(parsed.path, Field::WrongType);
        assert_eq!(parsed.sid, Field::WrongType);
        assert_eq!(parsed.flag, Field::Valid(true));
    }

    #[test]
    fn record_maps_enforce_element_cap_while_skipped_fields_stay_unbounded() {
        let make_obj = |n: usize| -> String {
            let mut s = String::from("{");
            for i in 0..n {
                if i > 0 {
                    s.push(',');
                }
                let _ = fmt::Write::write_fmt(&mut s, format_args!(r#""k{i}":0"#));
            }
            s.push('}');
            s
        };

        // Top-level object: 10,000 keys accepted, 10,001 rejected as unexpected_shape.
        assert!(parse::<Sample>(make_obj(MAX_COLLECTION_ELEMENTS).as_bytes()).is_ok());
        assert_eq!(
            parse::<Sample>(make_obj(MAX_COLLECTION_ELEMENTS + 1).as_bytes()),
            Err(BadLine::UNEXPECTED_SHAPE)
        );

        // Nested Record object: 10,001 keys fails the entire line as unexpected_shape.
        let nested_over = format!(
            r#"{{"inner":{},"flag":true}}"#,
            make_obj(MAX_COLLECTION_ELEMENTS + 1)
        );
        assert_eq!(
            parse::<Sample>(nested_over.as_bytes()),
            Err(BadLine::UNEXPECTED_SHAPE)
        );

        // Completely skipped unknown field holding > 10,000 elements is unbounded.
        let skipped_big = format!(
            r#"{{"unknown_blob":{},"flag":true}}"#,
            make_obj(MAX_COLLECTION_ELEMENTS + 500)
        );
        let ok = sample(&skipped_big);
        assert_eq!(ok.flag, Field::Valid(true));
    }

    #[test]
    fn unusable_lines_say_why() {
        for (line, reason) in [
            (&b"\xff{}"[..], "invalid_utf8"),
            (br#"{"text": "#, "invalid_json"),
            (br#"{"text": 1, x}"#, "invalid_json"),
            (b"{} {}", "invalid_json"),
            (br#"{"text": "a", "text": "b"}"#, "unexpected_shape"),
            // Must not be taken for the fields in order.
            (br#"["a", 1, true]"#, "unexpected_shape"),
            (b"null", "unexpected_shape"),
        ] {
            let err = parse::<Sample>(line).unwrap_err();
            assert_eq!(err, BadLine(reason), "{}", line.escape_ascii());
        }
    }
}
