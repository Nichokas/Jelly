//! JSON values for assertions. Indexing a missing key panics, so a typo or a dropped field
//! fails the test instead of comparing equal to null.

use std::fmt;
use std::ops::Index;

use indexmap::IndexMap;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, Serializer};
use serde_json::Number;

pub type Map = IndexMap<String, Json>;

/// A JSON value that keeps object keys in the order they arrived.
#[derive(Clone, Default)]
pub enum Json {
    #[default]
    Null,
    Bool(bool),
    Num(Number),
    Str(String),
    Arr(Vec<Json>),
    Obj(Map),
}

/// `json!({...})`, as in serde_json, giving a [`Json`]. Any `Json` can be interpolated.
#[macro_export]
macro_rules! json {
    ($($tokens:tt)+) => { $crate::harness::Json::from(::serde_json::json!($($tokens)+)) };
}

impl Json {
    pub fn parse(bytes: &[u8]) -> serde_json::Result<Json> {
        serde_json::from_slice(bytes)
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(map) => map.get(key),
            _ => None,
        }
    }

    #[track_caller]
    pub fn has(&self, key: &str) -> bool {
        self.obj().contains_key(key)
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }

    /// Python truthiness: null, false, 0, "" and empty containers are false.
    pub fn truthy(&self) -> bool {
        match self {
            Json::Null => false,
            Json::Bool(value) => *value,
            Json::Num(value) => value.as_f64() != Some(0.0),
            Json::Str(value) => !value.is_empty(),
            Json::Arr(value) => !value.is_empty(),
            Json::Obj(value) => !value.is_empty(),
        }
    }

    #[track_caller]
    pub fn str(&self) -> &str {
        match self {
            Json::Str(value) => value,
            other => panic!("expected a string, got {other}"),
        }
    }

    #[track_caller]
    pub fn int(&self) -> i64 {
        match self {
            Json::Num(value) if value.is_i64() || value.is_u64() => value.as_i64().expect("fits i64"),
            other => panic!("expected an integer, got {other}"),
        }
    }

    #[track_caller]
    pub fn float(&self) -> f64 {
        match self {
            Json::Num(value) => value.as_f64().expect("finite"),
            other => panic!("expected a number, got {other}"),
        }
    }

    #[track_caller]
    pub fn bool(&self) -> bool {
        match self {
            Json::Bool(value) => *value,
            other => panic!("expected a boolean, got {other}"),
        }
    }

    #[track_caller]
    pub fn arr(&self) -> &Vec<Json> {
        match self {
            Json::Arr(value) => value,
            other => panic!("expected an array, got {other}"),
        }
    }

    #[track_caller]
    pub fn obj(&self) -> &Map {
        match self {
            Json::Obj(value) => value,
            other => panic!("expected an object, got {other}"),
        }
    }

    #[track_caller]
    pub fn len(&self) -> usize {
        match self {
            Json::Str(value) => value.chars().count(),
            Json::Arr(value) => value.len(),
            Json::Obj(value) => value.len(),
            other => panic!("{other} has no length"),
        }
    }

    #[track_caller]
    pub fn iter(&self) -> std::slice::Iter<'_, Json> {
        self.arr().iter()
    }

    /// The array under `Items`, which most list endpoints return.
    #[track_caller]
    pub fn items(&self) -> &Vec<Json> {
        self["Items"].arr()
    }

    /// The only element of an array.
    #[track_caller]
    pub fn only(&self) -> &Json {
        match self.arr().as_slice() {
            [one] => one,
            _ => panic!("expected exactly one element, got {self}"),
        }
    }

    /// `[row[key] for row in self]`, for an array of objects.
    #[track_caller]
    pub fn col(&self, key: &str) -> Vec<Json> {
        self.iter().map(|row| row[key].clone()).collect()
    }

    /// Like [`Json::col`], but with one array of values per row.
    #[track_caller]
    pub fn cols(&self, keys: &[&str]) -> Vec<Json> {
        let values = |row: &Json| keys.iter().map(|key| row[*key].clone()).collect();
        self.iter().map(|row| Json::Arr(values(row))).collect()
    }

    /// The first object in an array whose `key` equals `value`. Every object before it must have the key.
    #[track_caller]
    pub fn find<T>(&self, key: &str, value: T) -> &Json
    where
        Json: PartialEq<T>,
    {
        let found = self.iter().find(|row| row[key] == value);
        found.unwrap_or_else(|| panic!("no element with that {key} in {self}"))
    }

    /// The only object in an array whose `key` equals `value`. Every object must have the key.
    #[track_caller]
    pub fn sole<T>(&self, key: &str, value: T) -> &Json
    where
        Json: PartialEq<T>,
    {
        let mut found = self.iter().filter(|row| row[key] == value);
        match (found.next(), found.next()) {
            (Some(row), None) => row,
            _ => panic!("expected exactly one element with that {key} in {self}"),
        }
    }

    /// A copy of an object with one key set.
    #[track_caller]
    pub fn with(&self, key: &str, value: impl Into<Json>) -> Json {
        let mut map = self.obj().clone();
        map.insert(key.into(), value.into());
        Json::Obj(map)
    }

    /// A copy of an object with every key of `changes` set.
    #[track_caller]
    pub fn merged(&self, changes: impl Into<Json>) -> Json {
        let mut map = self.obj().clone();
        map.extend(changes.into().obj().clone());
        Json::Obj(map)
    }

    /// A copy of an object without one key.
    #[track_caller]
    pub fn without(&self, key: &str) -> Json {
        let mut map = self.obj().clone();
        map.shift_remove(key);
        Json::Obj(map)
    }

    /// A copy of an object with only these keys, all of which must exist.
    #[track_caller]
    pub fn pick(&self, keys: &[&str]) -> Json {
        Json::Obj(keys.iter().map(|key| (key.to_string(), self[*key].clone())).collect())
    }

    /// Sets a key in place.
    #[track_caller]
    pub fn set(&mut self, key: &str, value: impl Into<Json>) {
        self.obj_mut().insert(key.into(), value.into());
    }

    #[track_caller]
    pub fn obj_mut(&mut self) -> &mut Map {
        match self {
            Json::Obj(map) => map,
            other => panic!("expected an object, got {other}"),
        }
    }

    #[track_caller]
    pub fn arr_mut(&mut self) -> &mut Vec<Json> {
        match self {
            Json::Arr(values) => values,
            other => panic!("expected an array, got {other}"),
        }
    }

    pub fn pretty(&self) -> String {
        serde_json::to_string_pretty(self).expect("JSON serializes")
    }

    /// The name that error messages use for this value's type.
    pub fn kind(&self) -> &'static str {
        match self {
            Json::Null => "null",
            Json::Bool(_) => "boolean",
            Json::Num(value) if value.is_f64() => "number",
            Json::Num(_) => "integer",
            Json::Str(_) => "string",
            Json::Arr(_) => "array",
            Json::Obj(_) => "object",
        }
    }
}

impl Index<&str> for Json {
    type Output = Json;

    #[track_caller]
    fn index(&self, key: &str) -> &Json {
        self.obj().get(key).unwrap_or_else(|| panic!("no key {key:?} in {self}"))
    }
}

impl Index<&String> for Json {
    type Output = Json;

    #[track_caller]
    fn index(&self, key: &String) -> &Json {
        &self[key.as_str()]
    }
}

impl Index<usize> for Json {
    type Output = Json;

    #[track_caller]
    fn index(&self, index: usize) -> &Json {
        self.arr().get(index).unwrap_or_else(|| panic!("no element {index} in {self}"))
    }
}

impl<'a> IntoIterator for &'a Json {
    type Item = &'a Json;
    type IntoIter = std::slice::Iter<'a, Json>;

    #[track_caller]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl fmt::Display for Json {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&serde_json::to_string(self).map_err(|_| fmt::Error)?)
    }
}

impl fmt::Debug for Json {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, out)
    }
}

/// Numbers compare by value, so 1 equals 1.0. Object key order does not matter.
impl PartialEq for Json {
    fn eq(&self, other: &Json) -> bool {
        match (self, other) {
            (Json::Null, Json::Null) => true,
            (Json::Bool(a), Json::Bool(b)) => a == b,
            (Json::Num(a), Json::Num(b)) => a == b || (a.is_f64() || b.is_f64()) && a.as_f64() == b.as_f64(),
            (Json::Str(a), Json::Str(b)) => a == b,
            (Json::Arr(a), Json::Arr(b)) => a == b,
            (Json::Obj(a), Json::Obj(b)) => a == b,
            _ => false,
        }
    }
}

impl PartialEq<str> for Json {
    fn eq(&self, other: &str) -> bool {
        matches!(self, Json::Str(value) if value == other)
    }
}

impl PartialEq<&str> for Json {
    fn eq(&self, other: &&str) -> bool {
        self == *other
    }
}

impl PartialEq<String> for Json {
    fn eq(&self, other: &String) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<&String> for Json {
    fn eq(&self, other: &&String) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<bool> for Json {
    fn eq(&self, other: &bool) -> bool {
        matches!(self, Json::Bool(value) if value == other)
    }
}

impl PartialEq<&Json> for Json {
    fn eq(&self, other: &&Json) -> bool {
        self == *other
    }
}

impl PartialEq<Json> for &Json {
    fn eq(&self, other: &Json) -> bool {
        *self == other
    }
}

macro_rules! numbers {
    ($($kind:ty),*) => {$(
        impl PartialEq<$kind> for Json {
            #[allow(clippy::cmp_owned)] // Comparing with the number itself would recurse.
            fn eq(&self, other: &$kind) -> bool {
                *self == Json::from(*other)
            }
        }
        impl From<$kind> for Json {
            fn from(value: $kind) -> Json {
                Json::from(serde_json::Value::from(value))
            }
        }
    )*};
}
numbers!(i32, i64, u16, u32, u64, usize, f64);

impl<T> PartialEq<[T]> for Json
where
    Json: PartialEq<T>,
{
    fn eq(&self, other: &[T]) -> bool {
        matches!(self, Json::Arr(values) if values.len() == other.len()
            && values.iter().zip(other).all(|(a, b)| a == b))
    }
}

impl<T> PartialEq<Vec<T>> for Json
where
    Json: PartialEq<T>,
{
    fn eq(&self, other: &Vec<T>) -> bool {
        <Json as PartialEq<[T]>>::eq(self, other)
    }
}

impl<T, const N: usize> PartialEq<[T; N]> for Json
where
    Json: PartialEq<T>,
{
    fn eq(&self, other: &[T; N]) -> bool {
        <Json as PartialEq<[T]>>::eq(self, other)
    }
}

impl From<serde_json::Value> for Json {
    fn from(value: serde_json::Value) -> Json {
        use serde_json::Value;
        match value {
            Value::Null => Json::Null,
            Value::Bool(value) => Json::Bool(value),
            Value::Number(value) => Json::Num(value),
            Value::String(value) => Json::Str(value),
            Value::Array(values) => Json::Arr(values.into_iter().map(Json::from).collect()),
            Value::Object(map) => Json::Obj(map.into_iter().map(|(key, value)| (key, value.into())).collect()),
        }
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Json {
        Json::Str(value.into())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Json {
        Json::Str(value)
    }
}

impl From<&String> for Json {
    fn from(value: &String) -> Json {
        Json::Str(value.clone())
    }
}

impl From<bool> for Json {
    fn from(value: bool) -> Json {
        Json::Bool(value)
    }
}

impl From<&Json> for Json {
    fn from(value: &Json) -> Json {
        value.clone()
    }
}

impl<T: Into<Json>> From<Vec<T>> for Json {
    fn from(values: Vec<T>) -> Json {
        Json::Arr(values.into_iter().map(Into::into).collect())
    }
}

impl<T: Into<Json>, const N: usize> From<[T; N]> for Json {
    fn from(values: [T; N]) -> Json {
        Json::Arr(values.into_iter().map(Into::into).collect())
    }
}

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(value: Option<T>) -> Json {
        value.map_or(Json::Null, Into::into)
    }
}

impl Serialize for Json {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Json::Null => serializer.serialize_unit(),
            Json::Bool(value) => serializer.serialize_bool(*value),
            Json::Num(value) => value.serialize(serializer),
            Json::Str(value) => serializer.serialize_str(value),
            Json::Arr(values) => values.serialize(serializer),
            Json::Obj(map) => map.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Json, D::Error> {
        struct Values;

        impl<'de> Visitor<'de> for Values {
            type Value = Json;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a JSON value")
            }
            fn visit_unit<E>(self) -> Result<Json, E> {
                Ok(Json::Null)
            }
            fn visit_bool<E>(self, value: bool) -> Result<Json, E> {
                Ok(Json::Bool(value))
            }
            fn visit_i64<E>(self, value: i64) -> Result<Json, E> {
                Ok(Json::Num(value.into()))
            }
            fn visit_u64<E>(self, value: u64) -> Result<Json, E> {
                Ok(Json::Num(value.into()))
            }
            fn visit_f64<E>(self, value: f64) -> Result<Json, E> {
                Ok(Number::from_f64(value).map_or(Json::Null, Json::Num))
            }
            fn visit_str<E>(self, value: &str) -> Result<Json, E> {
                Ok(Json::Str(value.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element()? {
                    values.push(value);
                }
                Ok(Json::Arr(values))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Json, A::Error> {
                let mut map = Map::new();
                while let Some((key, value)) = access.next_entry()? {
                    map.insert(key, value);
                }
                Ok(Json::Obj(map))
            }
        }

        deserializer.deserialize_any(Values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_keys_panic_and_numbers_compare_by_value() {
        let value = json!({"a": 1, "b": [1.0, "x"], "c": null});
        assert!(std::panic::catch_unwind(|| value["z"].is_null()).is_err());
        assert!(value["a"] == 1.0 && value["b"][0] == 1 && value["b"][1] == "x" && value["c"].is_null());
        assert!(value["a"] != true && value["c"] != 0 && value["b"] != ["x"]);
    }

    #[test]
    fn parsed_objects_keep_their_order() {
        let value = Json::parse(br#"{"z": 1, "a": {"y": 1, "b": 2}}"#).unwrap();
        assert_eq!(value.to_string(), r#"{"z":1,"a":{"y":1,"b":2}}"#);
        assert_eq!(value, json!({"a": {"b": 2, "y": 1}, "z": 1}));
    }
}
