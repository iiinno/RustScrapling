//! Typed readers for the JSON arguments the tool handlers receive.

use serde_json::{Map, Value};

use super::BackendError;

pub(super) fn required<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a str, BackendError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BackendError::new("invalid_arguments", format!("Missing '{key}'")))
}
pub(super) fn opt_str<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, BackendError> {
    match args.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v.as_str().map(Some).ok_or_else(|| {
            BackendError::new("invalid_arguments", format!("'{key}' must be string"))
        }),
    }
}
pub(super) fn opt_bool(
    args: &Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, BackendError> {
    args.get(key).map_or(Ok(default), |v| {
        v.as_bool().ok_or_else(|| {
            BackendError::new("invalid_arguments", format!("'{key}' must be boolean"))
        })
    })
}

/// Network cursors and request IDs are integers, never floating-point values.
/// Keep them within the exact JSON integer range of common MCP clients.
pub(super) fn network_integer(
    args: &Map<String, Value>,
    key: &str,
    default: Option<u64>,
    min: u64,
    max: u64,
) -> Result<u64, BackendError> {
    let number = match args.get(key) {
        Some(value) => value.as_u64(),
        None => default,
    };
    number
        .filter(|number| (min..=max).contains(number))
        .ok_or_else(|| {
            BackendError::new(
                "invalid_arguments",
                format!("'{key}' must be an integer between {min} and {max}"),
            )
        })
}

pub(super) fn number(
    args: &Map<String, Value>,
    key: &str,
    default: f64,
) -> Result<f64, BackendError> {
    let n = args
        .get(key)
        .map_or(default, |v| v.as_f64().unwrap_or(f64::NAN));
    if !n.is_finite() || n < 0.0 {
        return Err(BackendError::new(
            "invalid_arguments",
            format!("'{key}' must be a nonnegative finite number"),
        ));
    }
    Ok(n)
}
pub(super) fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}
