//! Message, tool and image formats for Chat, Messages and Ollama.
use super::{
    FinishKind, ModelError, ProfileConfig, anthropic, deepseek,
    history::HttpEpoch,
    media, ollama, openai_compat, trace,
    transport::{AttemptError, Transport, disable_thinking, invalid_response},
};
use crate::models::exchange::bounded::{Assistant, Client, Codec, Settings, terminal};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(in crate::models) type Chat = Client<Protocol>;

#[derive(Clone)]
pub(in crate::models) enum Protocol {
    DeepSeek(deepseek::Mode),
    OpenAI {
        effort: Option<String>,
        disable_thinking: bool,
    },
    Anthropic {
        thinking: anthropic::Thinking,
    },
    Ollama {
        think: Option<Value>,
    },
}

#[derive(Default)]
pub(in crate::models) struct Reply {
    pub text: String,
    pub reasoning: Option<String>,
    pub calls: BTreeMap<u64, Call>,
    pub blocks: BTreeMap<u64, anthropic::Block>,
    pub kind: Option<FinishKind>,
    pub protocol_error: Option<String>,
}

#[derive(Default)]
pub(in crate::models) struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub extra_content: Option<Value>,
}

impl Call {
    pub fn tool_bytes(&self) -> usize {
        self.id.len() + self.name.len() + self.arguments.len()
    }

    pub fn args(&self) -> Result<Value, ModelError> {
        trace::json("arguments", Some(self), self.arguments.len(), || {
            serde_json::from_str(&self.arguments)
        })
        .map_err(|_| invalid_response())
    }
}

impl Chat {
    pub(in crate::models) fn new_with_motor(
        profile: &ProfileConfig,
        api_key: Option<&str>,
        motor: super::MotorMode,
        vision: media::Vision,
    ) -> Result<Self, ModelError> {
        let protocol = match profile.adapter.as_str() {
            "deepseek-chat" => Protocol::DeepSeek(deepseek::Mode::new(profile)),
            "openai-compat" | "cerebras" => {
                let effort = profile
                    .reasoning_effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Protocol::OpenAI {
                    effort,
                    disable_thinking: disable_thinking(profile),
                }
            }
            "anthropic" => Protocol::Anthropic {
                thinking: anthropic::thinking(profile)?,
            },
            "ollama" => Protocol::Ollama {
                think: ollama::think(profile)?,
            },
            _ => return Err(ModelError::Config("Unknown brain adapter".into())),
        };
        let header = if matches!(protocol, Protocol::Anthropic { .. }) {
            "x-api-key"
        } else {
            "authorization"
        };
        if matches!(
            profile.adapter.as_str(),
            "cerebras" | "anthropic" | "ollama"
        ) && profile.model_id().is_none()
        {
            return Err(ModelError::Config(format!(
                "{} requires a model",
                profile.adapter
            )));
        }
        let transport = Transport::new(profile.endpoint_url()?, api_key, header)?;
        Self::create(protocol, transport, profile, motor, vision)
    }
}

impl Codec for Protocol {
    type Reply = Reply;
    const CHAT: bool = true;

    fn thinking(&self) -> u32 {
        match self {
            Self::Anthropic {
                thinking: anthropic::Thinking::Enabled(n),
            } => *n,
            _ => 0,
        }
    }

    fn finish_kind(reply: &Reply, completed: bool, done: bool) -> FinishKind {
        if reply.protocol_error.is_some() {
            return FinishKind::Invalid;
        }
        terminal(reply.kind, completed || done, !reply.calls.is_empty())
    }

    fn drain_usage(&self) -> bool {
        !matches!(self, Self::Anthropic { .. } | Self::Ollama { .. })
    }
    fn user(&self, text: &str) -> Value {
        json!({"role":"user","content":text})
    }
    fn answers(&self, items: Vec<Value>) -> Vec<Value> {
        if matches!(self, Self::Anthropic { .. }) {
            vec![json!({"role":"user","content":items})]
        } else {
            items
        }
    }
    fn answer(&self, call: &Call, result: &Value) -> Value {
        match self {
            Protocol::Anthropic { .. } => {
                json!({"type":"tool_result","tool_use_id":call.id,"content":result.to_string()})
            }
            Protocol::Ollama { .. } => {
                json!({"role":"tool","tool_name":call.name,"content":result.to_string()})
            }
            _ => json!({"role":"tool","tool_call_id":call.id,"content":result.to_string()}),
        }
    }

    fn attach_image(
        &self,
        turn: &mut Vec<Value>,
        data: &str,
        detail: &str,
    ) -> Result<(), ModelError> {
        let last = turn.last_mut().ok_or_else(invalid_response)?;
        let part = match self {
            Self::Ollama { .. } => {
                last.as_object_mut()
                    .ok_or_else(invalid_response)?
                    .entry("images")
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .ok_or_else(invalid_response)?
                    .push(json!(data));
                return Ok(());
            }
            Self::Anthropic { .. } => json!({"type":"image","source":{
                "type":"base64","media_type":"image/jpeg","data":data
            }}),
            Self::DeepSeek(_) | Self::OpenAI { .. } => json!({"type":"image_url","image_url":{
                "url":format!("data:image/jpeg;base64,{data}"),"detail":detail
            }}),
        };
        // Chat Completions only permits text on tools, while DeepSeek
        // supports an image part directly alongside the tool result.
        if matches!(self, Self::OpenAI { .. }) && last["role"] == "tool" {
            turn.push(json!({"role":"user","content":[part]}));
        } else if let Some(blocks) = last["content"].as_array_mut() {
            blocks.push(part);
        } else {
            let text = last["content"].take();
            last["content"] = json!([{"type":"text","text":text},part]);
        }
        Ok(())
    }

    fn point_request(
        &self,
        cfg: &Settings,
        turn_items: &[Value],
        images: &[String],
    ) -> Option<reqwest::RequestBuilder> {
        if !matches!(self, Self::OpenAI { .. })
            || std::env::var("DESKDIVE_BUTTON_PROFILE").as_deref() != Ok("1")
            || std::env::var("DESKDIVE_CLICK_PROFILE").as_deref() != Ok("1")
            || turn_items.len() != 1
            || images.len() != 1
            || turn_items[0]["role"] != "user"
        {
            return None;
        }
        let text = turn_items[0]["content"].as_str()?;
        let target = text
            .trim()
            .trim_end_matches('。')
            .trim_start_matches('请')
            .strip_prefix("点击")?
            .strip_suffix("按钮")?;
        if target.is_empty()
            || target.chars().count() > 12
            || !target.chars().all(char::is_alphanumeric)
        {
            return None;
        }
        let prompt = format!(
            "只看同一行彩色按钮。按从左到右从1开始编号。仅输出指令对应按钮的序号数字。不存在或不唯一输出0。指令：{text}"
        );
        let mut payload = json!({
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": prompt},
                    {"type": "image_url", "image_url": {
                        "url": format!("data:image/jpeg;base64,{}", images[0]),
                        "detail": cfg.vision.image_detail
                    }}
                ]
            }],
            "stream": true,
            "stream_options": {"include_usage": true},
            "temperature": 0,
            "max_tokens": 5,
            "chat_template_kwargs": {"enable_thinking": false}
        });
        if let Some(model) = &cfg.model {
            payload["model"] = json!(model);
        }
        Some(cfg.transport.post("/chat/completions").json(&payload))
    }

    fn request(
        &self,
        cfg: &Settings,
        declarations: Vec<Value>,
        epoch: &HttpEpoch,
        messages: Vec<Value>,
        output: Option<u32>,
    ) -> Result<reqwest::RequestBuilder, ModelError> {
        let mut payload = json!({"stream":true});
        payload["messages"] = Value::Array(messages);
        if let Some(model) = &cfg.model {
            payload["model"] = json!(model);
        }
        if !epoch.prefix.is_empty() {
            payload["messages"]
                .as_array_mut()
                .unwrap()
                .insert(0, json!({"role":"user","content":epoch.prefix}));
        }
        let base = super::base_instructions(cfg.motor, epoch.mode(), !declarations.is_empty());
        if matches!(self, Self::Anthropic { .. }) {
            payload["system"] = json!(base);
        } else {
            payload["messages"]
                .as_array_mut()
                .unwrap()
                .insert(0, json!({"role":"system","content":base}));
        }
        let path = match self {
            Self::Anthropic { thinking } => {
                return Ok(anthropic::request(
                    &cfg.transport,
                    payload,
                    declarations,
                    *thinking,
                    output,
                    cfg.cache.anthropic_breakpoint == Some(true),
                ));
            }
            Self::Ollama { think } => {
                if let Some(keep) = &cfg.cache.keep_alive {
                    payload["keep_alive"] = json!(keep);
                }
                if let Some(think) = think {
                    payload["think"] = think.clone();
                }
                "/api/chat"
            }
            Self::OpenAI {
                disable_thinking,
                effort,
            } => {
                if *disable_thinking {
                    payload["chat_template_kwargs"] = json!({"enable_thinking":false});
                }
                if let Some(effort) = effort {
                    payload["reasoning_effort"] = json!(effort);
                }
                openai_compat::cache(&mut payload, &cfg.cache);
                payload["stream_options"] = json!({"include_usage":true});
                "/chat/completions"
            }
            Self::DeepSeek(mode) => {
                mode.configure(&mut payload);
                "/chat/completions"
            }
        };
        if let Some(limit) = output {
            match self {
                Self::Ollama { .. } => payload["options"]["num_predict"] = json!(limit),
                Self::OpenAI {
                    effort: Some(_), ..
                } => payload["max_completion_tokens"] = json!(limit),
                _ => payload["max_tokens"] = json!(limit),
            }
        }
        let mut declarations = declarations;
        // Opt in only for dedicated click sessions. Keep original schemas and validation.
        if matches!(self, Self::OpenAI { .. })
            && std::env::var("DESKDIVE_CLICK_PROFILE").as_deref() == Ok("1")
        {
            click_profile(&mut declarations);
        }
        payload["tools"] = declarations
            .into_iter()
            .map(|f| json!({"type":"function","function":f}))
            .collect();
        Ok(cfg.transport.post(path).json(&payload))
    }

    fn absorb(&self, reply: &mut Reply, record: Value) -> Result<bool, AttemptError> {
        let offset = reply.text.len();
        let done = match self {
            Self::Anthropic { .. } => anthropic::absorb(reply, &record)?,
            Self::Ollama { .. } => ollama::absorb(reply, &record)?,
            _ => openai_compat::absorb(reply, &record)?,
        };
        if matches!(
            reply.kind,
            Some(
                FinishKind::Length
                    | FinishKind::Filtered
                    | FinishKind::Invalid
                    | FinishKind::Incomplete
            )
        ) {
            reply.text.truncate(offset);
        }
        Ok(done)
    }

    fn text(reply: &Reply) -> &str {
        &reply.text
    }
    fn tool_bytes(reply: &Reply) -> usize {
        reply.calls.values().map(Call::tool_bytes).sum()
    }
    fn reasoning_bytes(reply: &Reply) -> usize {
        reply.reasoning.as_deref().map_or(0, str::len)
            + reply
                .blocks
                .values()
                .map(|block| match block {
                    anthropic::Block::Thinking { thinking, .. } => thinking.len(),
                    _ => 0,
                })
                .sum::<usize>()
    }
    fn finish(&self, reply: Reply, completed: bool, done: bool) -> Result<Assistant, ModelError> {
        if let Some(error) = &reply.protocol_error {
            return Err(ModelError::Protocol(error.clone()));
        }
        if !completed && !done {
            return Err(ModelError::Protocol(
                "Chat stream ended before completion".into(),
            ));
        }
        if reply.text.trim().is_empty() && reply.calls.is_empty() {
            // A terminal choice with no answer is an empty utterance. Owner
            // decides whether to retry it, without replaying a blank message.
            return Ok(Assistant {
                text: String::new(),
                calls: Vec::new(),
                items: Vec::new(),
            });
        }
        let mut assistant = match self {
            Self::Anthropic { .. } => anthropic::assistant(&reply)?,
            Self::Ollama { .. } => ollama::assistant(&reply)?,
            _ => openai_compat::assistant(&reply),
        };
        if let Self::DeepSeek(mode) = self {
            mode.remember(&mut assistant, reply.reasoning)?;
        }
        Ok(Assistant {
            text: reply.text,
            calls: reply.calls.into_values().collect(),
            items: vec![assistant],
        })
    }
}

#[test]
fn ollama_and_anthropic_thinking_advance_only_private_progress() {
    let mut local = Reply::default();
    let mut signed = Reply::default();
    for (chunk, bytes) in [("a", 1), ("", 1), ("β", 3)] {
        ollama::absorb(
            &mut local,
            &json!({"message":{"thinking":chunk},"done":false}),
        )
        .unwrap();
        anthropic::absorb(
            &mut signed,
            &json!({"type":"content_block_delta","index":0,
            "delta":{"type":"thinking_delta","thinking":chunk}}),
        )
        .unwrap();
        for reply in [&local, &signed] {
            assert_eq!(Protocol::reasoning_bytes(reply), bytes);
            assert!(Protocol::text(reply).is_empty());
        }
    }
}

fn click_profile(tools: &mut Vec<Value>) {
    tools.retain(|t| matches!(t["name"].as_str(), Some("click" | "stop")));
}

#[test]
fn prop_click_profile_only_removes_tools() {
    for mask in 0..16 {
        let mut tools: Vec<_> = ["drag", "click", "key", "stop"]
            .into_iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, name)| json!({"name":name,"parameters":{"required":["target"]}}))
            .collect();
        let before = tools.clone();
        click_profile(&mut tools);
        for t in before {
            assert_eq!(
                tools.contains(&t),
                t["name"] == "click" || t["name"] == "stop"
            );
        }
    }
}

mod buttons;

pub(in crate::models) fn point_result(
    input: Assistant,
    turn_items: &[Value],
    images: &[String],
) -> Assistant {
    let mut reply = Reply::default();
    if input.calls.is_empty()
        && let Some(command) = turn_items.first().and_then(|v| v["content"].as_str())
        && let Some(image_b64) = images.first()
        && let Some((x, y)) = buttons::select_raw(command, image_b64, &input.text)
    {
        reply.calls.insert(
            0,
            Call {
                id: format!("point_{}", uuid::Uuid::new_v4().simple()),
                name: "click".into(),
                arguments: json!({"target":{"point":{"x":x,"y":y}}}).to_string(),
                ..Default::default()
            },
        );
    } else {
        reply.text = "未能确定唯一目标，未点击。".into();
    }
    let item = openai_compat::assistant(&reply);
    Assistant {
        text: reply.text,
        calls: reply.calls.into_values().collect(),
        items: vec![item],
    }
}
