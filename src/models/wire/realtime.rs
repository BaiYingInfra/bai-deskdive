//! OpenAI Realtime and the event vocabulary shared with compatible WS peers.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use url::Url;

use crate::{
    config::EpochSnapshot,
    models::{
        AudioEncoding, AudioFormat, ContinuationTrigger, ImagePrerequisite,
        InteractiveCapabilities, ModelError, NegotiatedSession, Pcm, ProfileConfig, UsageScope,
        brain::{
            MotorMode, media,
            transport::{self, Socket, Transport, invalid_response, receive_live, send},
        },
        exchange::interactive::{
            AudioPolicy, Completion, Event, Frames, InteractiveWire, Live, Outbound, ToolCall,
            instruction_parts, negotiate, tools_permitted,
        },
    },
};

// The device backend builds this module only on native audio platforms.
// Wire conversion also needs its fractional sample clock on Linux.
mod rate {
    include!("../../audio/rate.rs");
}

#[derive(Clone)]
pub(super) struct AudioCodec {
    pub input: AudioFormat,
    pub output: AudioFormat,
    capture: rate::Converter,
    playback: rate::Converter,
}

impl AudioCodec {
    pub fn new(input: AudioFormat, output: AudioFormat) -> Self {
        Self {
            input,
            output,
            capture: rate::Converter::new(16_000, input.sample_rate_hz),
            playback: rate::Converter::new(output.sample_rate_hz, 24_000),
        }
    }

    pub fn encode(&mut self, pcm: Pcm) -> String {
        if self.input == AudioFormat::PCM16_16K_MONO {
            return pcm16(pcm);
        }
        let mut bytes = Vec::with_capacity(pcm.len() * 3);
        for sample in pcm {
            self.capture
                .push(f32::from(sample), |s| match self.input.encoding {
                    AudioEncoding::Pcm16Le => bytes.extend((s as i16).to_le_bytes()),
                    AudioEncoding::PcmF32Le => bytes.extend((s / 32768.0).to_le_bytes()),
                });
        }
        STANDARD.encode(bytes)
    }

    pub fn decode(&mut self, value: &Value) -> Result<Event, ModelError> {
        if value
            .get("sample_rate_hz")
            .is_some_and(|rate| rate != self.output.sample_rate_hz)
        {
            return Err(invalid_response());
        }
        let data = value["delta"].as_str().ok_or_else(invalid_response)?;
        let item = value["item_id"]
            .as_str()
            .map(|id| (id.to_owned(), value["content_index"].as_u64().unwrap_or(0)));
        if self.output == AudioFormat::PCM16_24K_MONO {
            return Ok(Event::Audio {
                pcm: media::pcm(data)?,
                item,
            });
        }
        let mut pcm = Vec::new();
        let mut sample = |s| self.playback.push(s, |out| pcm.push(out as i16));
        match self.output.encoding {
            AudioEncoding::Pcm16Le => {
                for s in media::pcm(data)? {
                    sample(f32::from(s));
                }
            }
            AudioEncoding::PcmF32Le => {
                let bytes = STANDARD.decode(data).map_err(|_| invalid_response())?;
                let (chunks, remainder) = bytes.as_chunks::<4>();
                if !remainder.is_empty() {
                    return Err(invalid_response());
                }
                for chunk in chunks {
                    let s = f32::from_le_bytes(*chunk);
                    if !s.is_finite() {
                        return Err(invalid_response());
                    }
                    sample(s * 32768.0);
                }
            }
        }
        Ok(Event::Audio { pcm, item })
    }
}

fn pcm16(pcm: Pcm) -> String {
    let bytes: Vec<_> = pcm.into_iter().flat_map(i16::to_le_bytes).collect();
    STANDARD.encode(bytes)
}

pub(super) fn pcm_format(value: &Value) -> Result<AudioFormat, ModelError> {
    let encoding = match value["type"]
        .as_str()
        .or_else(|| value["encoding"].as_str())
    {
        Some("audio/pcm" | "pcm16" | "pcm16_le" | "pcm_s16le") => AudioEncoding::Pcm16Le,
        Some("pcm_f32le" | "pcm_f32_le" | "f32") => AudioEncoding::PcmF32Le,
        _ => return Err(invalid_response()),
    };
    let rate = value
        .get("rate")
        .or_else(|| value.get("sample_rate_hz"))
        .and_then(Value::as_u64)
        .ok_or_else(invalid_response)?;
    if !matches!(rate, 16_000 | 22_050 | 24_000) || value.get("channels").is_some_and(|n| n != 1) {
        return Err(ModelError::Protocol(
            "Unsupported realtime audio format".into(),
        ));
    }
    Ok(AudioFormat {
        encoding,
        sample_rate_hz: rate as u32,
        channels: 1,
        packet_ms: None,
    })
}

pub(super) fn endpoint(profile: &ProfileConfig) -> Result<Url, ModelError> {
    let mut url = transport::parse_endpoint(profile.endpoint_url()?)?;
    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        _ => "ws",
    };
    url.set_scheme(scheme)
        .map_err(|_| ModelError::Config("Invalid realtime endpoint".into()))?;
    let path = url.path().trim_end_matches('/');
    let base = path
        .strip_suffix("/v1/realtime")
        .or_else(|| path.strip_suffix("/v1"))
        .unwrap_or(path);
    url.set_path(&format!("{base}/v1/realtime"));
    Ok(url)
}

pub(in crate::models) fn route(profile: &ProfileConfig) -> Result<Url, ModelError> {
    let mut url = endpoint(profile)?;
    if let Some(model) = profile.model.as_deref() {
        url.query_pairs_mut().append_pair("model", model);
    } else if url.host_str() == Some("api.openai.com") {
        return Err(ModelError::Config(
            "OpenAI Realtime requires a model".into(),
        ));
    }
    Ok(url)
}

/// Neither user input nor tools can run before the session update is acknowledged.
pub(in crate::models) async fn update_session(
    socket: &mut Socket,
    mut session: Value,
) -> Result<Value, ModelError> {
    let mut created = receive_live(socket).await?.ok_or_else(invalid_response)?;
    if created["type"] != "session.created" {
        return Err(ModelError::Protocol("Expected session.created".into()));
    }
    let initial = &mut created["session"];
    if !tools_permitted(initial) {
        remove_tools(&mut session);
    }
    send(socket, json!({"type":"session.update","session":session})).await?;
    let mut ack = receive_live(socket).await?.ok_or_else(invalid_response)?;
    if ack["type"] != "session.updated" {
        return Err(ModelError::Protocol("Expected session.updated".into()));
    }
    let mut updated = ack["session"].take();
    if !updated.is_object()
        || updated.get("capabilities").is_some_and(|v| !v.is_object())
        || (initial["id"].is_string()
            && updated["id"].is_string()
            && initial["id"] != updated["id"])
    {
        return Err(invalid_response());
    }
    if let Some(declarations) = initial["capabilities"].as_object() {
        for (name, value) in declarations {
            if updated["capabilities"][name].is_null() {
                updated["capabilities"][name] = value.clone();
            }
        }
    }
    if updated["id"].is_null() && initial["id"].is_string() {
        updated["id"] = initial["id"].take();
    }
    if !tools_permitted(initial) {
        updated["tools"] = json!(false);
    }
    Ok(updated)
}

pub(super) fn remove_tools(session: &mut Value) {
    if session
        .as_object_mut()
        .and_then(|map| map.remove("tools"))
        .is_some()
    {
        let mut base = crate::models::brain::base_instructions(
            MotorMode::Unspecified,
            crate::control::TaskKind::Run,
            false,
        );
        if let Some((_, context)) = session["instructions"]
            .as_str()
            .and_then(|s| s.split_once('\n'))
        {
            base.push('\n');
            base.push_str(context);
        }
        session["instructions"] = json!(base);
    }
}

pub(in crate::models) async fn configure(
    socket: &mut Socket,
    session: Value,
) -> Result<(), ModelError> {
    setup_session(socket, session, UsageScope::PerRequest)
        .await
        .map(|_| ())
}

pub(super) async fn setup_session(
    socket: &mut Socket,
    mut session: Value,
    usage: UsageScope,
) -> Result<NegotiatedSession, ModelError> {
    let format = json!({"type":"audio/pcm","rate":24000});
    session["type"] = json!("realtime");
    session["output_modalities"] = json!(["audio"]);
    session["audio"] = json!({
        "input":{"format":format,"turn_detection":{
            "type":"server_vad","create_response":false,"interrupt_response":false
        }},
        "output":{"format":format}
    });
    let tools = session.get("tools").is_some();
    let ack = update_session(socket, session).await?;
    for direction in ["input", "output"] {
        if let Some(format) = ack["audio"][direction].get("format")
            && pcm_format(format)? != AudioFormat::PCM16_24K_MONO
        {
            return Err(ModelError::Protocol("Expected mono 24 kHz PCM16".into()));
        }
    }
    let detection = &ack["audio"]["input"]["turn_detection"];
    if detection["create_response"] == true || detection["interrupt_response"] == true {
        return Err(ModelError::Protocol(
            "Expected manual realtime response control".into(),
        ));
    }
    negotiate(
        &ack,
        InteractiveCapabilities {
            audio_input: true,
            audio_output: true,
            vision: true,
            tools,
            image_prerequisite: Some(ImagePrerequisite::None),
            continuation: Some(ContinuationTrigger::ResponseCreate),
            cancellation: true,
            truncate: true,
            usage,
            audio_input_format: Some(AudioFormat::PCM16_24K_MONO),
            audio_output_format: Some(AudioFormat::PCM16_24K_MONO),
            ..Default::default()
        },
    )
}

#[derive(Clone, Default)]
pub(in crate::models) struct OpenAiRealtime {
    transcription: Option<String>,
    previous_sample: Option<i16>,
    calls: ResponseCalls,
}

impl OpenAiRealtime {
    pub(in crate::models) fn client(
        profile: &ProfileConfig,
        key: Option<&str>,
        motor: MotorMode,
        speech: bool,
    ) -> Result<Live, ModelError> {
        if !speech {
            match profile.adapter.as_str() {
                "vllm-omni-realtime" => return super::vllm_omni::client(profile, key, motor),
                "sglang-omni-realtime" => return super::sglang_omni::client(profile, key, motor),
                _ => {}
            }
        }
        let mut wire = Self::default();
        let url = if speech {
            let mut url = endpoint(profile)?;
            url.query_pairs_mut().append_pair("intent", "transcription");
            wire.transcription = Some(profile.model.clone().ok_or_else(|| {
                ModelError::Config("Realtime transcription requires a model".into())
            })?);
            url
        } else {
            route(profile)?
        };
        Ok(Live::with_wire(
            Transport::realtime(url, key)?,
            wire,
            motor,
            true,
            profile,
        ))
    }

    // 16 kHz capture to 24 kHz PCM. Retain the half-covered output sample
    // across packets, including callbacks with an odd number of samples.
    fn audio(&mut self, pcm: Pcm) -> Pcm {
        let mut out = Vec::with_capacity(pcm.len() * 3 / 2 + 1);
        for sample in pcm {
            if let Some(previous) = self.previous_sample.take() {
                out.push(((i32::from(previous) + i32::from(sample)) / 2) as i16);
            } else {
                self.previous_sample = Some(sample);
            }
            out.push(sample);
        }
        out
    }
}

impl InteractiveWire for OpenAiRealtime {
    fn setup<'a>(
        &'a mut self,
        socket: &'a mut Socket,
        prefix: &'a EpochSnapshot,
        tools: Option<Vec<Value>>,
        base: Option<&'a str>,
    ) -> crate::models::wire::Setup<'a> {
        Box::pin(async move {
            if let Some(model) = &self.transcription {
                let ack = update_session(
                    socket,
                    json!({
                        "type":"transcription",
                        "audio":{"input":{"format":{"type":"audio/pcm","rate":24000},
                            "transcription":{"model":model},"turn_detection":{"type":"server_vad"}}}
                    }),
                )
                .await?;
                if ack["type"] != "transcription" {
                    return Err(ModelError::Protocol(
                        "Expected a transcription session".into(),
                    ));
                }
                return negotiate(
                    &ack,
                    InteractiveCapabilities {
                        audio_input: true,
                        usage: UsageScope::PerRequest,
                        ..Default::default()
                    },
                );
            }
            let session = instructions(tools.unwrap_or_default(), prefix, false, base);
            setup_session(socket, session, UsageScope::PerRequest).await
        })
    }

    fn interrupted(&mut self) {
        self.calls = Default::default();
    }

    fn audio_policy(&self) -> AudioPolicy {
        AudioPolicy::Buffered
    }

    fn encode(&mut self, message: Outbound<'_>) -> Frames {
        match message {
            Outbound::Audio(pcm) => encode(Outbound::Audio(self.audio(pcm))),
            Outbound::Commit if self.transcription.is_some() => {
                json!({"type":"input_audio_buffer.commit"}).into()
            }
            other => encode(other),
        }
    }

    fn cancel(&self, id: &str) -> Option<Value> {
        Some(json!({"type":"response.cancel","response_id":id}))
    }

    fn decode(
        &mut self,
        value: Value,
        stale: &dyn Fn(Option<&str>) -> bool,
    ) -> Result<Vec<Event>, ModelError> {
        if value["type"] == "conversation.item.input_audio_transcription.delta"
            && self.transcription.is_some()
        {
            return Ok(vec![Event::Transcript(
                value["delta"].as_str().ok_or_else(invalid_response)?.into(),
            )]);
        }
        self.calls.decode(value, stale, false)
    }
}

/// One response can describe the same call in an output item, argument
/// fragments and the terminal output. None of those fragments is a receipt.
#[derive(Clone, Default)]
pub(in crate::models) struct ResponseCalls {
    response: Option<String>,
    items: Vec<CallItem>,
    captions: HashMap<(u64, u64), String>,
    withdrawn: HashSet<String>,
    withdrawn_items: HashSet<String>,
}

#[derive(Clone, Default)]
struct CallItem {
    item_id: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: String,
    complete: bool,
    admitted: bool,
}

impl CallItem {
    fn tool(&self) -> Result<ToolCall, ModelError> {
        if !self.complete {
            return Err(invalid_response());
        }
        Ok(ToolCall {
            id: self.call_id.clone().ok_or_else(invalid_response)?,
            name: self.name.clone().ok_or_else(invalid_response)?,
            args: serde_json::from_str(&self.arguments)
                .map_err(|_| ModelError::Protocol("Expected valid JSON function arguments".into())),
        })
    }

    fn merge(&mut self, value: &Value, done: bool) -> Result<bool, ModelError> {
        let mut changed = false;
        for (slot, key) in [
            (&mut self.item_id, "id"),
            (&mut self.call_id, "call_id"),
            (&mut self.name, "name"),
        ] {
            if let Some(field) = value.get(key) {
                if key == "name" && (field.is_null() || field == "") {
                    continue;
                }
                let field = field
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(invalid_response)?;
                match slot {
                    Some(previous) if previous != field => return Err(invalid_response()),
                    Some(_) => {}
                    None => {
                        *slot = Some(field.to_owned());
                        changed = true;
                    }
                }
            }
        }
        if let Some(delta) = value.get("delta") {
            let delta = delta.as_str().ok_or_else(invalid_response)?;
            if !self.complete && !delta.is_empty() {
                self.arguments.push_str(delta);
                changed = true;
            }
        }
        if let Some(arguments) = value.get("arguments") {
            let arguments = arguments.as_str().ok_or_else(invalid_response)?;
            if self.complete && done && self.arguments != arguments {
                return Err(invalid_response());
            }
            if !self.complete && (done || !arguments.is_empty()) {
                self.arguments = arguments.to_owned();
                self.complete = done;
                changed = true;
            }
        } else if done && !self.arguments.is_empty() && !self.complete {
            self.complete = true;
            changed = true;
        }
        Ok(changed)
    }
}

impl ResponseCalls {
    fn caption(&mut self, part: (u64, u64), transcript: &str) -> Option<Event> {
        let sent = self.captions.entry(part).or_default();
        let suffix = transcript.strip_prefix(sent.as_str())?;
        if suffix.is_empty() {
            return None;
        }
        sent.push_str(suffix);
        Some(Event::Text(suffix.to_owned()))
    }

    fn completed_captions(&mut self, output: u64, item: &Value) -> Vec<Event> {
        item["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(index, part)| {
                self.caption((output, index as u64), part["transcript"].as_str()?)
            })
            .collect()
    }

    pub(super) fn withdraw(&mut self, id: &str) {
        self.withdrawn_items.extend(
            self.items
                .iter()
                .filter(|item| item.call_id.as_deref() == Some(id))
                .filter_map(|item| item.item_id.clone()),
        );
        self.items
            .retain(|item| item.call_id.as_deref() != Some(id));
        self.withdrawn.insert(id.to_owned());
    }

    fn withdrawn(&self, item: &Value) -> bool {
        item["call_id"]
            .as_str()
            .is_some_and(|id| self.withdrawn.contains(id))
            || item["id"]
                .as_str()
                .or_else(|| item["item_id"].as_str())
                .is_some_and(|id| self.withdrawn_items.contains(id))
    }

    fn item(&mut self, value: &Value) -> Result<&mut CallItem, ModelError> {
        let item_id = value["id"].as_str();
        let call_id = value["call_id"].as_str();
        if item_id.is_none() && call_id.is_none() {
            return Err(invalid_response());
        }
        let index = self.items.iter().position(|item| {
            item_id.is_some_and(|id| item.item_id.as_deref() == Some(id))
                || call_id.is_some_and(|id| item.call_id.as_deref() == Some(id))
        });
        if let Some(index) = index {
            return Ok(&mut self.items[index]);
        }
        self.items.push(CallItem::default());
        Ok(self.items.last_mut().unwrap())
    }

    pub(in crate::models) fn decode(
        &mut self,
        mut value: Value,
        stale: &dyn Fn(Option<&str>) -> bool,
        early_inspect: bool,
    ) -> Result<Vec<Event>, ModelError> {
        let id = value["response"]["id"]
            .as_str()
            .or_else(|| value["response_id"].as_str());
        let kind = value["type"].as_str().ok_or_else(invalid_response)?;
        if stale(id) {
            return decode(value, stale);
        }
        let output = value["output_index"].as_u64().unwrap_or(0);
        let part = (output, value["content_index"].as_u64().unwrap_or(0));
        match kind {
            "response.output_audio_transcript.delta"
            | "response.audio_transcript.delta"
            | "response.output_text.delta"
            | "response.text.delta" => {
                self.captions
                    .entry(part)
                    .or_default()
                    .push_str(value["delta"].as_str().ok_or_else(invalid_response)?);
            }
            "response.output_audio_transcript.done"
            | "response.audio_transcript.done"
            | "response.output_audio_transcript.completed"
            | "response.audio_transcript.completed"
            | "conversation.item.output_audio_transcription.completed" => {
                let transcript = value["transcript"].as_str().ok_or_else(invalid_response)?;
                return Ok(self.caption(part, transcript).into_iter().collect());
            }
            "response.output_item.done"
                if value["item"]["type"] == "message" && value["item"]["status"] == "completed" =>
            {
                return Ok(self.completed_captions(output, &value["item"]));
            }
            "response.created" => {
                if self.response.as_deref() != id {
                    self.items.clear();
                    self.captions.clear();
                }
                self.response = id.map(str::to_owned);
            }
            "response.output_item.added" | "response.output_item.done"
                if value["item"]["type"] == "function_call" =>
            {
                let done = kind.ends_with(".done");
                let response = id.map(str::to_owned);
                if self.response.is_none() {
                    self.response.clone_from(&response);
                }
                let item = &value["item"];
                if self.withdrawn(item) {
                    return Ok(Vec::new());
                }
                if item["status"] == "incomplete" || item["status"] == "cancelled" {
                    return Err(invalid_response());
                }
                let changed = self.item(item)?.merge(item, done)?;
                return Ok(changed
                    .then_some(Event::CallProgress(response))
                    .into_iter()
                    .collect());
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let done = kind.ends_with(".done");
                let response = id.map(str::to_owned);
                if self.response.is_none() {
                    self.response.clone_from(&response);
                }
                if self.withdrawn(&value) {
                    return Ok(Vec::new());
                }
                // An event id is not an output item id.
                let mut fields = json!({});
                for key in ["name", "call_id", "arguments", "delta"] {
                    if value.get(key).is_some() {
                        fields[key] = value[key].take();
                    }
                }
                if value.get("item_id").is_some() {
                    fields["id"] = value["item_id"].take();
                }
                let item = self.item(&fields)?;
                let mut events = Vec::new();
                if item.merge(&fields, done)? {
                    events.push(Event::CallProgress(response));
                }
                if done
                    && early_inspect
                    && !item.admitted
                    && matches!(item.name.as_deref(), Some("inspect" | "observe"))
                {
                    let mut call = item.tool()?;
                    call.args = Ok(call.args?);
                    item.admitted = true;
                    events.push(Event::Calls(vec![call]));
                }
                return Ok(events);
            }
            "response.done" => {
                let mut batch = std::mem::take(self);
                if id.is_some() && batch.response.is_some() && id != batch.response.as_deref() {
                    batch.items.clear();
                }
                if value["response"]["status"] == "completed" {
                    let mut events = Vec::new();
                    for (index, item) in value["response"]["output"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                    {
                        events.extend(batch.completed_captions(index as u64, item));
                    }
                    let mut calls = Vec::new();
                    let mut listed = false;
                    for output in value["response"]["output"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|item| item["type"] == "function_call")
                    {
                        listed = true;
                        if batch.withdrawn(output) {
                            continue;
                        }
                        if output["status"].as_str().is_some_and(|s| s != "completed") {
                            return Err(invalid_response());
                        }
                        let item = batch.item(output)?;
                        item.merge(output, true)?;
                        if !item.admitted {
                            calls.push(item.tool()?);
                        }
                    }
                    if !listed {
                        for item in batch.items.iter().filter(|item| !item.admitted) {
                            calls.push(item.tool()?);
                        }
                    }
                    if batch.items.len() > 1
                        && calls
                            .iter()
                            .any(|call| call.name == crate::models::FINISH_TOOL_NAME)
                    {
                        return Err(invalid_response());
                    }
                    let status =
                        if !calls.is_empty() || batch.items.iter().any(|item| item.admitted) {
                            Completion::Tools(calls)
                        } else {
                            Completion::Completed
                        };
                    events.push(Event::Done {
                        id: id.map(str::to_owned),
                        usage: value["response"]["usage"].take(),
                        status,
                    });
                    return Ok(events);
                }
            }
            _ => {}
        }
        decode(value, stale)
    }
}

pub(in crate::models) fn instructions(
    mut tools: Vec<Value>,
    prefix: &EpochSnapshot,
    stable: bool,
    base: Option<&str>,
) -> Value {
    for tool in &mut tools {
        tool["type"] = json!("function");
    }
    let mut session = json!({"instructions":instruction_parts(prefix,stable,base).join("\n")});
    if !tools.is_empty() {
        session["tools"] = Value::Array(tools);
    }
    session
}

pub(super) fn item(data: Value) -> Value {
    json!({"type":"conversation.item.create","item":data})
}

pub(in crate::models) fn encode(message: Outbound<'_>) -> Frames {
    let mut frames = Frames::default();
    match message {
        Outbound::AudioVideo { .. } | Outbound::PlaybackAck { .. } => return Frames::default(),
        Outbound::Audio(pcm) => {
            return json!({"type":"input_audio_buffer.append","audio":pcm16(pcm)}).into();
        }
        Outbound::Image(data) => {
            return item(json!({"type":"message","role":"user",
                "content":[{"type":"input_image","image_url":format!("data:image/jpeg;base64,{data}")}]})).into();
        }
        Outbound::Text(text) => frames.now.push(item(
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]}),
        )),
        Outbound::Answers { items, complete } => {
            frames.now.extend(items.into_iter().map(|answer| {
                item(json!({"type":"function_call_output","call_id":answer.id,"output":answer.output.to_string()}))
            }));
            if !complete {
                return frames;
            }
        }
        Outbound::Commit => frames.now.push(json!({"type":"input_audio_buffer.commit"})),
        Outbound::Respond => {}
        Outbound::Truncate {
            item_id,
            content_index,
            audio_end_ms,
        } => {
            return json!({"type":"conversation.item.truncate","item_id":item_id,
                "content_index":content_index,"audio_end_ms":audio_end_ms})
            .into();
        }
        Outbound::Playback { turn_id, samples } => {
            return json!({"type":"playback.ack","turn_id":turn_id,"played_samples":samples})
                .into();
        }
    }
    frames.after_screen = Some(json!({"type":"response.create"}));
    frames
}

pub(in crate::models) fn decode(
    mut value: Value,
    stale: &dyn Fn(Option<&str>) -> bool,
) -> Result<Vec<Event>, ModelError> {
    let id = value["response"]["id"]
        .as_str()
        .or_else(|| value["response_id"].as_str());
    let delta = || value["delta"].as_str().ok_or_else(invalid_response);
    let event = match value["type"].as_str().ok_or_else(invalid_response)? {
        "response.created" => Event::Started(id.map(String::from)),
        "input_audio_buffer.committed" => Event::Committed,
        "input_audio_buffer.speech_stopped" => Event::SpeechStopped,
        "input_audio_buffer.speech_started" => Event::SpeechStarted,
        "conversation.item.input_audio_transcription.completed" => {
            let text = value["transcript"]
                .as_str()
                .ok_or_else(invalid_response)?
                .into();
            return Ok(vec![
                Event::Usage(value["usage"].take()),
                Event::Transcribed(text),
            ]);
        }
        "conversation.item.input_audio_transcription.failed" => {
            return Err(ModelError::Protocol("Realtime transcription failed".into()));
        }
        "response.done" => {
            let response = &value["response"];
            let status = match response["status"].as_str() {
                Some("cancelled") => Completion::Cancelled,
                _ if stale(id) => Completion::Completed,
                Some("completed") => Completion::Completed,
                _ => Completion::Failed,
            };
            Event::Done {
                id: id.map(String::from),
                usage: value["response"]["usage"].take(),
                status,
            }
        }
        // Filter superseded payloads before decoding PCM or parsing arguments.
        _ if stale(id) => return Ok(Vec::new()),
        "engine.turn" => Event::EngineTurn(
            value["turn_id"]
                .as_str()
                .ok_or_else(invalid_response)?
                .into(),
        ),
        "playback.accepted" => Event::PlaybackAccepted(
            value["turn_id"]
                .as_str()
                .ok_or_else(invalid_response)?
                .into(),
        ),
        "response.output_audio.delta" | "response.audio.delta" => Event::Audio {
            pcm: media::pcm(delta()?)?,
            item: value["item_id"]
                .as_str()
                .zip(value["content_index"].as_u64())
                .map(|(id, index)| (id.to_owned(), index)),
        },
        "response.output_text.delta"
        | "response.output_audio_transcript.delta"
        | "response.text.delta"
        | "response.audio_transcript.delta" => Event::Text(delta()?.into()),
        _ => return Ok(Vec::new()),
    };
    Ok(vec![event])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::TaskKind,
        models::{
            brain::{MotorMode, base_instructions},
            exchange::interactive::tests::snapshot_with_memory,
        },
    };

    #[test]
    fn session_instructions_follow_motor_mode_and_session_kind() {
        let prefix = snapshot_with_memory();
        for (motor, targeting) in [
            (MotorMode::Direct, "normalized coordinates"),
            (MotorMode::Grounded, "query only"),
        ] {
            for mode in [TaskKind::Run, TaskKind::Plan, TaskKind::Guide] {
                let base = base_instructions(motor, mode, true);
                let session =
                    instructions(vec![json!({"name":"click"})], &prefix, true, Some(&base));
                let text = session["instructions"].as_str().unwrap();
                assert!(
                    text.starts_with(&base) && text.contains(targeting),
                    "{motor:?} {mode:?}"
                );
                assert_eq!(session["tools"][0]["type"], "function");
            }
        }
        let conversation = base_instructions(MotorMode::Direct, TaskKind::Run, false);
        let session = instructions(Vec::new(), &prefix, false, Some(&conversation));
        assert!(
            session["instructions"]
                .as_str()
                .unwrap()
                .starts_with(&conversation)
        );
        assert!(session.get("tools").is_none());
        let speech = instructions(Vec::new(), &prefix, false, None);
        assert_eq!(speech["instructions"], "");
        assert!(speech.get("tools").is_none());
    }

    #[test]
    fn playback_reports_have_only_dialect_fields_and_no_response_trigger() {
        for (report, expected) in [
            (
                Outbound::Truncate {
                    item_id: "a",
                    content_index: 1,
                    audio_end_ms: 22,
                },
                json!({"type":"conversation.item.truncate","item_id":"a","content_index":1,"audio_end_ms":22}),
            ),
            (
                Outbound::Playback {
                    turn_id: "t",
                    samples: 528,
                },
                json!({"type":"playback.ack","turn_id":"t","played_samples":528}),
            ),
        ] {
            let frames = encode(report);
            assert_eq!(frames.now, [expected]);
            assert_eq!(frames.after_screen, None);
        }
        let audio = decode(
            json!({"type":"response.output_audio.delta","item_id":"a",
            "content_index":1,"delta":"AQD//w=="}),
            &|_| false,
        )
        .unwrap();
        assert!(matches!(&audio[0], Event::Audio{item: Some((id,1)), ..} if id == "a"));
    }

    #[test]
    fn terminal_without_a_start_cannot_adopt_another_responses_calls() {
        let mut wire = OpenAiRealtime::default();
        wire.decode(
            json!({"type":"response.function_call_arguments.done","response_id":"old",
            "call_id":"c","name":"inspect","arguments":"{}"}),
            &|_| false,
        )
        .unwrap();
        let events = wire
            .decode(
                json!({"type":"response.done","response":{"id":"new","status":"completed"}}),
                &|_| false,
            )
            .unwrap();
        assert!(matches!(
            events[0],
            Event::Done {
                status: Completion::Completed,
                ..
            }
        ));
    }

    #[test]
    fn retired_start_does_not_erase_current_arguments() {
        let mut wire = OpenAiRealtime::default();
        let stale = |id: Option<&str>| id == Some("old");
        wire.decode(
            json!({"type":"response.function_call_arguments.done","response_id":"new",
            "call_id":"c","name":"inspect","arguments":"{}"}),
            &stale,
        )
        .unwrap();
        wire.decode(
            json!({"type":"response.created","response":{"id":"old"}}),
            &stale,
        )
        .unwrap();
        let result = wire
            .decode(
                json!({"type":"response.done","response":{"id":"new","status":"completed"}}),
                &stale,
            )
            .unwrap();
        assert!(
            matches!(&result[0], Event::Done{status:Completion::Tools(calls), ..} if calls.len()==1)
        );
    }
}
