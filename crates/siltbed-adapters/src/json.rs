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

use crate::reader::BadLine;

/// Parse a line that must be a JSON object.
pub(crate) fn parse<T: Record>(line: &[u8]) -> Result<T, BadLine> {
    let line = std::str::from_utf8(line).map_err(|_| BadLine("invalid_utf8"))?;
    match serde_json::from_str::<Field<T>>(line) {
        Ok(record) => record.required(),
        // Such as a field that occurs twice.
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
        T::deserialize(MapAccessDeserializer::new(map)).map(Some)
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

/// Every element must have the expected type.
impl<T: FromJson> FromJson for Vec<T> {
    fn from_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Option<Self>, A::Error> {
        let mut items = Some(Self::new());
        while let Some(item) = seq.next_element::<Field<T>>()? {
            match (item, &mut items) {
                (Field::Valid(item), Some(items)) => items.push(item),
                _ => items = None,
            }
        }
        Ok(items)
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
