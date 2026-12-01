//! Upstream `BrowserAction` JSON to the browser engine's action type.

use rustscrapling_browser::{BrowserAction, ElementState, LoadState, MouseButton, PointerTarget};
use serde_json::Value;

use super::BackendError;

/// Convert one upstream `BrowserAction` JSON object (already validated
/// against the pinned schema) into the browser engine's action type, with
/// the same cross-field checks and messages as upstream `_validate_actions`.
pub(super) fn parse_action(index: usize, raw: &Value) -> Result<BrowserAction, BackendError> {
    let invalid = |message: String| BackendError::new("invalid_arguments", message);
    let action = raw
        .as_object()
        .ok_or_else(|| invalid(format!("Action {index} must be an object.")))?;
    let kind = action
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("Action {index} has no valid type.")))?;
    let field = |key: &str| action.get(key).filter(|value| !value.is_null());
    let float = |key: &str, default: f64, min: Option<f64>| -> Result<f64, BackendError> {
        let value = match field(key) {
            None => default,
            Some(value) => value.as_f64().ok_or_else(|| {
                invalid(format!(
                    "Action {index} ({kind}): '{key}' must be a finite number."
                ))
            })?,
        };
        if !value.is_finite() || min.is_some_and(|min| value < min) {
            return Err(invalid(format!(
                "Action {index} ({kind}): '{key}' is out of range."
            )));
        }
        Ok(value)
    };
    let positive = |key: &str| -> Result<u32, BackendError> {
        match field(key) {
            None => Ok(1),
            Some(value) => value
                .as_u64()
                .filter(|count| (1..=u64::from(u32::MAX)).contains(count))
                .map(|count| count as u32)
                .ok_or_else(|| {
                    invalid(format!(
                        "Action {index} ({kind}): '{key}' must be a positive integer."
                    ))
                }),
        }
    };
    let target = field("target").and_then(Value::as_str).map(str::to_owned);
    let timeout_ms = float("timeout", 30_000.0, Some(0.0))?;
    let needs_target = || {
        target
            .clone()
            .ok_or_else(|| invalid(format!("Action {index} ({kind}) needs 'target'.")))
    };
    let pointer = || -> Result<PointerTarget, BackendError> {
        let x = field("x");
        let y = field("y");
        if target.is_none() == x.is_none() || x.is_none() != y.is_none() {
            return Err(invalid(format!(
                "Action {index} ({kind}) needs 'target' or both 'x' and 'y', not both."
            )));
        }
        Ok(match &target {
            Some(selector) => PointerTarget::Selector(selector.clone()),
            None => PointerTarget::Point {
                x: float("x", 0.0, None)?,
                y: float("y", 0.0, None)?,
            },
        })
    };
    let state = |key: &str| field(key).and_then(Value::as_str);
    Ok(match kind {
        "move" => BrowserAction::Move {
            target: pointer()?,
            timeout_ms,
            steps: positive("steps")?,
        },
        "click" => BrowserAction::Click {
            target: pointer()?,
            timeout_ms,
            button: match state("button").unwrap_or("left") {
                "left" => MouseButton::Left,
                "right" => MouseButton::Right,
                "middle" => MouseButton::Middle,
                other => return Err(invalid(format!("Action {index} (click): unknown button '{other}'."))),
            },
            click_count: positive("click_count")?,
            delay_ms: float("delay", 0.0, Some(0.0))?,
        },
        "wheel" => BrowserAction::Wheel {
            delta_x: float("delta_x", 0.0, None)?,
            delta_y: float("delta_y", 0.0, None)?,
        },
        "textbox" => BrowserAction::Textbox {
            target: needs_target()?,
            value: field("value")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("Action {index} (textbox): 'value' must be a string.")))?
                .to_owned(),
            clear: match field("clear") {
                None => true,
                Some(value) => value.as_bool().ok_or_else(|| {
                    invalid(format!("Action {index} (textbox): 'clear' must be boolean."))
                })?,
            },
            timeout_ms,
        },
        "checkbox" => BrowserAction::Checkbox {
            target: needs_target()?,
            checked: field("value").and_then(Value::as_bool).ok_or_else(|| {
                invalid(format!("Action {index} (checkbox): 'value' must be boolean."))
            })?,
            timeout_ms,
        },
        "radio" => {
            if field("value") != Some(&Value::Bool(true)) {
                return Err(invalid(format!("Action {index} (radio): 'value' must be true.")));
            }
            BrowserAction::Radio {
                target: needs_target()?,
                timeout_ms,
            }
        }
        "combobox" => BrowserAction::Combobox {
            target: needs_target()?,
            labels: match field("value") {
                Some(Value::String(label)) => vec![label.clone()],
                Some(Value::Array(labels)) => labels
                    .iter()
                    .map(|label| label.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        invalid(format!("Action {index} (combobox): labels must be strings."))
                    })?,
                _ => {
                    return Err(invalid(format!(
                        "Action {index} (combobox): 'value' must be a label or a list of labels."
                    )))
                }
            },
            timeout_ms,
        },
        "press_key" => BrowserAction::PressKey {
            key: field("key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .ok_or_else(|| invalid(format!("Action {index} (press_key): 'key' is required.")))?
                .to_owned(),
        },
        "dialog" => BrowserAction::Dialog {
            accept: field("accept").and_then(Value::as_bool).ok_or_else(|| {
                invalid(format!("Action {index} (dialog): 'accept' must be boolean."))
            })?,
            prompt_text: field("prompt_text").and_then(Value::as_str).map(str::to_owned),
        },
        "wait_time" => BrowserAction::WaitTime {
            milliseconds: match field("milliseconds") {
                Some(_) => float("milliseconds", 0.0, Some(0.0))?,
                None => {
                    return Err(invalid(format!(
                        "Action {index} (wait_time): 'milliseconds' is required."
                    )))
                }
            },
        },
        "wait_element" => BrowserAction::WaitElement {
            target: needs_target()?,
            state: match state("state").unwrap_or("visible") {
                "attached" => ElementState::Attached,
                "detached" => ElementState::Detached,
                "visible" => ElementState::Visible,
                "hidden" => ElementState::Hidden,
                other => return Err(invalid(format!("Action {index} (wait_element): unknown state '{other}'."))),
            },
            timeout_ms,
        },
        "wait_load" => BrowserAction::WaitLoad {
            state: match state("state") {
                Some("domcontentloaded") => LoadState::DomContentLoaded,
                Some("load") => LoadState::Load,
                Some("networkidle") => LoadState::NetworkIdle,
                _ => {
                    return Err(invalid(format!(
                        "Action {index} (wait_load): 'state' must be domcontentloaded, load or networkidle."
                    )))
                }
            },
            timeout_ms,
        },
        other => return Err(invalid(format!("Action {index} has unknown type '{other}'."))),
    })
}
