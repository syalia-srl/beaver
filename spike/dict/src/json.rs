use serde::de::{self, Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::fmt;

/// Parse a complete JSON string into a value, preserving object keys and number precision.
pub fn parse_json(input: &str) -> serde_json::Result<Value> {
    serde_json::from_str::<JsonValue>(input).map(|value| value.0)
}

/// Parse a complete UTF-8 JSON byte slice with the same semantics as [parse_json].
pub fn parse_json_slice(input: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice::<JsonValue>(input).map(|value| value.0)
}

/// Serde field hook for a Value nested in a typed JSON payload.
///
/// Use with serde_json's text or Value deserializer.
pub fn deserialize_json_value<'de, D: Deserializer<'de>>(de: D) -> Result<Value, D::Error> {
    de.deserialize_any(JsonVisitor::<false>)
}

pub(crate) struct JsonValue(pub Value);

impl<'de> Deserialize<'de> for JsonValue {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        deserialize_json_value(de).map(Self)
    }
}

pub(crate) type JsonBatch = Vec<(String, JsonValue, Option<f64>)>;

pub(crate) fn batch_entries(batch: JsonBatch) -> Vec<crate::SetEntry> {
    batch
        .into_iter()
        .map(|(key, value, ttl)| (key, value.0, ttl))
        .collect()
}

/// Parse list JSON without discarding duplicate object properties.
pub fn parse_list_json(input: &str) -> serde_json::Result<Value> {
    serde_json::from_str::<ListJsonValue>(input).map(|value| value.0)
}

pub(crate) struct ListJsonValue(pub Value);

impl<'de> Deserialize<'de> for ListJsonValue {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let value = de.deserialize_any(JsonVisitor::<true>)?;
        validate_list_depth(&value).map_err(de::Error::custom)?;
        Ok(Self(value))
    }
}

// The JSON dump encloses each item in an object and an array. Leave those
// two levels available under serde_json's default 127-container limit.
pub(crate) fn validate_list_depth(value: &Value) -> Result<(), &'static str> {
    fn check(value: &Value, remaining: usize) -> Result<(), &'static str> {
        let children: &mut dyn Iterator<Item = &Value> = match value {
            Value::Array(items) => &mut items.iter(),
            Value::Object(fields) => &mut fields.values(),
            _ => return Ok(()),
        };
        let remaining = remaining
            .checked_sub(1)
            .ok_or("list JSON nesting limit exceeded")?;
        for child in children {
            check(child, remaining)?;
        }
        Ok(())
    }
    check(value, 125)
}

struct JsonVisitor<const REJECT_DUPLICATES: bool>;

impl<const REJECT_DUPLICATES: bool> JsonVisitor<REJECT_DUPLICATES> {
    fn nested<'de, D: Deserializer<'de>>(de: D) -> Result<Value, D::Error> {
        de.deserialize_any(Self)
    }
}

#[derive(serde::Deserialize)]
#[serde(transparent)]
struct NestedJson<const REJECT_DUPLICATES: bool>(
    #[serde(deserialize_with = "JsonVisitor::<REJECT_DUPLICATES>::nested")] Value,
);

impl<'de, const REJECT_DUPLICATES: bool> Visitor<'de> for JsonVisitor<REJECT_DUPLICATES> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_i128<E: de::Error>(self, value: i128) -> Result<Value, E> {
        Ok(Value::Number(
            Number::from_i128(value).ok_or_else(|| E::custom("invalid integer"))?,
        ))
    }

    fn visit_u128<E: de::Error>(self, value: u128) -> Result<Value, E> {
        Ok(Value::Number(
            Number::from_u128(value).ok_or_else(|| E::custom("invalid integer"))?,
        ))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Ok(Value::Number(
            Number::from_f64(value).ok_or_else(|| E::custom("invalid float"))?,
        ))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(NestedJson::<REJECT_DUPLICATES>(value)) = seq.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some(key) = map.next_key_seed(JsonKey)? {
            match key {
                Some(key) => {
                    let NestedJson::<REJECT_DUPLICATES>(value) = map.next_value()?;
                    if values.insert(key, value).is_some() && REJECT_DUPLICATES {
                        return Err(de::Error::custom("duplicate JSON object property"));
                    }
                }
                None => {
                    let text = map.next_value::<String>()?;
                    return text
                        .parse::<Number>()
                        .map(Value::Number)
                        .map_err(de::Error::custom);
                }
            }
        }
        Ok(Value::Object(values))
    }
}

struct JsonKey;

impl<'de> DeserializeSeed<'de> for JsonKey {
    type Value = Option<String>;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        // serde_json's object key deserializers preserve the newtype callback.
        // Its synthetic arbitrary-precision number key forwards to deserialize_any.
        // This distinguishes the two even when an actual key has the same bytes.
        de.deserialize_newtype_struct("BeaverJsonKey", self)
    }
}

impl<'de> Visitor<'de> for JsonKey {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key or serde_json number marker")
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        String::deserialize(de).map(Some)
    }

    fn visit_str<E: de::Error>(self, key: &str) -> Result<Self::Value, E> {
        if key == "$serde_json::private::Number" {
            Ok(None)
        } else {
            Err(E::custom("unexpected serde_json number marker"))
        }
    }
}
