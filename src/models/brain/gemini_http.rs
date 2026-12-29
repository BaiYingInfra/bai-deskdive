//! Gemini generateContent uses ordered Parts. Replay the model's original
//! parts, including any thought signatures, when returning function results.
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    FinishKind, ModelError, MotorMode, ProfileConfig,
    chat::Call,
    history::HttpEpoch,
    media::Vision,
    tools::strip_additional_properties,
    transport::{AttemptError, Transport, invalid_response},
};
use crate::models::exchange::bounded::{Assistant, Client, Codec, Settings, terminal};

pub(crate) const OPERATIONAL: bool = true;

pub(in crate::models) type GeminiHttp = Client<Gemini>;
#[derive(Clone)]
pub(in crate::models) struct Gemini {
    generation: Value,
}

/// Live supplies its media defaults. An empty HTTP config is omitted entirely.
pub(in crate::models) fn generation_config(
    profile: &ProfileConfig,
    live: Option<Vision>,
) -> Result<Value, ModelError> {
    let mut config = if let Some(vision) = live {
        super::gemini_live::generation_config(vision)?
    } else {
        if profile.voice.is_some() {
            return Err(ModelError::Config("Gemini voice requires Live".into()));
        }
        json!({})
    };
    if let Some(voice) = &profile.voice {
        if voice.trim().is_empty() || voice.chars().any(char::is_control) {
            return Err(ModelError::Config("Invalid Gemini voice".into()));
        }
        config["speechConfig"] =
            json!({"voiceConfig":{"prebuiltVoiceConfig":{"voiceName":voice.trim()}}});
    }
    for (name, value, max) in [
        ("temperature", profile.temperature, 2.),
        ("topP", profile.top_p, 1.),
    ] {
        if let Some(value) = value {
            if !(0.0..=max).contains(&value) {
                return Err(ModelError::Config(format!("Invalid Gemini {name}")));
            }
            config[name] = json!(value);
        }
    }
    let level = profile
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_uppercase);
    if profile.thinking_budget.is_some() && level.is_some() {
        return Err(ModelError::Config(
            "Cannot combine thinking_budget with reasoning_effort".into(),
        ));
    }
    if let Some(level) = level {
        if level == "NONE" && profile.thinking != Some(true) {
            config["thinkingConfig"] = json!({"thinkingBudget":0});
            return Ok(config);
        }
        if (profile.thinking == Some(false) && level != "MINIMAL")
            || !matches!(
                level.as_str(),
                "MINIMAL" | "LOW" | "MEDIUM" | "HIGH" | "XHIGH"
            )
        {
            return Err(ModelError::Config("Invalid Gemini reasoning_effort".into()));
        }
        config["thinkingConfig"] = json!({"thinkingLevel":level});
    } else if let Some(budget) = profile
        .thinking_budget
        .or_else(|| profile.thinking.map(|on| if on { -1 } else { 0 }))
    {
        if budget < -1
            || profile
                .thinking
                .is_some_and(|enabled| enabled != (budget != 0))
        {
            return Err(ModelError::Config("Invalid Gemini thinking_budget".into()));
        }
        config["thinkingConfig"] = json!({"thinkingBudget":budget});
    }
    Ok(config)
}

pub(in crate::models) fn endpoint(base: &str, model: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with(":generateContent") {
        return base.to_owned();
    }
    let model = model.strip_prefix("models/").unwrap_or(model);
    let version = if base.ends_with("/v1beta") || base.ends_with("/v1") {
        ""
    } else {
        "/v1beta"
    };
    format!("{base}{version}/models/{model}:generateContent")
}

/// Streaming variant for turn HTTP. Live uses its own socket endpoint.
pub(crate) fn streaming_endpoint(base: &str, model: &str) -> String {
    let endpoint = endpoint(base, model);
    format!(
        "{}:streamGenerateContent?alt=sse",
        endpoint.trim_end_matches(":generateContent")
    )
}

impl GeminiHttp {
    pub(in crate::models) fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        motor: MotorMode,
        vision: Vision,
    ) -> Result<Self, ModelError> {
        let (codec, transport) = Self::wire(profile, key)?;
        Self::create(codec, transport, profile, motor, vision)
    }

    pub(in crate::models) fn wire(
        profile: &ProfileConfig,
        key: Option<&str>,
    ) -> Result<(Gemini, Transport), ModelError> {
        let model = profile
            .model_id()
            .ok_or_else(|| ModelError::Config("Gemini HTTP requires a model".into()))?;
        let url = endpoint(profile.endpoint_url()?, &model);
        let transport = Transport::new(&url, key, "x-goog-api-key")?;
        Ok((
            Gemini {
                generation: generation_config(profile, None)?,
            },
            transport,
        ))
    }
}

#[derive(Default)]
pub(in crate::models) struct Reply {
    kind: Option<FinishKind>,
    text: String,
    calls: Vec<Call>,
    parts: Vec<Value>,
}

impl Codec for Gemini {
    type Reply = Reply;

    fn thinking(&self) -> u32 {
        self.generation["thinkingConfig"]["thinkingBudget"]
            .as_u64()
            .unwrap_or(0) as u32
    }

    fn finish_kind(reply: &Reply, completed: bool, _: bool) -> FinishKind {
        terminal(reply.kind, completed, !reply.calls.is_empty())
    }

    fn user(&self, text: &str) -> Value {
        json!({"role":"user","parts":[{"text":text}]})
    }
    fn assistant_text(&self, text: &str) -> Value {
        json!({"role":"model","parts":[{"text":text}]})
    }
    fn attach_image(&self, turn: &mut Vec<Value>, data: &str, _: &str) -> Result<(), ModelError> {
        let last = turn.last_mut().ok_or_else(invalid_response)?;
        last["parts"]
            .as_array_mut()
            .ok_or_else(invalid_response)?
            .push(json!({"inlineData":{"mimeType":"image/jpeg","data":data}}));
        Ok(())
    }

    fn answer(&self, call: &Call, result: &Value) -> Value {
        let mut response = json!({"name":call.name,"response":{"result":result}});
        if let Some(id) = &call.extra_content {
            response["id"] = id.clone();
        }
        json!({"functionResponse":response})
    }
    fn answers(&self, parts: Vec<Value>) -> Vec<Value> {
        vec![json!({"role":"user","parts":parts})]
    }

    fn request(
        &self,
        cfg: &Settings,
        mut tools: Vec<Value>,
        epoch: &HttpEpoch,
        messages: Vec<Value>,
        output: Option<u32>,
    ) -> Result<reqwest::RequestBuilder, ModelError> {
        for tool in &mut tools {
            strip_additional_properties(tool);
        }
        let mut body = json!({});
        if self.generation.as_object().is_some_and(|c| !c.is_empty()) {
            body["generationConfig"] = self.generation.clone();
        }
        if let Some(limit) = output {
            body["generationConfig"]["maxOutputTokens"] = json!(limit);
        }
        if !tools.is_empty() {
            body["tools"] = json!([{"functionDeclarations":tools}]);
        }
        body["contents"] = Value::Array(messages);
        let base = super::base_instructions(cfg.motor, epoch.mode(), body.get("tools").is_some());
        body["systemInstruction"] = json!({"parts":[{"text":base}]});
        if !epoch.prefix.is_empty() {
            body["contents"]
                .as_array_mut()
                .unwrap()
                .insert(0, self.user(&epoch.prefix));
        }
        Ok(cfg.transport.post("").json(&body))
    }

    fn absorb(&self, reply: &mut Reply, mut record: Value) -> Result<bool, AttemptError> {
        if record["promptFeedback"]["blockReason"].is_string() {
            reply.kind = Some(FinishKind::Filtered);
            return Ok(true);
        }
        let candidate = record
            .pointer_mut("/candidates/0")
            .ok_or_else(invalid_response)?;
        if let Some(reason) = candidate["finishReason"].as_str()
            && reason != "STOP"
        {
            reply.kind = Some(match reason {
                "MAX_TOKENS" => FinishKind::Length,
                "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
                | "IMAGE_SAFETY" => FinishKind::Filtered,
                "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => FinishKind::Invalid,
                _ => FinishKind::Incomplete,
            });
            return Ok(true);
        }
        if candidate["finishReason"] == "STOP" && candidate["content"]["parts"].is_null() {
            return Ok(true);
        }
        let parts = candidate["content"]["parts"]
            .as_array_mut()
            .ok_or_else(invalid_response)?;
        for part in parts.drain(..) {
            if let Some(function) = part.get("functionCall") {
                let id = function.get("id").and_then(Value::as_str);
                reply.calls.push(Call {
                    id: id
                        .map(str::to_owned)
                        .unwrap_or_else(|| Uuid::new_v4().to_string()),
                    name: function["name"]
                        .as_str()
                        .ok_or_else(invalid_response)?
                        .into(),
                    arguments: function
                        .get("args")
                        .map_or_else(|| "{}".into(), Value::to_string),
                    extra_content: id.map(|s| json!(s)),
                });
            } else if part["thought"] != true
                && let Some(text) = part["text"].as_str()
            {
                reply.text.push_str(text);
            }
            reply.parts.push(part);
        }
        Ok(true)
    }

    fn text(reply: &Reply) -> &str {
        &reply.text
    }
    fn finish(&self, reply: Reply, completed: bool, _: bool) -> Result<Assistant, ModelError> {
        if !completed {
            return Err(invalid_response());
        }
        Ok(Assistant {
            text: reply.text,
            calls: reply.calls,
            items: vec![json!({"role":"model","parts":reply.parts})],
        })
    }
}

#[test]
fn streaming_endpoint_preserves_the_selected_http_api_version() {
    for base in [
        "http://127.0.0.1/v1",
        "http://127.0.0.1/v1/models/test:generateContent",
    ] {
        assert_eq!(
            streaming_endpoint(base, "models/test"),
            "http://127.0.0.1/v1/models/test:streamGenerateContent?alt=sse"
        );
    }
}

#[tokio::test]
async fn replay_keeps_signed_parts_in_order_and_one_inline_image() {
    let parts = json!([{"thought":true,"thoughtSignature":"opaque"},{"text":"ok"}]);
    let body = crate::models::exchange::bounded::tests::two_frames(
        "gemini-http",
        &[json!({"candidates":[{"finishReason":"STOP","content":{"parts":parts}}]})],
    )
    .await;
    let contents = &body["contents"];
    assert_eq!(contents[0]["parts"], json!([{"text":"first"}]));
    assert_eq!(contents[1]["parts"], parts);
    assert!(contents[2]["parts"][1]["inlineData"]["data"].is_string());
}

#[test]
fn generation_defaults_and_live_only_voice_are_validated_before_transport() {
    let mut profile = ProfileConfig::default();
    assert_eq!(generation_config(&profile, None).unwrap(), json!({}));
    assert_eq!(
        generation_config(&profile, Some(Vision::default())).unwrap(),
        json!({"responseModalities":["AUDIO"],"mediaResolution":"MEDIA_RESOLUTION_HIGH"})
    );
    profile.thinking = Some(false);
    assert_eq!(
        generation_config(&profile, None).unwrap()["thinkingConfig"],
        json!({"thinkingBudget":0})
    );
    profile.voice = Some("Puck".into());
    assert!(generation_config(&profile, None).is_err());
    profile.voice = Some(" ".into());
    assert!(generation_config(&profile, Some(Vision::default())).is_err());
    profile.voice = None;
    profile.thinking = None;
    profile.reasoning_effort = Some("low".into());
    profile.thinking_budget = Some(512);
    assert!(generation_config(&profile, Some(Vision::default())).is_err());
    profile.thinking_budget = None;
    profile.temperature = Some(f32::NAN);
    assert!(generation_config(&profile, None).is_err());
}

#[test]
fn conflicting_thinking_and_http_voice_fail_before_any_request() {
    let mut profile = ProfileConfig {
        endpoint: Some("http://127.0.0.1:1".into()),
        model: Some("test".into()),
        thinking_budget: Some(512),
        reasoning_effort: Some("minimal".into()),
        ..Default::default()
    };
    assert!(
        matches!(GeminiHttp::wire(&profile, None), Err(ModelError::Config(message))
        if message.contains("thinking_budget") && message.contains("reasoning_effort"))
    );
    assert!(
        matches!(generation_config(&profile, Some(Vision::default())),
        Err(ModelError::Config(message)) if message.contains("thinking_budget"))
    );
    profile.thinking_budget = None;
    profile.voice = Some("Puck".into());
    assert!(
        matches!(GeminiHttp::wire(&profile, None), Err(ModelError::Config(message))
        if message.contains("voice"))
    );
    assert_eq!(
        generation_config(&profile, Some(Vision::default())).unwrap()["speechConfig"]["voiceConfig"]
            ["prebuiltVoiceConfig"]["voiceName"],
        "Puck"
    );
}

#[tokio::test]
async fn rejected_thinking_is_reported_without_a_default_retry() {
    use crate::models::{
        Brain, BrainInput,
        exchange::{http_reply, interactive::tests::ctx},
    };
    use futures::{StreamExt, TryStreamExt, stream};
    use tokio::{
        net::TcpListener,
        time::{Duration, timeout},
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = ProfileConfig {
        endpoint: Some(format!("http://{}", listener.local_addr().unwrap())),
        model: Some("test".into()),
        thinking_budget: Some(512),
        ..Default::default()
    };
    let model = GeminiHttp::new(&profile, None, MotorMode::Direct, Vision::default()).unwrap();
    let input = stream::iter([BrainInput::Text("test".into())]).boxed();
    let rejection = [json!({"error":{"code":400,"message":"thinking rejected"}})];
    let (result, request) = tokio::join!(
        model.open(ctx(), input).try_collect::<Vec<_>>(),
        http_reply(&listener, &rejection)
    );
    assert_eq!(
        request["generationConfig"]["thinkingConfig"],
        json!({"thinkingBudget":512})
    );
    assert!(result.is_err());
    assert!(
        timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}
