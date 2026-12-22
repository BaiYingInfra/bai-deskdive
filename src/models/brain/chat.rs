//! Message, tool and image formats for Chat, Messages and Ollama.
use super::{
    ModelError, ProfileConfig, anthropic, deepseek,
    history::HttpEpoch,
    media, ollama, openai_compat,
    transport::{AttemptError, Transport, disable_thinking, invalid_response},
};
use crate::models::exchange::bounded::{Assistant, Client, Codec, Settings};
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
        thinking_budget: Option<u32>,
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
    pub truncated: bool,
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
    pub fn args(&self) -> Result<Value, ModelError> {
        serde_json::from_str(&self.arguments).map_err(|_| invalid_response())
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
                thinking_budget: anthropic::thinking_budget(profile)?,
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
    fn merge_user(&self, last: &Value, first: &mut Value) -> Result<bool, ModelError> {
        // A completed Anthropic tool result already occupies the next user slot.
        // Stage the replacement until the provider reply passes validation.
        if matches!(self, Protocol::Anthropic { .. })
            && last["role"] == "user"
            && first["role"] == "user"
        {
            let mut blocks = last["content"]
                .as_array()
                .ok_or_else(invalid_response)?
                .clone();
            match first["content"].take() {
                Value::Array(parts) => blocks.extend(parts),
                Value::String(text) => blocks.push(json!({"type":"text","text":text})),
                _ => return Err(invalid_response()),
            }
            first["content"] = Value::Array(blocks);
            return Ok(true);
        }
        Ok(false)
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
        data: String,
        detail: &str,
    ) -> Result<(), ModelError> {
        let last = turn.last_mut().ok_or_else(invalid_response)?;
        let part = match self {
            Self::Ollama { .. } => {
                last["images"] = json!([data]);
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

    fn prune_images(&self, messages: &mut [Value]) {
        const OMITTED: &str = "[prior screenshot omitted]";
        for message in messages {
            match self {
                Self::DeepSeek(_) | Self::OpenAI { .. } => {
                    if let Some(Value::Array(blocks)) = message.get_mut("content") {
                        let before = blocks.len();
                        blocks.retain(|part| part["type"] != "image_url");
                        if blocks.len() < before && blocks.is_empty() {
                            message["content"] = json!(OMITTED);
                        } else if let [part] = blocks.as_mut_slice()
                            && part["type"] == "text"
                            && part["text"].is_string()
                        {
                            message["content"] = part["text"].take();
                        }
                    }
                }
                Self::Anthropic { .. } => {
                    if let Some(Value::Array(blocks)) = message.get_mut("content") {
                        let before = blocks.len();
                        blocks.retain(|part| part["type"] != "image");
                        if blocks.len() < before && blocks.is_empty() {
                            blocks.push(json!({"type":"text","text":OMITTED}));
                        }
                    }
                }
                Self::Ollama { .. } => {
                    if let Some(object) = message.as_object_mut() {
                        object.remove("images");
                    }
                }
            }
        }
    }

    fn point_request(&self, cfg: &Settings, turn: &[Value]) -> Option<reqwest::RequestBuilder> {
        if !matches!(self, Self::OpenAI { .. })
            || std::env::var("DESKDIVE_BUTTON_PROFILE").as_deref() != Ok("1")
            || std::env::var("DESKDIVE_CLICK_PROFILE").as_deref() != Ok("1")
            || turn.len() != 1
            || turn[0]["role"] != "user"
        {
            return None;
        }
        let parts = turn[0]["content"].as_array()?;
        if parts.len() != 2 || parts[0]["type"] != "text" || parts[1]["type"] != "image_url" {
            return None;
        }
        let text = parts[0]["text"].as_str()?;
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
        Some(cfg.transport.post("/chat/completions").json(&json!({
            "model":cfg.model, "messages":[{"role":"user","content":[{"type":"text","text":prompt},parts[1]]}],
            "stream":true,"stream_options":{"include_usage":true},
            "temperature":0,"max_tokens":5,"chat_template_kwargs":{"enable_thinking":false}
        })))
    }

    fn request(
        &self,
        cfg: &Settings,
        declarations: Vec<Value>,
        epoch: &HttpEpoch,
        messages: &[Value],
        turn: &[Value],
    ) -> reqwest::RequestBuilder {
        let mut payload = json!({
            "stream":true,
            "messages":messages.iter().chain(turn).collect::<Vec<_>>(),
        });
        if let Some(model) = &cfg.model {
            payload["model"] = json!(model);
        }
        if !epoch.prefix.is_empty() {
            payload["messages"]
                .as_array_mut()
                .unwrap()
                .insert(0, json!({"role":"user","content":epoch.prefix}));
        }
        let path = match self {
            Self::Anthropic { thinking_budget } => {
                return anthropic::request(
                    &cfg.transport,
                    payload,
                    declarations,
                    *thinking_budget,
                    cfg.cache.anthropic_breakpoint == Some(true),
                );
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
        cfg.transport.post(path).json(&payload)
    }

    fn absorb(&self, reply: &mut Reply, record: Value) -> Result<bool, AttemptError> {
        let offset = reply.text.len();
        let done = match self {
            Self::Anthropic { .. } => anthropic::absorb(reply, &record)?,
            Self::Ollama { .. } => ollama::absorb(reply, &record)?,
            _ => openai_compat::absorb(reply, &record)?,
        };
        if reply.truncated {
            reply.text.truncate(offset);
        }
        Ok(done)
    }

    fn text(reply: &Reply) -> &str {
        &reply.text
    }
    fn finish(&self, reply: Reply, completed: bool, done: bool) -> Result<Assistant, ModelError> {
        if reply.truncated {
            return Err(ModelError::Protocol("Incomplete chat completion".into()));
        }
        if let Some(error) = &reply.protocol_error {
            return Err(ModelError::Protocol(error.clone()));
        }
        if !(completed || (done && (!reply.text.is_empty() || !reply.calls.is_empty()))) {
            return Err(ModelError::Protocol(
                "Chat stream ended before completion".into(),
            ));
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

pub(in crate::models) fn point_result(input: Assistant, turn: &[Value]) -> Assistant {
    let mut reply = Reply::default();
    if input.calls.is_empty()
        && let Some((x, y)) = buttons::select(turn, &input.text)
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
