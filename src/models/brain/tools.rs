//! Only complete function calls become control updates. No partial text or
//! provider-supplied sequence number can execute a desktop action.
use std::{sync::LazyLock, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{BrainEvent, Ctx, ModelError};
use crate::{
    control::{Action, ActionBlock, ControlError, ControlValidation, Envelope, Update},
    desktop::{MouseButton, NormPoint, Rect},
    models::Target,
    overlay::OverlayShape,
};

pub(in crate::models) fn finish(
    args: Value,
    standalone: bool,
) -> Result<crate::control::TaskFinish, ModelError> {
    if !standalone {
        return Err(invalid(
            "finish requires a standalone call in a tool-enabled Run task",
        ));
    }
    if !args.is_object() {
        return Err(invalid("finish requires an object"));
    }
    serde_json::from_value(args).map_err(|_| invalid("Invalid finish status or summary"))
}

fn declarations(motor: super::MotorMode) -> Vec<Value> {
    profiled(motor, super::ToolProfile::Full, true)
}

pub(super) fn profiled(
    motor: super::MotorMode,
    profile: super::ToolProfile,
    hold: bool,
) -> Vec<Value> {
    let compact = profile == super::ToolProfile::Compact && motor != super::MotorMode::Unspecified;
    let coordinate = json!({"type":"number", "minimum":0, "maximum":1});
    let point = json!({
        "type":"object",
        "description":"Fraction of the screen from top left (0,0) to bottom right (1,1). Use [0,1] on each axis, never pixels or [0,1000].",
        "properties":{"x":coordinate,"y":coordinate},"required":["x","y"]
    });
    let string = json!({"type":"string"});
    let finish_summary = json!({"type":"string","description":"Optional short summary to finish immediately if this single action completes the task."});
    let guidance = match motor {
        super::MotorMode::Grounded => {
            r#"Provide an object with a short query naming only the visible control label (2-4 words, e.g. Issues tab, without surrounding landmarks). A grounding model locates the target. Use query only, never coordinates."#
        }
        super::MotorMode::Direct => {
            r#"Use {"point":{"x":0.75,"y":0.2}} with normalized screen coordinates for a clearly visible target. Text grounding is unavailable."#
        }
        super::MotorMode::Unspecified => {
            r#"Choose exactly one. Prefer {"point":{"x":0.75,"y":0.2}} for visible controls. Use {"query":"button label"} only with a grounding model."#
        }
    };
    let target = if compact && motor == super::MotorMode::Direct {
        json!({"type":"array","description":"[x,y] screen fraction from top left in [0,1] (never pixels or [0,1000])","items":coordinate,"minItems":2,"maxItems":2})
    } else if motor == super::MotorMode::Direct {
        json!({
            "type":"object",
            "description":format!("{guidance} If the requested control is absent, obscured or ambiguous, explain that without acting. Never guess its position."),
            "properties":{"point":point},
            "required":["point"]
        })
    } else if motor == super::MotorMode::Grounded {
        json!({
            "type":"object",
            "description":format!("{guidance} If the requested control is absent, obscured or ambiguous, explain that without acting. Never guess its position."),
            "properties":{"query":string}, "required":["query"], "additionalProperties":false
        })
    } else {
        json!({
            "type":"object",
            "description":format!("{guidance} If the requested control is absent, obscured or ambiguous, explain that without acting. Never guess its position."),
            "properties":{"query":string,"point":point}
        })
    };
    let signed = json!({"type":"integer","minimum":i32::MIN,"maximum":i32::MAX});
    let size = json!({"type":"integer","minimum":1,"maximum":u32::MAX});
    let rect = json!({
        "type":"object",
        "properties":{
            "x":signed, "y":signed, "width":size, "height":size
        },
        "required":["x","y","width","height"]
    });
    let function = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"name":name,"description":description,"parameters":{
            "type":"object","properties":properties,"required":required
        }})
    };
    let drawing = |description: &str| {
        format!(
            "{description} Use at most one drawing tool call per turn. Use annotate for up to 16 shapes in one update."
        )
    };
    let mut tools = vec![
        json!({"name":crate::models::FINISH_TOOL_NAME,
            "description":"End the task with a short summary. Call alone after checking the result or when blocked.",
            "parameters":serde_json::from_str::<Value>(crate::models::FINISH_TOOL_SCHEMA).expect("finish schema")}),
        json!({"name":"save_screenshot","description":"Save one local screenshot on the operator's request.",
            "parameters":{"type":"object","properties":{},"required":[],"additionalProperties":false}}),
        function(
            "move",
            "Hover the pointer without clicking. Do not call move before click, drag, or scroll.",
            json!({"target":target}),
            &["target"],
        ),
        function(
            "click",
            "Move to the target and click once with the left button by default. Check the updated screenshot before repeating a click.",
            json!({"target":target,
            "button":{"type":"string","enum":["left","middle","right"]},"count":{"type":"integer","minimum":1,"maximum":u8::MAX},
            "finish_summary":finish_summary}),
            &["target"],
        ),
        function(
            "drag",
            "Drag from one target to another. After acting, inspect the updated screenshot before repeating.",
            json!({"from":target,"to":target}),
            &["from", "to"],
        ),
        function(
            "draw",
            "Draw 1 to 32 smooth polylines on a canvas/whiteboard in one turn. Points are normalized [x,y] in [0,1]; closed loops auto-smooth.",
            json!({"strokes":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"array","minItems":2,"maxItems":128,"items":{"type":"array","items":coordinate,"minItems":2,"maxItems":2}}},"finish_summary":finish_summary}),
            &["strokes"],
        ),
        function(
            "scroll",
            "Scroll in whole mouse-wheel ticks. Positive scrolls up, negative scrolls down. Use 3 ticks for a small scroll or 8 for approximately one page. Use 1 to 20 ticks in either direction. Never use pixel distances. Inspect the updated screenshot before repeating.",
            json!({"target":target,"delta":{"type":"integer","minimum":-20,"maximum":20},"finish_summary":finish_summary}),
            &["target", "delta"],
        ),
        function(
            "key",
            r#"Press a key chord. Supply separate key names, e.g. ["Ctrl","L"]."#,
            json!({"chord":{"type":"array","items":string},"finish_summary":finish_summary}),
            &["chord"],
        ),
        function("text", "Type text", json!({"text":string,"finish_summary":finish_summary}), &["text"]),
        function(
            "inspect",
            "Inspect the screen or zoom in on a target point at native resolution (useful for small buttons on ultrawide displays).",
            json!({"target":target}),
            &[],
        ),
        function(
            "wait",
            "Wait for a whole number of milliseconds",
            json!({"ms":{"type":"integer","minimum":0}}),
            &["ms"],
        ),
        function(
            "stop",
            "Exit the DeskDive session immediately. Use only when the user asks to shut down DeskDive.",
            json!({}),
            &[],
        ),
        function(
            "circle",
            &drawing("Draw a circle at a point in [0,1] with radius_px > 0."),
            json!({"center":point,"radius_px":{"type":"number","description":"Radius in pixels, greater than zero."}}),
            &["center", "radius_px"],
        ),
        function(
            "box",
            &drawing("Outline a rectangle in desktop pixels."),
            json!({"bounds":rect}),
            &["bounds"],
        ),
        function(
            "arrow",
            &drawing("Draw an arrow between points in [0,1]."),
            json!({"from":point,"to":point}),
            &["from", "to"],
        ),
        function(
            "label",
            &drawing("Place a text label at a point in [0,1]."),
            json!({"at":point,"text":string}),
            &["at", "text"],
        ),
        function(
            "annotate",
            "Draw up to 16 shapes in one update. Use at most one drawing tool call per turn. Points use [0,1], boxes use desktop pixels, and radius_px > 0.",
            json!({"shapes":{
                "type":"array","minItems":1,"maxItems":16,
                "description":"1 to 16 overlay shapes; each item supplies one of circle, box, arrow, or label.",
                "items":{"type":"object","additionalProperties":false,"minProperties":1,"maxProperties":1,"properties":{
                    "circle":{"type":"object","properties":{
                        "center":point,"radius_px":{"type":"number"}
                    },"required":["center","radius_px"]},
                    "box":{"type":"object","properties":{"bounds":rect},"required":["bounds"]},
                    "arrow":{"type":"object","properties":{"from":point,"to":point},"required":["from","to"]},
                    "label":{"type":"object","properties":{"at":point,"text":string},"required":["at","text"]}
                }}
            }}),
            &["shapes"],
        ),
        function(
            "action_block",
            "When blocks are enabled, propose 1 to 3 sequential steps. Use exactly one action per item.",
            json!({"steps":{"type":"array","minItems":1,"maxItems":ActionBlock::MAX_STEPS,
                "items":{"type":"object","additionalProperties":false,"minProperties":1,"maxProperties":1,"properties":{
                    "move":{"type":"object","properties":{"target":target},"required":["target"]},
                    "click":{"type":"object","properties":{"target":target,
                        "button":{"type":"string","enum":["left","middle","right"]},
                        "count":{"type":"integer","minimum":1,"maximum":255}},
                        "required":["target"]},
                    "type_text":{"type":"object","properties":{"text":string},"required":["text"]},
                    "press_key":{"type":"object","properties":{"chord":{"type":"array","items":string,"minItems":1}},"required":["chord"]},
                    "scroll":{"type":"object","properties":{"target":target,"delta":{"type":"integer","minimum":-20,"maximum":20}},"required":["target","delta"]},
                    "wait":{"type":"object","properties":{"ms":{"type":"integer","minimum":0}},"required":["ms"]}
                }}
            },"finish_summary":finish_summary}),
            &["steps"],
        ),
        function("clear", &drawing("Clear the annotations."), json!({}), &[]),
        function(
            "semantic_action",
            "Request a native action such as focus_window, launch_app, open_url or clipboard_paste. Use click or key to minimize or close a window.",
            json!({
                "intent":{
                    "type":"string",
                    "enum":["focus_window","launch_app","open_url","clipboard_paste"],
                    "description":"Native action intent: focus_window, launch_app, open_url, or clipboard_paste."
                },
                "target":{"type":"string","description":"Plain text such as a window title, application name, URL or paste content."},
                "expected_effect":{"type":"string","description":"Describe the expected change for verification."},
                "finish_summary":finish_summary
            }),
            &["intent", "target", "expected_effect"],
        ),
    ];
    if compact {
        tools.retain(|tool| {
            !matches!(
                tool["name"].as_str(),
                Some("circle" | "box" | "arrow" | "label")
            )
        });
    }
    if hold {
        tools.push(function("hold", "Hold one key group or one anchored button for the given milliseconds.",
            json!({"inputs":{"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,"properties":{
                "keys":{"type":"object","required":["keys"],"properties":{
                    "keys":{"type":"array","items":string,"minItems":1,"maxItems":2},
                    "modifier":{"type":"string","enum":["shift","control","alt","meta"]}}},
                "button":{"type":"object","required":["button","anchor"],"properties":{
                    "button":{"type":"string","enum":["left","middle","right"]},"anchor":point}}
            }},"duration_ms":{"type":"integer","minimum":1,"maximum":crate::config::HARD_MAX_HOLD_MS}}),
            &["inputs","duration_ms"]));
    }
    tools
}

// Gemini's Schema protobuf rejects additionalProperties.
pub(in crate::models) fn strip_additional_properties(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("additionalProperties");
            for child in map.values_mut() {
                strip_additional_properties(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_additional_properties(item);
            }
        }
        _ => {}
    }
}

const TARGET_ERROR: &str = r#"TARGET_MODE_MISMATCH: Use query only, e.g. {"query":"Save"}, for each target or drag endpoint. Omit coordinates."#;

const TARGET_MODE_MISMATCH: &str = "TARGET_MODE_MISMATCH";

pub(in crate::models) struct ToolError {
    pub error: ModelError,
    code: &'static str,
}

impl ToolError {
    pub(in crate::models) fn is_target_mismatch(&self) -> bool {
        self.code == TARGET_MODE_MISMATCH
    }
}

impl From<ModelError> for ToolError {
    fn from(error: ModelError) -> Self {
        Self {
            error,
            code: "INVALID_TOOL_ARGUMENTS",
        }
    }
}

pub(in crate::models) const SCHEMA_SUMMARY: &str =
    "Previous tool batch rejected. No actions ran. Retry with the declared argument schema.";

pub(in crate::models) fn correction<T>(result: &Result<T, ToolError>, fresh: bool) -> Value {
    let mut report = feedback(result);
    if fresh {
        report["summary"] = json!(SCHEMA_SUMMARY);
    }
    report
}

pub(in crate::models) fn feedback<T>(result: &Result<T, ToolError>) -> Value {
    match result {
        Err(failure) => {
            json!({"status":"failed","code":failure.code,"error":failure.error.to_string()})
        }
        Ok(_) => {
            json!({"status":"skipped","error":"Skipped due to another invalid call. Retry the corrected batch."})
        }
    }
}

pub(in crate::models) struct RejectedBatch {
    pub error: ModelError,
    pub responses: Vec<Value>,
}

/// Stage all calls in provider order. Even skipped siblings need a tool result.
pub(in crate::models) fn batch<'a>(
    motor: super::MotorMode,
    calls: impl Iterator<Item = &'a super::chat::Call>,
) -> Result<Vec<Update>, RejectedBatch> {
    let results: Vec<_> = calls
        .map(|call| {
            let args = call.args()?;
            super::trace::tool(call, &args);
            checked(motor, &call.name, args)
        })
        .collect();
    if let Some(index) = results.iter().position(Result::is_err) {
        let responses = results.iter().map(feedback).collect();
        let mut results = results;
        let failure = results.swap_remove(index).unwrap_err();
        return Err(RejectedBatch {
            error: failure.error,
            responses,
        });
    }
    Ok(results.into_iter().flatten().collect())
}

fn serialized_coordinates(text: &str) -> bool {
    serde_json::from_str::<Value>(text.trim()).is_ok_and(|v| {
        v.as_object().is_some_and(|o| {
            o.contains_key("bounds")
                || o.contains_key("point")
                || o.contains_key("x")
                || o.contains_key("y")
        })
    })
}

fn valid_query_str(text: &str) -> bool {
    let trimmed = text.trim();
    let query = trimmed
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("query:"))
        .map_or(trimmed, |prefix| {
            let _ = prefix;
            trimmed[6..].trim()
        });
    !query.is_empty() && !serialized_coordinates(query) && !coordinate_pair(query)
}

fn query_only(value: &Value) -> bool {
    value.as_str().is_some_and(valid_query_str)
        || (value.as_object().is_some_and(|o| o.len() == 1)
            && value["query"].as_str().is_some_and(valid_query_str))
}

fn check_block_mode(motor: super::MotorMode, steps: &Value) -> Result<(), ToolError> {
    let Some(steps) = steps.as_array() else {
        return Ok(());
    };
    for step in steps {
        for name in ["move", "click", "scroll"] {
            if let Some(args) = step.get(name) {
                check_mode(motor, name, args)?;
            }
        }
    }
    Ok(())
}

impl ActionBlock {
    /// Experimental opt-in decoder. Never run this on streamed text fragments.
    /// Each argument is a JSON string. Separate complete steps with semicolons.
    pub fn parse_terse(line: &str, motor: super::MotorMode) -> Result<Self, ModelError> {
        let syntax = || invalid("Expected a complete click, type or key proposal");
        if line.contains(['\r', '\n']) {
            return Err(syntax());
        }
        let mut rest = line.trim();
        let mut steps = Vec::new();
        loop {
            if steps.len() == Self::MAX_STEPS {
                return Err(invalid("Expected 1 to 3 steps"));
            }
            let (verb, arg) = rest.split_once(' ').ok_or_else(syntax)?;
            let (field, raw) = arg.trim_start().split_once('=').ok_or_else(syntax)?;
            let grounded = verb == "click" && motor == super::MotorMode::Grounded;
            if grounded
                && (matches!(field, "x" | "y" | "point" | "bounds")
                    || raw.starts_with(['{', '['])
                    || coordinate_pair(raw))
            {
                return Err(invalid(TARGET_ERROR));
            }
            let mut values = serde_json::Deserializer::from_str(raw).into_iter::<String>();
            let value = values.next().and_then(Result::ok).ok_or_else(syntax)?;
            let step = match (verb, field) {
                ("click", "target") => {
                    json!({"click":{"target":{"query":value},"button":"left","count":1}})
                }
                ("type", "text") => json!({"type_text":{"text":value}}),
                ("key", "name") => {
                    json!({"press_key":{"chord":value.split('+').map(str::trim).collect::<Vec<_>>()}})
                }
                _ => return Err(syntax()),
            };
            steps.push(step);
            rest = raw[values.byte_offset()..].trim_start();
            if rest.is_empty() {
                break;
            }
            rest = rest.strip_prefix(';').ok_or_else(syntax)?.trim_start();
        }
        let Update::Block(block) = checked(motor, "action_block", json!({"steps":steps}))
            .map_err(|failure| failure.error)?
        else {
            unreachable!()
        };
        Ok(block)
    }
}

fn coordinate_pair(query: &str) -> bool {
    let mut parts = query
        .trim_matches([' ', '(', ')', '[', ']'])
        .split([',', ' '])
        .filter(|v| !v.is_empty());
    (0..2).all(|_| parts.next().is_some_and(|v| v.parse::<f64>().is_ok())) && parts.next().is_none()
}

fn check_mode(motor: super::MotorMode, name: &str, args: &Value) -> Result<(), ToolError> {
    if motor == super::MotorMode::Grounded {
        let valid = match name {
            "action_block" => {
                check_block_mode(motor, &args["steps"])?;
                true
            }
            "semantic_action" => !args["target"].as_str().is_some_and(serialized_coordinates),
            "drag" => {
                query_only(&args["from"])
                    && query_only(&args["to"])
                    && ["point", "bounds", "target", "x", "y"]
                        .iter()
                        .all(|key| args.get(key).is_none())
            }
            "click" | "move" | "scroll" | "inspect" => {
                (name == "inspect" && args.is_object() && args["target"].is_null()
                    || query_only(&args["target"]))
                    && ["point", "bounds", "from", "to", "x", "y"]
                        .iter()
                        .all(|key| args.get(key).is_none())
            }
            _ => true,
        };
        if !valid {
            return Err(ToolError {
                error: invalid(TARGET_ERROR),
                code: TARGET_MODE_MISMATCH,
            });
        }
    }
    Ok(())
}

pub(super) fn schema(name: &str) -> Option<&'static Value> {
    // Top-level keys do not vary with motor mode.
    static SCHEMAS: LazyLock<Vec<Value>> =
        LazyLock::new(|| declarations(super::MotorMode::Unspecified));
    SCHEMAS.iter().find(|tool| tool["name"] == name)
}

fn check_fields(name: &str, args: &Value) -> Result<(), ModelError> {
    let schema = schema(name)
        .ok_or_else(|| invalid("Unknown desktop tool. Use a declared function name."))?;
    if args.as_object().is_some_and(|args| {
        args.keys()
            .any(|key| schema["parameters"]["properties"].get(key).is_none())
    }) {
        return Err(invalid(
            "Unexpected tool argument. Use only declared fields.",
        ));
    }
    Ok(())
}

/// A typed gateway action is externally tagged. Check the original fields
/// before serde can discard an extra coordinate next to a valid target.
pub(in crate::models) fn gateway_update(
    motor: super::MotorMode,
    mut value: Value,
) -> Result<Update, ToolError> {
    if let Some(steps) = value.get_mut("block") {
        check_block_mode(motor, steps)?;
        normalize_block_targets(steps, false)?;
    }
    if let Some(args) = value.get("semantic_action") {
        check_mode(motor, "semantic_action", args)?;
    }
    if let Some(action) = value.get_mut("ready").and_then(Value::as_object_mut) {
        for (name, args) in action {
            check_mode(motor, name, args)?;
            // Typed text and wait carry a string and a Duration, respectively.
            if !matches!(name.as_str(), "text" | "wait") {
                check_fields(name, args)?;
            }
            normalize_action_targets(name, args, false)?;
        }
    }
    validated(serde_json::from_value(value).map_err(|_| super::transport::invalid_response())?)
        .map_err(Into::into)
}

pub(in crate::models) fn canonical_name(name: &str) -> &str {
    match name {
        "type_text" | "type" => "text",
        "press_key" | "keypress" => "key",
        "mouse_move" => "move",
        _ => name,
    }
}

// Normalize only complete function arguments. Keep original names and wire
// items intact for provider signatures, retries and ordered sibling feedback.
fn normalize_tool_args(name: &str, args: &mut Value) -> Result<(), ModelError> {
    let Some(fields) = args.as_object_mut() else {
        return Ok(());
    };
    let conflict = || invalid("Conflicting tool arguments");
    let mut rename = |from: &str, to: &str| -> Result<(), ModelError> {
        if let Some(value) = fields.remove(from)
            && fields.insert(to.to_owned(), value).is_some()
        {
            return Err(conflict());
        }
        Ok(())
    };
    match name {
        "key" => {
            rename("keys", "chord")?;
            if let Some(key) = fields.get("key")
                && !key.is_string()
            {
                return Err(conflict());
            }
            if let Some(key) = fields.remove("key")
                && fields.insert("chord".into(), key).is_some()
            {
                return Err(conflict());
            }
            if let Some(chord) = fields.get_mut("chord")
                && let Some(text) = chord.as_str()
            {
                *chord = text.split('+').map(|key| Value::from(key.trim())).collect();
            }
        }
        "wait" => {
            rename("duration_ms", "ms")?;
            rename("milliseconds", "ms")?;
        }
        "move" | "click" | "scroll" | "inspect" => {
            let mut target = match (fields.remove("x"), fields.remove("y")) {
                (Some(x), Some(y)) => Some(json!([x, y])),
                (None, None) => None,
                _ => return Err(conflict()),
            };
            for key in ["point", "query"] {
                if let Some(value) = fields.remove(key)
                    && target.replace(json!({(key):value})).is_some()
                {
                    return Err(conflict());
                }
            }
            if let Some(value) = target
                && fields.insert("target".into(), value).is_some()
            {
                return Err(conflict());
            }
        }
        _ => {}
    }
    Ok(())
}

/// Check the raw object before the permissive legacy target parser can discard fields.
pub(in crate::models) fn checked(
    motor: super::MotorMode,
    name: &str,
    args: Value,
) -> Result<Update, ToolError> {
    let name = canonical_name(name);
    let mut args = args;
    normalize_tool_args(name, &mut args).map_err(|error| {
        if motor == super::MotorMode::Grounded
            && matches!(name, "move" | "click" | "scroll" | "inspect")
        {
            ToolError {
                error: invalid(TARGET_ERROR),
                code: TARGET_MODE_MISMATCH,
            }
        } else {
            error.into()
        }
    })?;
    let validate = || -> Result<_, ToolError> {
        if name == "save_screenshot" {
            if !args.as_object().is_some_and(|obj| obj.is_empty()) {
                return Err(invalid("save_screenshot requires an empty object").into());
            }
            return Ok(Update::StillExport);
        }
        check_mode(motor, name, &args)?;
        check_fields(name, &args)?;
        let update = parse(name, &args)?;
        if matches!(update, Update::Hold(_)) {
            return Ok(update);
        }
        Ok(validated(update)?)
    };
    validate().inspect_err(|failure| warn_rejected(name, &args, failure.code))
}

fn warn_rejected(name: &str, args: &Value, tool_code: &'static str) {
    let category = if schema(name).is_some() {
        "desktop"
    } else {
        "unknown"
    };
    tracing::warn!(
        category,
        tool_code,
        field_count = args.as_object().map_or(0, |a| a.len()),
        "tool_rejected"
    );
}

#[cfg(test)]
pub(in crate::models) fn update(name: &str, args: Value) -> Result<Update, ModelError> {
    checked(super::MotorMode::Unspecified, name, args).map_err(|failure| failure.error)
}

fn invalid(message: impl Into<String>) -> ModelError {
    ModelError::Protocol(message.into())
}

// Live can encode an integer as 1.0. Never round fractional values or
// saturate a conversion. Keep native JSON integers at their full precision.
fn integer<T: TryFrom<i128>>(value: &Value, expected: &str) -> Result<T, ModelError> {
    value
        .as_number()
        .and_then(|n| {
            n.as_i128().or_else(|| {
                let f = n.as_f64()?;
                (f.fract() == 0.0 && f.abs() < (1u64 << 53) as f64).then_some(f as i128)
            })
        })
        .and_then(|n| T::try_from(n).ok())
        .ok_or_else(|| invalid(expected))
}

fn point(value: &Value, field: &str) -> Result<NormPoint, ModelError> {
    if value.as_object().is_some_and(|fields| fields.len() > 2) {
        return Err(invalid("Unexpected point field"));
    }
    let axis = |key: &str| {
        value[key]
            .as_f64()
            .filter(|v| (0.0..=1.0).contains(v))
            .ok_or_else(|| {
                invalid(format!(
                    r#"{field}.{key} must be a number in [0,1] (use {{"x":0.5,"y":0.5}})"#
                ))
            })
    };
    Ok(NormPoint {
        x: axis("x")?,
        y: axis("y")?,
    })
}

fn rect(value: &Value, field: &str) -> Result<Rect, ModelError> {
    Ok(Rect {
        x: integer(
            &value["x"],
            &format!("{field}.x must be a signed 32-bit pixel coordinate"),
        )?,
        y: integer(
            &value["y"],
            &format!("{field}.y must be a signed 32-bit pixel coordinate"),
        )?,
        width: integer(
            &value["width"],
            &format!("{field}.width must be a positive 32-bit integer in pixels"),
        )?,
        height: integer(
            &value["height"],
            &format!("{field}.height must be a positive 32-bit integer in pixels"),
        )?,
    })
}

fn overlay_shape(value: &Value, index: usize) -> Result<OverlayShape, ModelError> {
    let prefix = format!("shapes[{index}]");
    let Some(entries) = value.as_object().filter(|entries| entries.len() == 1) else {
        return Err(invalid(format!(
            "{prefix} must be an object specifying exactly one of circle, box, arrow or label"
        )));
    };
    let (kind, body) = entries.iter().next().expect("checked len == 1");
    let kind = match kind.as_str() {
        "circle" | "box" | "arrow" | "label" => kind.as_str(),
        _ => {
            return Err(invalid(format!(
                "{prefix} must specify one of circle, box, arrow or label"
            )));
        }
    };
    if !body.is_object() {
        return Err(invalid(format!("{prefix}.{kind} must be a JSON object")));
    }
    match kind {
        "circle" => Ok(OverlayShape::Circle {
            center: point(&body["center"], &format!("{prefix}.circle.center"))?,
            radius_px: body["radius_px"].as_f64().ok_or_else(|| {
                invalid(format!(
                    "{prefix}.circle.radius_px must be a positive number in pixels"
                ))
            })?,
        }),
        "box" => Ok(OverlayShape::Box {
            bounds: rect(&body["bounds"], &format!("{prefix}.box.bounds"))?,
        }),
        "arrow" => Ok(OverlayShape::Arrow {
            from: point(&body["from"], &format!("{prefix}.arrow.from"))?,
            to: point(&body["to"], &format!("{prefix}.arrow.to"))?,
        }),
        "label" => Ok(OverlayShape::Label {
            at: point(&body["at"], &format!("{prefix}.label.at"))?,
            text: body["text"]
                .as_str()
                .map(String::from)
                .ok_or_else(|| invalid(format!("{prefix}.label.text must be a string")))?,
        }),
        _ => Err(invalid(format!(
            "{prefix} must specify one of circle, box, arrow or label"
        ))),
    }
}

fn is_flat_point(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.len() == 2 && fields.contains_key("x") && fields.contains_key("y")
    })
}

fn target_point(value: &Value, field: &str) -> Result<Target, ModelError> {
    if let Some([x, y]) = value.as_array().map(Vec::as_slice) {
        return point(&json!({"x":x, "y":y}), field).map(Target::Point);
    }
    point(value, field).map(Target::Point)
}

fn target(value: &Value, field: &str) -> Result<Target, ModelError> {
    if let Some(query) = value.as_str() {
        let trimmed = query.trim();
        let stripped = trimmed
            .get(..6)
            .filter(|prefix| prefix.eq_ignore_ascii_case("query:"))
            .map(|_| trimmed[6..].trim())
            .filter(|rest| !rest.is_empty());
        return Ok(Target::Query(stripped.unwrap_or(query).into()));
    }
    if let Some(fields) = value.as_object().filter(|fields| fields.len() == 1) {
        if let Some(query) = fields.get("query").and_then(Value::as_str) {
            return Ok(Target::Query(query.into()));
        }
        if let Some(p) = fields.get("point") {
            return target_point(p, &format!("{field}.point"));
        }
    }
    if value.is_array() || is_flat_point(value) {
        return target_point(value, field);
    }
    Err(invalid(format!(
        r#"{field} must contain exactly one of {{"query":"label"}}, {{"point":{{"x":0.5,"y":0.5}}}} or {{"x":0.5,"y":0.5}} with coordinates in [0,1]"#
    )))
}

// Serde expects tagged targets. Only tool calls also accept bare query strings.
fn normalize_action_targets(
    name: &str,
    args: &mut Value,
    allow_strings: bool,
) -> Result<(), ModelError> {
    let fields: &[&str] = match name {
        "move" | "click" | "scroll" | "inspect" => &["target"],
        "drag" => &["from", "to"],
        _ => return Ok(()),
    };
    for &field in fields {
        if let Some(raw) = args.get_mut(field)
            && (raw.is_array()
                || is_flat_point(raw)
                || raw
                    .as_object()
                    .is_some_and(|o| o.len() == 1 && o.contains_key("point"))
                || (allow_strings && raw.is_string()))
        {
            *raw = json!(target(raw, field)?);
        }
    }
    Ok(())
}

fn normalize_block_targets(steps: &mut Value, allow_strings: bool) -> Result<(), ModelError> {
    let Some(steps) = steps.as_array_mut() else {
        return Ok(());
    };
    for step in steps {
        for name in ["move", "click", "scroll"] {
            if let Some(args) = step.get_mut(name) {
                normalize_action_targets(name, args, allow_strings)?;
            }
        }
    }
    Ok(())
}

fn parse(name: &str, args: &Value) -> Result<Update, ModelError> {
    if !args.is_object() {
        return Err(invalid("Tool arguments must be a JSON object"));
    }
    let string = |key: &str| {
        args[key]
            .as_str()
            .map(String::from)
            .ok_or_else(|| invalid(format!("{key} must be a string")))
    };
    let action = match name {
        "action_block" => {
            let mut steps = args["steps"].clone();
            normalize_block_targets(&mut steps, true)?;
            return serde_json::from_value(steps)
                .map(Update::Block)
                .map_err(|_| invalid("Expected 1 to 3 complete action steps"));
        }
        "annotate" => {
            let shapes = match args.get("shapes") {
                Some(Value::Array(shapes)) if !shapes.is_empty() && shapes.len() <= 16 => shapes,
                _ => {
                    return Err(invalid(
                        "shapes must contain a non-empty array of 1 to 16 overlay shapes",
                    ));
                }
            };
            let changes = shapes
                .iter()
                .enumerate()
                .map(|(i, shape)| overlay_shape(shape, i))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Update::SceneDelta {
                base_revision: 0,
                changes,
            });
        }
        "semantic_action" => {
            return Ok(Update::SemanticAction {
                intent: string("intent")?,
                target: string("target")?,
                expected_effect: string("expected_effect")?,
            });
        }
        "hold" => {
            let hold = super::history::options()
                .hold
                .ok_or_else(|| invalid("Hold unavailable"))?;
            if let Some(anchor) = args.pointer("/inputs/button/anchor") {
                point(anchor, "anchor")?;
            }
            let spec: crate::control::HoldSpec = serde_json::from_value(args.clone())
                .map_err(|_| invalid("Invalid hold inputs or duration"))?;
            if !crate::surface::external::valid_hold(&spec.inputs) {
                return Err(invalid("Invalid hold inputs"));
            }
            if spec.duration_ms.get() > crate::config::HARD_MAX_HOLD_MS {
                return Err(invalid("Hold duration exceeds backend limit"));
            }
            return Ok(hold(spec));
        }
        "text" => Action::Text(string("text")?),
        "wait" => Action::Wait(Duration::from_millis(integer(
            &args["ms"],
            "ms must be a nonnegative integer in milliseconds",
        )?)),
        "stop" => Action::Stop,
        "clear" => Action::Clear,
        "move" => Action::Move {
            target: target(&args["target"], "target")?,
        },
        "click" => Action::Click {
            target: target(&args["target"], "target")?,
            button: match args.get("button") {
                None | Some(Value::Null) => MouseButton::Left,
                Some(value) => match value.as_str() {
                    Some("left") => MouseButton::Left,
                    Some("middle") => MouseButton::Middle,
                    Some("right") => MouseButton::Right,
                    _ => return Err(invalid("button must be left, middle or right")),
                },
            },
            count: match args.get("count") {
                None | Some(Value::Null) => 1,
                Some(n) => integer(n, "count must be an integer in [1,255]")?,
            },
        },
        "drag" => Action::Drag {
            from: target(&args["from"], "from")?,
            to: target(&args["to"], "to")?,
        },
        "draw" => {
            let raw_strokes = args["strokes"]
                .as_array()
                .ok_or_else(|| invalid("strokes must be a non-empty array of point arrays"))?;
            let mut strokes = Vec::with_capacity(raw_strokes.len());
            for raw_stroke in raw_strokes {
                let raw_pts = raw_stroke
                    .as_array()
                    .ok_or_else(|| invalid("each stroke must be an array of points"))?;
                let mut pts = Vec::with_capacity(raw_pts.len());
                for p in raw_pts {
                    let pt = if let Some(pair) = p.as_array() {
                        if pair.len() != 2 {
                            return Err(invalid("each stroke point must be [x,y] in [0,1]"));
                        }
                        let x = pair[0]
                            .as_f64()
                            .filter(|v| (0.0..=1.0).contains(v))
                            .ok_or_else(|| invalid("stroke x must be a number in [0,1]"))?;
                        let y = pair[1]
                            .as_f64()
                            .filter(|v| (0.0..=1.0).contains(v))
                            .ok_or_else(|| invalid("stroke y must be a number in [0,1]"))?;
                        NormPoint { x, y }
                    } else {
                        point(p, "strokes")?
                    };
                    pts.push(pt);
                }
                strokes.push(pts);
            }
            Action::Draw { strokes }
        }
        "scroll" => Action::Scroll {
            target: target(&args["target"], "target")?,
            delta: integer(&args["delta"], "delta must be a signed 32-bit integer")?,
        },
        "key" => Action::Key {
            chord: Vec::<String>::deserialize(&args["chord"]).map_err(|_| {
                invalid(r#"chord must be an array of key names, e.g. ["Ctrl","L"]"#)
            })?,
        },
        "inspect" => Action::Inspect {
            target: args
                .get("target")
                .filter(|v| !v.is_null())
                .map(|v| target(v, "target"))
                .transpose()?,
        },
        "circle" => Action::Circle {
            center: point(&args["center"], "center")?,
            radius_px: args["radius_px"]
                .as_f64()
                .ok_or_else(|| invalid("radius_px must be a positive number in pixels"))?,
        },
        "box" => Action::Box {
            bounds: rect(&args["bounds"], "bounds")?,
        },
        "arrow" => Action::Arrow {
            from: point(&args["from"], "from")?,
            to: point(&args["to"], "to")?,
        },
        "label" => Action::Label {
            at: point(&args["at"], "at")?,
            text: string("text")?,
        },
        _ => {
            return Err(invalid(
                "Unknown desktop tool. Use a declared function name.",
            ));
        }
    };
    Ok(Update::Ready(action))
}

pub fn valid_point(p: NormPoint) -> bool {
    (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)
}

fn validated(update: Update) -> Result<Update, ModelError> {
    ControlValidation::update(&update).map_err(|error| match error {
        ControlError::InvalidRequest(reason) => invalid(reason),
        other => invalid(other.to_string()),
    })?;
    Ok(update)
}

#[derive(Default, Clone, Copy)]
pub(in crate::models) struct Scene {
    pub observation_id: Option<u64>,
    pub revision: u64,
}

impl Scene {
    pub fn event(
        self,
        ctx: &Ctx,
        seq: &mut u64,
        command_id: String,
        mut update: Update,
    ) -> BrainEvent {
        *seq += 1;
        if let Update::SceneDelta { base_revision, .. } = &mut update {
            *base_revision = self.revision;
        }
        BrainEvent::Update {
            envelope: Envelope {
                session_id: ctx.session_id.clone(),
                generation_id: ctx.generation_id,
                seq: *seq,
                command_id,
                observation_id: self.observation_id,
                scene_revision: self.revision,
            },
            update,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_targets_are_fixed_arrays_and_annotate_covers_drawing() {
        use super::super::{MotorMode, ToolProfile};
        let full = profiled(MotorMode::Direct, ToolProfile::Full, false);
        let compact = profiled(MotorMode::Direct, ToolProfile::Compact, false);
        let size = |v: &[Value]| serde_json::to_vec(v).unwrap().len();
        assert!(size(&full) >= size(&compact) + 4608);
        let find = |name: &str| compact.iter().find(|tool| tool["name"] == name);
        assert!(find("annotate").is_some() && find("circle").is_none());
        assert!(find("hold").is_none());
        let target = &find("click").unwrap()["parameters"]["properties"]["target"];
        assert_eq!(target["type"], "array");
        assert_eq!(target["minItems"], 2);
        assert_eq!(target["maxItems"], 2);
        let desc = target["description"].as_str().unwrap();
        assert!(
            desc.contains("[0,1]") && desc.contains("never pixels or [0,1000]"),
            "{desc}"
        );
        assert_eq!(
            find("action_block").unwrap()["parameters"]["properties"]["steps"]["items"]["properties"]
                ["click"]["properties"]["target"],
            *target
        );
        assert!(
            profiled(MotorMode::Direct, ToolProfile::Compact, true)
                .iter()
                .any(|t| t["name"] == "hold")
        );
    }

    #[test]
    fn normalize_only_unambiguous_arguments_before_validation() {
        for (name, raw, canonical, args) in [
            (
                "press_key",
                json!({"key":"Ctrl+L"}),
                "key",
                json!({"chord":["Ctrl","L"]}),
            ),
            (
                "keypress",
                json!({"keys":["Tab"]}),
                "key",
                json!({"chord":["Tab"]}),
            ),
            (
                "type_text",
                json!({"text":"abc"}),
                "text",
                json!({"text":"abc"}),
            ),
            ("type", json!({"text":"xyz"}), "text", json!({"text":"xyz"})),
            (
                "mouse_move",
                json!({"x":0.5,"y":0}),
                "move",
                json!({"target":[0.5,0]}),
            ),
            (
                "click",
                json!({"point":[0.1,0.8]}),
                "click",
                json!({"target":[0.1,0.8]}),
            ),
            (
                "inspect",
                json!({"query":"ok"}),
                "inspect",
                json!({"target":{"query":"ok"}}),
            ),
            (
                "wait",
                json!({"duration_ms":750}),
                "wait",
                json!({"ms":750}),
            ),
            ("wait", json!({"milliseconds":12}), "wait", json!({"ms":12})),
        ] {
            assert_eq!(update(name, raw).unwrap(), update(canonical, args).unwrap());
        }
        for (name, raw) in [
            ("key", json!({"key":"Tab","keys":["Tab"]})),
            ("wait", json!({"duration_ms":20,"ms":1})),
            ("click", json!({"x":"0","y":0})),
            ("inspect", json!({"x":0})),
            ("click", json!({"point":[0,1],"query":"ok"})),
            ("click", json!({"point":{"x":0,"y":1,"extra":0}})),
            ("move", json!({"target":[0,1],"x":0,"y":1})),
            ("move", json!({"x":900,"y":400})),
        ] {
            assert!(update(name, raw).is_err());
        }
    }

    #[test]
    fn gateway_flat_targets_follow_the_motor_mode() {
        use super::super::MotorMode;

        let point = json!({"x":0.0,"y":1.0});
        for raw in [
            json!({"ready":{"move":{"target":point}}}),
            json!({"ready":{"drag":{"from":point,"to":{"x":1.0,"y":0.0}}}}),
            json!({"block":[{"wait":{"ms":1}},{"scroll":{"target":point,"delta":1}}]}),
        ] {
            assert!(
                gateway_update(MotorMode::Grounded, raw.clone())
                    .unwrap_err()
                    .is_target_mismatch()
            );
            assert!(gateway_update(MotorMode::Direct, raw).is_ok());
        }
    }

    #[test]
    fn block_items_require_exactly_one_action() {
        use super::super::MotorMode;
        for mode in [MotorMode::Direct, MotorMode::Grounded] {
            let tools = declarations(mode);
            let block = tools.iter().find(|t| t["name"] == "action_block").unwrap();
            let item = &block["parameters"]["properties"]["steps"]["items"];
            assert_eq!(item["minProperties"], json!(1));
            assert_eq!(item["maxProperties"], json!(1));
        }
        let wait = json!({"wait":{"ms":1}});
        let key = json!({"press_key":{"chord":["Tab"]}});
        assert!(update("action_block", json!({"steps":[wait,key]})).is_ok());
        assert!(update("action_block", json!({"steps":[{}]})).is_err());
        let mixed = json!({"wait":{"ms":1},"press_key":{"chord":["Tab"]}});
        assert!(update("action_block", json!({"steps":[mixed]})).is_err());
    }

    #[test]
    fn block_schema_and_gateway_enforce_the_same_grounded_targets() {
        let mode = super::super::MotorMode::Grounded;
        let steps = json!([{"wait":{"ms":1}},{"move":{"target":{"point":{"x":0.2,"y":0.4}}}}]);
        let args = json!({"steps":steps});
        assert!(
            checked(mode, "action_block", args.clone())
                .unwrap_err()
                .is_target_mismatch()
        );
        assert!(
            gateway_update(mode, json!({"block":steps}))
                .unwrap_err()
                .is_target_mismatch()
        );
        assert!(matches!(update("action_block", args), Ok(Update::Block(_))));
        assert!(update("action_block", json!({"steps":steps,"extra":1})).is_err());
        assert!(
            update(
                "action_block",
                json!({"steps":[{"wait":{"ms":1,"extra":1}}]})
            )
            .is_err()
        );
    }

    #[test]
    fn annotate_schema_matches_shape_validation() {
        let shapes = &schema("annotate").unwrap()["parameters"]["properties"]["shapes"];
        assert_eq!(shapes["minItems"], 1);
        assert_eq!(shapes["maxItems"], 16);
        let item = &shapes["items"];
        assert_eq!(item["minProperties"], 1);
        assert_eq!(item["maxProperties"], 1);
        assert_eq!(item["additionalProperties"], false);

        let circle = json!({"center":{"x":0.5,"y":0.5},"radius_px":4});
        let label = json!({"at":{"x":0.1,"y":0.2},"text":"ok"});
        let separate = json!({"shapes":[{"circle":circle},{"label":label}]});
        let combined = json!({"shapes":[{"circle":circle,"label":label}]});
        assert!(update("annotate", separate).is_ok());
        assert!(update("annotate", combined).is_err());
        assert!(update("annotate", json!({"shapes":[{}]})).is_err());
    }

    #[test]
    fn annotate_requires_one_to_sixteen_shapes() {
        let shape = json!({"circle":{"center":{"x":0.5,"y":0.5},"radius_px":0.5}});
        for count in [0, 16, 17] {
            let args = json!({"shapes":vec![shape.clone(); count]});
            assert_eq!(update("annotate", args).is_ok(), count == 16, "{count}");
        }
        assert!(update("annotate", json!({})).is_err());
        assert!(update("annotate", json!({"shapes":shape})).is_err());
    }

    #[test]
    fn annotate_reuses_strict_field_parsers_and_reports_indexed_paths() {
        assert_eq!(
            update(
                "annotate",
                json!({"shapes":[
                    {"box":{"bounds":{"x":-5.0,"y":0,"width":8.0,"height":1}}}
                ]})
            )
            .unwrap(),
            Update::SceneDelta {
                base_revision: 0,
                changes: vec![OverlayShape::Box {
                    bounds: Rect {
                        x: -5,
                        y: 0,
                        width: 8,
                        height: 1,
                    },
                }],
            }
        );

        let err = update(
            "annotate",
            json!({"shapes":[{"circle":{"center":[0.5, 0.5],"radius_px":12}}]}),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("shapes[0].circle.center.x"),
            "{err}"
        );

        let err = update(
            "annotate",
            json!({"shapes":[
                {"label":{"at":{"x":0.1,"y":0.2},"text":"ok"}},
                {"circle":{"center":{"x":0.5,"y":0.5},"radius_px":null}}
            ]}),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("shapes[1].circle.radius_px"),
            "{err}"
        );

        let err = update(
            "annotate",
            json!({"shapes":[
                {"circle":{"center":{"x":0.5,"y":0.5},"radius_px":4},"clear":{}}
            ]}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("shapes[0]"), "{err}");

        let err = update("annotate", json!({"shapes":["bad"]})).unwrap_err();
        assert!(err.to_string().contains("shapes[0]"), "{err}");

        let err = update("annotate", json!({"shapes":[{"PRIVATE":null}]})).unwrap_err();
        assert!(
            err.to_string().contains("shapes[0]") && !err.to_string().contains("PRIVATE"),
            "{err}"
        );
    }

    #[test]
    fn grounded_mode_accepts_plain_string_labels_and_defaulted_action_block_clicks() {
        for (name, args) in [
            ("click", json!({"target":"COUNT"})),
            ("move", json!({"target":"query: NEXT"})),
            ("scroll", json!({"target":"List","delta":-3})),
            ("drag", json!({"from":"File","to":"Bin"})),
            (
                "action_block",
                json!({"steps":[
                    {"click":{"target":"COUNT"}},
                    {"click":{"target":{"query":"NEXT"}}},
                    {"type_text":{"text":"ok"}}
                ]}),
            ),
        ] {
            let parsed = checked(super::super::MotorMode::Grounded, name, args)
                .unwrap_or_else(|e| panic!("{name} failed: {}", e.error));
            if name == "action_block"
                && let Update::Block(block) = parsed
            {
                assert_eq!(block.steps().len(), 3);
                assert!(matches!(
                    &block.steps()[0],
                    crate::control::ActionBlockStep::Click {
                        target: Target::Query(q),
                        button: MouseButton::Left,
                        count: 1,
                    } if q == "COUNT"
                ));
            }
        }

        for bad in [
            json!({"target":""}),
            json!({"target":"0.3,0.4"}),
            json!({"target":"query: 0.3,0.4"}),
            json!({"target":"{\"point\":{\"x\":0,\"y\":1}}"}),
            json!({"target":{"query":"Save","point":{"x":0,"y":1}}}),
        ] {
            let err = checked(super::super::MotorMode::Grounded, "click", bad)
                .expect_err("coordinates must fail TARGET_MODE_MISMATCH");
            assert!(err.is_target_mismatch(), "{}", err.error);
        }

        assert!(
            checked(
                super::super::MotorMode::Grounded,
                "action_block",
                json!({"steps":[{"click":{"target":"0.2,0.5"}}]}),
            )
            .is_err()
        );
        assert!(
            checked(
                super::super::MotorMode::Grounded,
                "action_block",
                json!({"steps":[
                    {"type_text":{"text":"1"}},
                    {"type_text":{"text":"2"}},
                    {"type_text":{"text":"3"}},
                    {"type_text":{"text":"4"}}
                ]}),
            )
            .is_err()
        );
    }

    #[test]
    fn point_accepts_two_number_array_and_preserves_bounds_and_grounded_rejection() {
        let parsed = checked(
            super::super::MotorMode::Direct,
            "click",
            json!({"target":{"point":[0.5,0.722]}}),
        )
        .map_err(|err| err.error)
        .unwrap();
        assert!(matches!(
            parsed,
            Update::Ready(Action::Click {
                target: Target::Point(NormPoint { x, y }),
                ..
            }) if (x - 0.5).abs() < 1e-9 && (y - 0.722).abs() < 1e-9
        ));
        for (name, args) in [
            ("click", json!({"target":[0.5,0.722]})),
            ("drag", json!({"from":[0,1],"to":[0.5,0.25]})),
            ("action_block", json!({"steps":[{"move":{"target":[0,1]}}]})),
        ] {
            assert!(checked(super::super::MotorMode::Direct, name, args.clone()).is_ok());
            assert!(
                checked(super::super::MotorMode::Grounded, name, args)
                    .unwrap_err()
                    .is_target_mismatch()
            );
        }
        let block = checked(
            super::super::MotorMode::Direct,
            "action_block",
            json!({"steps":[{"click":{"target":{"point":[0.25,0.75]}}}]}),
        )
        .map_err(|err| err.error)
        .unwrap();
        assert!(matches!(block, Update::Block(_)));
        for bad in [
            json!({"target":[0.5,-0.01]}),
            json!({"target":[0.5,0.5,0.5]}),
            json!({"target":{"point":[1.5,0.5]}}),
            json!({"target":{"point":[0.5]}}),
            json!({"target":{"point":["0.5","0.5"]}}),
        ] {
            assert!(checked(super::super::MotorMode::Direct, "click", bad).is_err());
        }
        let err = checked(
            super::super::MotorMode::Grounded,
            "click",
            json!({"target":{"point":[0.5,0.722]}}),
        )
        .expect_err("grounded mode must reject point arrays");
        assert!(err.is_target_mismatch(), "{}", err.error);
    }

    #[test]
    fn prop_draw_tool_accepts_schema_array_pairs_and_rejects_out_of_bounds() {
        let ok_arr = checked(
            super::super::MotorMode::Direct,
            "draw",
            json!({"strokes":[[[0.2,0.2],[0.8,0.2],[0.8,0.8],[0.2,0.2]]]}),
        )
        .map_err(|err| err.error)
        .expect("array pairs matching advertised schema must parse");
        assert!(matches!(ok_arr, Update::Ready(Action::Draw { ref strokes }) if strokes.len() == 1 && strokes[0].len() == 4));

        let ok_obj = checked(
            super::super::MotorMode::Direct,
            "draw",
            json!({"strokes":[[{"x":0.2,"y":0.2},{"x":0.8,"y":0.8}]]}),
        )
        .map_err(|err| err.error)
        .expect("object points remain accepted as fallback");
        assert!(matches!(ok_obj, Update::Ready(Action::Draw { ref strokes }) if strokes.len() == 1 && strokes[0].len() == 2));

        for bad in [
            json!({"strokes":[[[1.2,0.2],[0.8,0.8]]]}),
            json!({"strokes":[[[0.2],[0.8,0.8]]]}),
            json!({"strokes":[[[-0.1,0.2],[0.8,0.8]]]}),
            json!({"strokes":[[["0.2",0.2],[0.8,0.8]]]}),
        ] {
            assert!(checked(super::super::MotorMode::Direct, "draw", bad).is_err());
        }
    }
}
