//! Jellyfin reads JSON numbers from strings, and Jellyfin Web sends some form inputs that way,
//! such as `"ProductionYear":"2024"` from the metadata editor or `"TunerCount":"0"` from the
//! tuner page.
use serde_json::{Number, Value};

/// `value` as a JSON number when it is a string holding one, otherwise unchanged.
pub fn number(value: Value) -> Value {
    match value {
        Value::String(text) => match serde_json::from_str::<Number>(text.trim()) {
            Ok(number) => Value::Number(number),
            Err(_) => Value::String(text),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::number;
    use serde_json::json;

    #[test]
    fn numeric_strings_become_numbers() {
        assert_eq!(number(json!("2024")), json!(2024));
        assert_eq!(number(json!(" 7.5 ")), json!(7.5));
        assert_eq!(number(json!(3)), json!(3));
        assert_eq!(number(json!("")), json!(""));
        assert_eq!(number(json!("abc")), json!("abc"));
    }
}
