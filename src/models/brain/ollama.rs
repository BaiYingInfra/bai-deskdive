//! Ollama's native /api/chat stream uses NDJSON and object-valued arguments.
//! Older servers omit tool IDs. Give control a local ID and reply by tool name.
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ModelError, ProfileConfig,
    chat::{Call, Reply},
    transport::invalid_response,
};

/// Map the profile's thinking flags to Ollama's native `think` field.
/// `thinking = false` wins; otherwise `reasoning_effort` selects a level.
pub(in crate::models) fn think(profile: &ProfileConfig) -> Result<Option<Value>, ModelError> {
    if profile.thinking == Some(false) {
        return Ok(Some(json!(false)));
    }
    if let Some(level) = profile
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|level| !level.is_empty())
    {
        let normalized = level.to_ascii_lowercase();
        return match normalized.as_str() {
            "none" => Ok(Some(json!(false))),
            "low" | "medium" | "high" => Ok(Some(json!(normalized))),
            _ => Err(ModelError::Config(
                "Ollama reasoning_effort must be one of low, medium, high, none".into(),
            )),
        };
    }
    Ok((profile.thinking == Some(true)).then_some(json!(true)))
}

fn tool_arguments(name: &str, raw: &Value) -> Result<String, ModelError> {
    match raw {
        Value::Object(_) => Ok(raw.to_string()),
        Value::Null if name != "save_screenshot" => Ok("{}".into()),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(args @ Value::Object(_)) => Ok(args.to_string()),
            _ => Err(invalid_response()),
        },
        _ => Err(invalid_response()),
    }
}

pub(super) fn absorb(reply: &mut Reply, record: &Value) -> Result<bool, ModelError> {
    let message = &record["message"];
    if let Some(text) = message["content"].as_str() {
        reply.text.push_str(text);
    }
    if let Some(thinking) = message["thinking"].as_str() {
        reply.reasoning.get_or_insert_default().push_str(thinking);
    }
    if let Some(calls) = message["tool_calls"].as_array() {
        for call in calls {
            let function = &call["function"];
            let id = call["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let name = function["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(invalid_response)?
                .to_owned();
            let arguments = tool_arguments(&name, &function["arguments"])?;
            let index = reply.calls.len() as u64;
            reply.calls.insert(
                index,
                Call {
                    id,
                    name,
                    arguments,
                    extra_content: None,
                },
            );
        }
    }
    if record["done_reason"] == "length" {
        return Err(ModelError::Protocol("Incomplete Ollama response".into()));
    }
    record["done"].as_bool().ok_or_else(invalid_response)
}

pub(super) fn assistant(reply: &Reply) -> Result<Value, ModelError> {
    let mut message = json!({"role":"assistant","content":reply.text});
    if let Some(thinking) = &reply.reasoning {
        message["thinking"] = json!(thinking);
    }
    if !reply.calls.is_empty() {
        let mut calls = Vec::new();
        for call in reply.calls.values() {
            calls.push(json!({"function":{"name":call.name,"arguments":call.args()?}}));
        }
        message["tool_calls"] = Value::Array(calls);
    }
    Ok(message)
}

pub(in crate::models) fn usage(record: &Value) -> Value {
    json!({"input_tokens":record["prompt_eval_count"],"output_tokens":record["eval_count"]})
}

#[tokio::test]
async fn replay_keeps_thinking_and_attaches_images_only_to_the_tail() {
    let body = crate::models::exchange::bounded::tests::two_frames(
        "ollama",
        &[json!({"message":{"content":"ok","thinking":"reason"},"done":true})],
    )
    .await;
    assert_eq!(body["keep_alive"], "5m");
    let messages = &body["messages"];
    assert!(messages[1].get("images").is_none());
    assert_eq!(messages[2]["thinking"], "reason");
    assert_eq!(messages[3]["images"].as_array().unwrap().len(), 1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absorb_normalizes_missing_null_and_stringified_tool_arguments_and_empty_ids() {
        let mut reply = Reply::default();
        let done = absorb(
            &mut reply,
            &json!({
                "message": {
                    "tool_calls": [
                        {"id": "", "function": {"name": "inspect"}},
                        {"function": {"name": "clear", "arguments": null}},
                        {"id": "call-3", "function": {"name": "wait", "arguments": "{\"ms\":1}"}}
                    ]
                },
                "done": true
            }),
        )
        .unwrap();
        assert!(done);
        assert_eq!(reply.calls.len(), 3);
        assert!(!reply.calls[&0].id.is_empty());
        assert_eq!(reply.calls[&0].args().unwrap(), json!({}));
        assert!(!reply.calls[&1].id.is_empty());
        assert_eq!(reply.calls[&1].args().unwrap(), json!({}));
        assert_eq!(reply.calls[&2].id, "call-3");
        assert_eq!(reply.calls[&2].args().unwrap(), json!({"ms": 1}));

        let replayed = assistant(&reply).unwrap();
        assert_eq!(
            replayed["tool_calls"][0]["function"]["arguments"],
            json!({})
        );
        assert_eq!(
            replayed["tool_calls"][1]["function"]["arguments"],
            json!({})
        );
        assert_eq!(
            replayed["tool_calls"][2]["function"]["arguments"],
            json!({"ms": 1})
        );
    }

    #[test]
    fn absorb_rejects_non_object_arguments_and_null_save_screenshot() {
        for bad in [
            json!({"message":{"tool_calls":[{"function":{"name":"save_screenshot"}}]},"done":true}),
            json!({"message":{"tool_calls":[{"function":{"name":"save_screenshot","arguments":null}}]},"done":true}),
            json!({"message":{"tool_calls":[{"function":{"name":"inspect","arguments":123}}]},"done":true}),
            json!({"message":{"tool_calls":[{"function":{"name":"inspect","arguments":[1,2]}}]},"done":true}),
            json!({"message":{"tool_calls":[{"function":{"name":"inspect","arguments":"[1,2]"}}]},"done":true}),
            json!({"message":{"tool_calls":[{"function":{"name":"inspect","arguments":"not json"}}]},"done":true}),
            json!({"message":{"tool_calls":[{"function":{"name":"","arguments":{}}}]},"done":true}),
        ] {
            let mut reply = Reply::default();
            assert!(absorb(&mut reply, &bad).is_err(), "{bad}");
        }
    }
}
