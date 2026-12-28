//! Only the intersection of the caller dialect and Chat is translatable.
//! Unknown semantics (including signed thoughts and server-side history) fail closed.
use super::{
    GATEWAY, MAX_SSE_EVENT_BYTES, Result,
    WireProtocol::{self, *},
};
use crate::models::{brain::chat, exchange::bounded::Codec};
use serde_json::{Value, json};
use uuid::Uuid;

fn fields(value: &Value, keys: &[&str]) -> Option<()> {
    value
        .as_object()?
        .keys()
        .all(|k| keys.contains(&k.as_str()))
        .then_some(())
}

fn content(input: &Value, source: WireProtocol) -> Option<Value> {
    if input.is_string() {
        return Some(input.clone());
    }
    let mut parts = Vec::new();
    for block in input.as_array()? {
        if let Some(text) = block["text"].as_str() {
            if source == GeminiHttp {
                fields(block, &["text"])?;
            } else {
                fields(block, &["type", "text"])?;
                if !matches!(
                    block["type"].as_str()?,
                    "text" | "input_text" | "output_text"
                ) {
                    return None;
                }
            }
            parts.push(json!({"type":"text","text":text}));
        } else {
            let image = if source == OpenAiResponses {
                fields(block, &["type", "image_url", "detail"])?;
                if block["type"] != "input_image" {
                    return None;
                }
                let mut image = json!({"url":block["image_url"].as_str()?});
                if let Some(detail) = block.get("detail") {
                    image["detail"] = detail.clone();
                }
                image
            } else {
                let (mime, data) = if source == GeminiHttp {
                    fields(block, &["inlineData"])?;
                    let part = &block["inlineData"];
                    fields(part, &["mimeType", "data"])?;
                    (part["mimeType"].as_str()?, part["data"].as_str()?)
                } else {
                    fields(block, &["type", "source"])?;
                    let part = &block["source"];
                    fields(part, &["type", "media_type", "data"])?;
                    if block["type"] != "image" || part["type"] != "base64" {
                        return None;
                    }
                    (part["media_type"].as_str()?, part["data"].as_str()?)
                };
                if !mime.starts_with("image/") {
                    return None;
                }
                json!({"url":format!("data:{mime};base64,{data}")})
            };
            parts.push(json!({"type":"image_url","image_url":image}));
        }
    }
    Some(Value::Array(parts))
}

fn tools(source: WireProtocol, list: &Value) -> Option<Value> {
    let mut tools = Vec::new();
    for group in list.as_array()? {
        let declarations = if source == GeminiHttp {
            fields(group, &["functionDeclarations"])?;
            group["functionDeclarations"].as_array()?.as_slice()
        } else {
            std::slice::from_ref(group)
        };
        for function in declarations {
            let mut f = function.as_object()?.clone();
            match source {
                OpenAiResponses => {
                    fields(
                        function,
                        &["type", "name", "description", "parameters", "strict"],
                    )?;
                    if f.remove("type")? != "function" {
                        return None;
                    }
                }
                AnthropicMessages => {
                    fields(function, &["name", "description", "input_schema"])?;
                    let schema = f.remove("input_schema")?;
                    f.insert("parameters".into(), schema);
                }
                _ => fields(function, &["name", "description", "parameters"])?,
            }
            function["name"].as_str()?;
            tools.push(json!({"type":"function","function":f}));
        }
    }
    Some(Value::Array(tools))
}

fn message(out: &mut Vec<Value>, source: WireProtocol, item: &Value) -> Option<()> {
    match item["type"].as_str() {
        Some("function_call") if source == OpenAiResponses => {
            fields(item, &["type", "call_id", "name", "arguments"])?;
            out.push(json!({"role":"assistant","tool_calls":[{"type":"function",
                "id":item["call_id"].as_str()?,"function":{"name":item["name"].as_str()?,
                "arguments":item["arguments"].as_str()?}}]}));
            return Some(());
        }
        Some("function_call_output") if source == OpenAiResponses => {
            fields(item, &["type", "call_id", "output"])?;
            out.push(
                json!({"role":"tool","tool_call_id":item["call_id"].as_str()?,
                "content":content(&item["output"], source)?}),
            );
            return Some(());
        }
        Some("message") | None => {}
        _ => return None,
    }
    let (role, body) = if source == GeminiHttp {
        fields(item, &["role", "parts"])?;
        (
            match item["role"].as_str() {
                Some("model") => "assistant",
                Some("user") | None => "user",
                _ => return None,
            },
            &item["parts"],
        )
    } else {
        fields(item, &["type", "role", "content"])?;
        (
            match item["role"].as_str()? {
                role @ ("assistant" | "user" | "developer" | "system") => role,
                _ => return None,
            },
            &item["content"],
        )
    };
    if let Some(blocks) = body.as_array()
        && blocks.len() == 1
    {
        let block = &blocks[0];
        let call = if source == GeminiHttp {
            &block["functionCall"]
        } else {
            block
        };
        let result = if source == GeminiHttp {
            &block["functionResponse"]
        } else {
            block
        };
        if (source == AnthropicMessages && block["type"] == "tool_use")
            || (source == GeminiHttp && call.is_object())
        {
            let args = if source == GeminiHttp {
                fields(block, &["functionCall"])?;
                fields(call, &["id", "name", "args"])?;
                &call["args"]
            } else {
                fields(call, &["type", "id", "name", "input"])?;
                &call["input"]
            };
            if role != "assistant" || !args.is_object() {
                return None;
            }
            out.push(json!({"role":"assistant","tool_calls":[{"type":"function",
                "id":call["id"].as_str()?,"function":{"name":call["name"].as_str()?,"arguments":args.to_string()}}]}));
            return Some(());
        }
        if role == "user" && source == AnthropicMessages && result["type"] == "tool_result" {
            fields(result, &["type", "tool_use_id", "content"])?;
            out.push(
                json!({"role":"tool","tool_call_id":result["tool_use_id"].as_str()?,
                "content":content(&result["content"],source)?}),
            );
            return Some(());
        }
        if role == "user" && source == GeminiHttp && result.is_object() {
            fields(block, &["functionResponse"])?;
            fields(result, &["id", "name", "response"])?;
            out.push(json!({"role":"tool","tool_call_id":result["id"].as_str()?,
                "name":result["name"].as_str()?,"content":result.get("response")?.to_string()}));
            return Some(());
        }
    }
    out.push(json!({"role":role,"content":content(body,source)?}));
    Some(())
}

pub(super) fn request(source: WireProtocol, data: Value, stream: bool) -> Option<Value> {
    let mut chat = json!({"stream":stream});
    if stream {
        chat["stream_options"] = json!({"include_usage":true});
    }
    let (system, input, settings, budget) = match source {
        OpenAiResponses => {
            fields(
                &data,
                &[
                    "model",
                    "stream",
                    "instructions",
                    "input",
                    "max_output_tokens",
                    "temperature",
                    "top_p",
                    "tools",
                    "tool_choice",
                    "parallel_tool_calls",
                    "store",
                ],
            )?;
            if data.get("store").is_some_and(|v| v != false) {
                return None;
            }
            for key in ["tool_choice", "parallel_tool_calls", "store"] {
                if let Some(v) = data.get(key) {
                    if key == "tool_choice" && !v.is_string() {
                        return None;
                    }
                    chat[key] = v.clone();
                }
            }
            (
                data.get("instructions"),
                &data["input"],
                &data,
                "max_output_tokens",
            )
        }
        AnthropicMessages => {
            fields(
                &data,
                &[
                    "model",
                    "stream",
                    "system",
                    "messages",
                    "max_tokens",
                    "temperature",
                    "top_p",
                    "stop_sequences",
                    "tools",
                    "tool_choice",
                ],
            )?;
            if let Some(choice) = data.get("tool_choice") {
                fields(choice, &["type"])?;
                chat["tool_choice"] = match choice["type"].as_str()? {
                    "any" => "required",
                    "auto" => "auto",
                    "none" => "none",
                    _ => return None,
                }
                .into();
            }
            (data.get("system"), &data["messages"], &data, "max_tokens")
        }
        GeminiHttp => {
            fields(
                &data,
                &["contents", "systemInstruction", "generationConfig", "tools"],
            )?;
            if let Some(s) = data.get("systemInstruction") {
                fields(s, &["role", "parts"])?;
            }
            let settings = &data["generationConfig"];
            if !settings.is_null() {
                fields(
                    settings,
                    &["maxOutputTokens", "temperature", "topP", "stopSequences"],
                )?;
            }
            (
                data.get("systemInstruction").and_then(|v| v.get("parts")),
                &data["contents"],
                settings,
                "maxOutputTokens",
            )
        }
        _ => return None,
    };
    if let Some(model) = data.get("model") {
        chat["model"] = model.clone();
    }
    for (key, to) in [
        (budget, "max_tokens"),
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("topP", "top_p"),
        ("stop_sequences", "stop"),
        ("stopSequences", "stop"),
    ] {
        if let Some(v) = settings.get(key) {
            chat[to] = v.clone();
        }
    }
    let mut messages = Vec::new();
    if let Some(system) = system {
        messages.push(json!({"role":"system","content":content(system,source)?}));
    }
    if source == OpenAiResponses && input.is_string() {
        messages.push(json!({"role":"user","content":input}));
    } else {
        for item in input.as_array()? {
            message(&mut messages, source, item)?;
        }
    }
    chat["messages"] = Value::Array(messages);
    if let Some(list) = data.get("tools") {
        chat["tools"] = tools(source, list)?;
    }
    Some(chat)
}

pub(super) struct Reply {
    source: WireProtocol,
    id: String,
    chat: chat::Reply,
    finish: Option<String>,
    usage: Option<Value>,
    started: bool,
    text: bool,
    ended: bool,
}

fn event(out: &mut Vec<u8>, value: Value) -> Result<()> {
    let start = out.len();
    if let Some(name) = value["type"].as_str() {
        out.extend_from_slice(format!("event: {name}\n").as_bytes());
    }
    out.extend_from_slice(b"data: ");
    serde_json::to_writer(&mut *out, &value).map_err(|_| GATEWAY)?;
    out.extend_from_slice(b"\n\n");
    if out.len() - start > MAX_SSE_EVENT_BYTES {
        return Err(GATEWAY);
    }
    Ok(())
}

impl Reply {
    pub(super) fn new(source: WireProtocol) -> Self {
        Self {
            source,
            id: Uuid::new_v4().simple().to_string(),
            chat: Default::default(),
            finish: None,
            usage: None,
            started: false,
            text: false,
            ended: false,
        }
    }

    fn absorb(&mut self, frame: &Value) -> Result<()> {
        if let Some(v) = frame.get("usage")
            && v.is_object()
        {
            let (i, o) = (&v["prompt_tokens"], &v["completion_tokens"]);
            if i.is_u64() && o.is_u64() {
                self.usage = Some(if self.source == GeminiHttp {
                    json!({"promptTokenCount":i,"candidatesTokenCount":o,"totalTokenCount":v["total_tokens"]})
                } else {
                    json!({"input_tokens":i,"output_tokens":o})
                });
            }
        }
        let choices = frame["choices"].as_array().ok_or(GATEWAY)?;
        if choices.is_empty() {
            return Ok(());
        }
        if choices.len() != 1 || !choices[0].is_object() || self.finish.is_some() {
            return Err(GATEWAY);
        }
        if let Some(reason) = choices[0]["finish_reason"].as_str() {
            self.finish = Some(reason.into());
        }
        let codec = chat::Protocol::OpenAI {
            effort: None,
            disable_thinking: false,
        };
        // The native codec withholds truncated draft text for retry. Here even a
        // length stop must keep the emitted prefix and report its real reason.
        let mut part = frame.clone();
        part["choices"][0]["finish_reason"] = Value::Null;
        codec.absorb(&mut self.chat, part).map_err(|_| GATEWAY)?;
        self.chat.reasoning = None;
        if self.chat.text.len() + chat::Protocol::tool_bytes(&self.chat) > MAX_SSE_EVENT_BYTES
            || self.chat.calls.len() > 128
        {
            return Err(GATEWAY);
        }
        Ok(())
    }

    fn result(&self, include_text: bool) -> Result<Value> {
        let reason = self.finish.as_deref().ok_or(GATEWAY)?;
        let limit = reason == "length";
        let filtered = reason == "content_filter";
        if !matches!(reason, "tool_calls" | "length" | "stop" | "content_filter")
            || (reason == "tool_calls" && self.chat.calls.is_empty())
        {
            return Err(GATEWAY);
        }
        let mut items = Vec::new();
        if include_text && !self.chat.text.is_empty() {
            let text = &self.chat.text;
            items.push(match self.source {
                OpenAiResponses => json!({"type":"message","id":format!("msg_{}",self.id),"role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":text,"annotations":[]}]}),
                AnthropicMessages => json!({"type":"text","text":text}),
                _ => json!({"text":text}),
            });
        }
        for call in self.chat.calls.values() {
            if call.id.is_empty() || call.name.is_empty() {
                return Err(GATEWAY);
            }
            items.push(match self.source {
                OpenAiResponses => json!({"type":"function_call","id":format!("fc_{}",call.id),
                    "call_id":call.id,"name":call.name,"arguments":call.arguments,"status":"completed"}),
                AnthropicMessages => json!({"type":"tool_use","id":call.id,"name":call.name,
                    "input":call.args().map_err(|_| GATEWAY)?}),
                _ => json!({"functionCall":{"id":call.id,"name":call.name,"args":call.args().map_err(|_| GATEWAY)?}}),
            });
        }
        let mut value = match self.source {
            OpenAiResponses => {
                let mut v =
                    json!({"id":self.id,"object":"response","status":"completed","output":items});
                if limit || filtered {
                    v["status"] = "incomplete".into();
                    v["incomplete_details"] =
                        json!({"reason":if limit {"max_output_tokens"} else {"content_filter"}});
                }
                v
            }
            AnthropicMessages => {
                json!({"id":self.id,"type":"message","role":"assistant","content":items,
                "stop_reason": if limit {"max_tokens"} else if filtered {"refusal"} else if reason=="tool_calls" {"tool_use"} else {"end_turn"}})
            }
            _ => json!({"candidates":[{"index":0,"content":{"role":"model","parts":items},
                "finishReason":if limit {"MAX_TOKENS"} else if filtered {"SAFETY"} else {"STOP"}}]}),
        };
        if let Some(usage) = &self.usage {
            value[if self.source == GeminiHttp {
                "usageMetadata"
            } else {
                "usage"
            }] = usage.clone();
        }
        Ok(value)
    }

    pub(super) fn complete(mut self, frame: &Value) -> Result<Vec<u8>> {
        self.absorb(frame)?;
        serde_json::to_vec(&self.result(true)?).map_err(|_| GATEWAY)
    }

    pub(super) fn event(&mut self, frame: Option<&Value>) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        if self.ended {
            return Ok(out);
        }
        if let Some(frame) = frame {
            self.absorb(frame)?;
            if !self.started {
                self.started = true;
                match self.source {
                    OpenAiResponses => event(
                        &mut out,
                        json!({"type":"response.created","response":{"id":self.id,"object":"response","status":"in_progress","output":[]}}),
                    )?,
                    AnthropicMessages => event(
                        &mut out,
                        json!({"type":"message_start","message":{"id":self.id,"type":"message","role":"assistant","content":[]}}),
                    )?,
                    _ => {}
                }
            }
            if let Some(delta) = frame
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                let msg = format!("msg_{}", self.id);
                let part = match self.source {
                    OpenAiResponses => {
                        if !self.text {
                            event(
                                &mut out,
                                json!({"type":"response.output_item.added","output_index":0,"item":{"id":msg,"type":"message","role":"assistant","content":[]}}),
                            )?;
                            event(
                                &mut out,
                                json!({"type":"response.content_part.added","output_index":0,"item_id":msg,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                            )?;
                        }
                        json!({"type":"response.output_text.delta","output_index":0,"item_id":msg,"content_index":0,"delta":delta})
                    }
                    AnthropicMessages => {
                        if !self.text {
                            event(
                                &mut out,
                                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                            )?;
                        }
                        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":delta}})
                    }
                    _ => {
                        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":delta}]}}]})
                    }
                };
                event(&mut out, part)?;
                self.text = true;
                if self.source != OpenAiResponses {
                    self.chat.text.clear();
                }
            }
            return Ok(out);
        }
        self.ended = true;
        let final_value = self.result(self.source == OpenAiResponses)?;
        match self.source {
            OpenAiResponses => {
                for (index, item) in final_value["output"]
                    .as_array()
                    .ok_or(GATEWAY)?
                    .iter()
                    .enumerate()
                {
                    if item["type"] == "function_call" {
                        let mut start = item.clone();
                        start["arguments"] = "".into();
                        start["status"] = "in_progress".into();
                        event(
                            &mut out,
                            json!({"type":"response.output_item.added","output_index":index,"item":start}),
                        )?;
                        event(
                            &mut out,
                            json!({"type":"response.function_call_arguments.delta","output_index":index,"item_id":item["id"],"delta":item["arguments"]}),
                        )?;
                        event(
                            &mut out,
                            json!({"type":"response.function_call_arguments.done","output_index":index,"item_id":item["id"],"arguments":item["arguments"]}),
                        )?;
                    } else {
                        let part = &item["content"][0];
                        event(
                            &mut out,
                            json!({"type":"response.output_text.done","item_id":item["id"],"output_index":index,"content_index":0,"text":part["text"]}),
                        )?;
                        event(
                            &mut out,
                            json!({"type":"response.content_part.done","item_id":item["id"],"output_index":index,"content_index":0,"part":part}),
                        )?;
                    }
                    event(
                        &mut out,
                        json!({"type":"response.output_item.done","output_index":index,"item":item}),
                    )?;
                }
                let name = if final_value["status"] == "incomplete" {
                    "response.incomplete"
                } else {
                    "response.completed"
                };
                event(&mut out, json!({"type":name,"response":final_value}))?;
            }
            AnthropicMessages => {
                if self.text {
                    event(&mut out, json!({"type":"content_block_stop","index":0}))?;
                }
                for (i, block) in final_value["content"]
                    .as_array()
                    .ok_or(GATEWAY)?
                    .iter()
                    .enumerate()
                {
                    let index = i + usize::from(self.text);
                    let mut start = block.clone();
                    start["input"] = json!({});
                    event(
                        &mut out,
                        json!({"type":"content_block_start","index":index,"content_block":start}),
                    )?;
                    event(
                        &mut out,
                        json!({"type":"content_block_delta","index":index,"delta":{
                            "type":"input_json_delta","partial_json":block["input"].to_string()
                        }}),
                    )?;
                    event(&mut out, json!({"type":"content_block_stop","index":index}))?;
                }
                let mut delta = json!({"type":"message_delta","delta":{"stop_reason":final_value["stop_reason"]}});
                if let Some(usage) = &self.usage {
                    delta["usage"] = usage.clone();
                }
                event(&mut out, delta)?;
                event(&mut out, json!({"type":"message_stop"}))?;
            }
            _ => event(&mut out, final_value)?,
        }
        Ok(out)
    }
}
