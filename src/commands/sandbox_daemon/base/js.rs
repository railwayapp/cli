//! JavaScript's coercions of a JSON value, where a request's or a document's meaning depends on them: whether a field
//! counts as set (`truthy`) and what number it says (`number`).

use serde_json::Value;

/// Whether `value` counts as set: absent, `null`, `false`, `0`, `NaN` and `""` do not; anything else does.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// The number `value` says, as JavaScript's `Number(value)`: absent is NaN, `null` is 0, a boolean is 0 or 1, a
/// string is read by [`number_text`], an array or object is NaN.
pub fn number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => number_text(s),
        Some(Value::Array(_)) | Some(Value::Object(_)) => f64::NAN,
    }
}

/// The number a text says: blank (or only spaces) is 0, a decimal number is itself, anything else is NaN.
pub fn number_text(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        0.0
    } else {
        trimmed.parse().unwrap_or(f64::NAN)
    }
}

/// JavaScript's `String(value)`; `None` is `undefined`.
pub fn string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e21 => number_string(f),
            _ => n.to_string(),
        },
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                if v.is_null() {
                    String::new()
                } else {
                    string(Some(v))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

/// A number as JavaScript prints it where the engine says one: a whole number below 1e21 as plain digits (`30`, not
/// `30.0`), `NaN` and `Infinity` by name, anything else as Rust prints it.
pub fn number_string(n: f64) -> String {
    if n.is_nan() {
        "NaN".to_string()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
    } else if n == 0.0 {
        // `-0` too.
        "0".to_string()
    } else if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        format!("{n}")
    }
}

/// `text.slice(0, units)` in UTF-16 code units, never splitting a character.
pub fn slice16(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used > units {
            return text.get(..at).unwrap_or(text);
        }
    }
    text
}

/// `text.length`: its UTF-16 code units.
pub fn len16(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn truthy_is_javascripts() {
        let set = [
            json!(true),
            json!(1),
            json!(-0.5),
            json!("0"),
            json!([]),
            json!({}),
        ];
        let unset = [json!(null), json!(false), json!(0), json!(0.0), json!("")];
        assert!(set.iter().all(|v| truthy(Some(v))));
        assert!(!unset.iter().any(|v| truthy(Some(v))));
        assert!(!truthy(None));
    }

    #[test]
    fn number_is_javascripts() {
        assert!(number(None).is_nan());
        assert_eq!(number(Some(&json!(null))), 0.0);
        assert_eq!(number(Some(&json!(true))), 1.0);
        assert_eq!(number(Some(&json!(" 42 "))), 42.0);
        assert_eq!(number(Some(&json!("   "))), 0.0);
        assert_eq!(number(Some(&json!(2.5))), 2.5);
        assert!(number(Some(&json!("4x"))).is_nan());
        assert!(number(Some(&json!([1]))).is_nan());
        assert_eq!(number_text("-1e3"), -1000.0);
    }
}
