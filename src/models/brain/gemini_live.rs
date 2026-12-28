//! Gemini Live setup, media and function response framing.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use url::Url;

use super::{
    ModelError, MotorMode, ProfileConfig, media, tools,
    transport::{Socket, Transport, invalid_response, receive_live as receive, send},
};
pub(in crate::models) use crate::models::exchange::interactive::Live;
use crate::{
    config::EpochSnapshot,
    models::{
        ContinuationTrigger, ImagePrerequisite, InteractiveCapabilities, Pcm, UsageScope,
        exchange::{
            interactive::{
                AudioPolicy, Completion, Event, Frames, InteractiveWire, Outbound, ToolCall,
                instruction_parts, negotiate,
            },
            usage::gemini_usage,
        },
    },
};

const API_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

pub(in crate::models) fn endpoint(base: &str) -> Result<Url, ModelError> {
    let mut url = super::transport::parse_endpoint(base)?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(ModelError::Config(
            "Gemini Live endpoint must use ws:// or wss://".into(),
        ));
    }
    let path = url.path().trim_end_matches('/');
    let prefix = path.strip_suffix(API_PATH).unwrap_or(path);
    url.set_path(&format!("{prefix}{API_PATH}"));
    Ok(url)
}

pub(in crate::models) fn route(profile: &ProfileConfig) -> Result<(Url, &str), ModelError> {
    let model = profile.model.as_deref().unwrap_or("gemini-4-live");
    Ok((
        endpoint(profile.endpoint_url()?)?,
        model.strip_prefix("models/").unwrap_or(model),
    ))
}

#[derive(Clone, Default)]
struct ToolTurnState {
    open: bool,
    answered: bool,
    gen_complete: bool,
}

impl ToolTurnState {
    fn reset(&mut self) {
        self.open = false;
        self.answered = false;
        self.gen_complete = false;
    }

    fn on_calls(&mut self) {
        self.open = true;
        self.answered = false;
        self.gen_complete = false;
    }

    fn on_answers(&mut self, complete: bool) {
        if self.open && complete {
            self.answered = true;
        }
    }

    fn on_output(&mut self) {
        if self.answered {
            self.reset();
        }
    }

    fn on_gen_complete(&mut self) {
        if self.open {
            self.gen_complete = true;
        }
    }

    fn take_trailing_done(&mut self) -> bool {
        let suppress = self.open && self.answered && self.gen_complete;
        self.reset();
        suppress
    }
}

#[derive(Clone)]
struct GeminiLive {
    model: String,
    stable_prefix: bool,
    generation_config: Value,
    // None once output transcription owns the current turn.
    fallback: Option<String>,
    tool_turn: ToolTurnState,
    // Latest image uploaded during an open tool call; attached to the final
    // functionResponse.parts so live post-action frames are visible in-turn.
    pending_tool_image: Option<String>,
    pace_pointing: bool,
}

/// Only `original` leaves the resolution up to Gemini Live.
pub(in crate::models) fn generation_config(vision: media::Vision) -> Result<Value, ModelError> {
    let mut config = json!({"responseModalities":["AUDIO"]});
    match vision.validate()?.image_detail.as_str() {
        "low" => config["mediaResolution"] = json!("MEDIA_RESOLUTION_LOW"),
        "original" => {}
        "auto" | "high" => config["mediaResolution"] = json!("MEDIA_RESOLUTION_HIGH"),
        _ => unreachable!("validated vision detail"),
    }
    Ok(config)
}

impl GeminiLive {
    fn request(
        &self,
        prefix: &EpochSnapshot,
        tools: Option<Vec<Value>>,
        base: Option<&str>,
    ) -> Value {
        let mut setup = json!({
            "model":self.model, "generationConfig":self.generation_config,
            "inputAudioTranscription":{}, "outputAudioTranscription":{}
        });
        // A Brain can receive video even when its tool list is empty.
        if tools.is_some() {
            setup["contextWindowCompression"] = json!({"slidingWindow":{}});
        }
        let parts: Vec<_> = instruction_parts(prefix, self.stable_prefix, base)
            .into_iter()
            .map(|text| json!({"text":text}))
            .collect();
        if !parts.is_empty() {
            setup["systemInstruction"] = json!({"parts":parts});
        }
        if let Some(tools) = tools.filter(|list| !list.is_empty()) {
            setup["tools"] = json!([{"functionDeclarations":gemini_declarations(tools)}]);
        }
        setup
    }
}

impl Live {
    pub(in crate::models) fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
    ) -> Result<Self, ModelError> {
        Self::with_motor(
            profile,
            key,
            MotorMode::Unspecified,
            media::Vision::default(),
        )
    }

    pub(in crate::models) fn with_motor(
        profile: &ProfileConfig,
        key: Option<&str>,
        motor: MotorMode,
        vision: media::Vision,
    ) -> Result<Self, ModelError> {
        let (url, model) = route(profile)?;
        let transport = Transport::new(url.as_str(), key, "x-goog-api-key")?;
        let wire = GeminiLive {
            model: format!("models/{model}"),
            stable_prefix: profile
                .cache
                .as_ref()
                .is_some_and(|c| c.gemini_prefix == Some(true)),
            fallback: Some(String::new()),
            generation_config: super::gemini_http::generation_config(profile, Some(vision))?,
            tool_turn: ToolTurnState::default(),
            pending_tool_image: None,
            pace_pointing: false,
        };
        Ok(Self::with_wire(transport, wire, motor, false, profile))
    }
}

fn gemini_declarations(mut tools: Vec<Value>) -> Vec<Value> {
    for decl in &mut tools {
        tools::strip_additional_properties(decl);
    }
    tools
}

impl InteractiveWire for GeminiLive {
    fn setup<'a>(
        &'a mut self,
        socket: &'a mut Socket,
        prefix: &'a EpochSnapshot,
        tools: Option<Vec<Value>>,
        base: Option<&'a str>,
    ) -> crate::models::wire::Setup<'a> {
        Box::pin(async move {
            let brain = tools.is_some();
            let setup = self.request(prefix, tools, base);
            send(socket, json!({"setup":setup})).await?;
            let ack = receive(socket)
                .await
                .map_err(|error| {
                    let what = if brain {
                        "Gemini Live setup with contextWindowCompression failed"
                    } else {
                        "Gemini Live setup failed"
                    };
                    match error {
                        ModelError::Rpc { code, message } => ModelError::Rpc {
                            code,
                            message: format!("{what}: {message}"),
                        },
                        ModelError::Protocol(message) => {
                            ModelError::Protocol(format!("{what}: {message}"))
                        }
                        other => other,
                    }
                })?
                .ok_or_else(|| ModelError::Transport("Gemini Live closed during setup".into()))?;
            let complete = &ack["setupComplete"];
            if !complete.is_object() {
                return Err(ModelError::Protocol(
                    "Gemini Live setup failed: expected setupComplete".into(),
                ));
            }
            // Default scene cadence is independent of short-lived pointing
            // and clear edges. An explicit server ceiling applies to both.
            self.pace_pointing = complete["capabilities"].get("max_fps").is_some();
            let mut session = negotiate(
                complete,
                InteractiveCapabilities {
                    audio_input: true,
                    audio_output: true,
                    vision: brain,
                    max_fps: brain.then_some(1),
                    tools: setup.get("tools").is_some(),
                    image_prerequisite: brain.then_some(ImagePrerequisite::None),
                    continuation: brain.then_some(ContinuationTrigger::ToolResponse),
                    usage: UsageScope::Live,
                    context_window_compression: brain,
                    ..Default::default()
                },
            )?;
            let caps = &mut session.capabilities;
            caps.resume = false;
            if brain
                && (!caps.context_window_compression
                    || complete["contextWindowCompression"] == false
                    || complete["capabilities"]["contextWindowCompression"] == false)
            {
                return Err(ModelError::Config(
                    "Gemini Live requires contextWindowCompression for audio and video".into(),
                ));
            }
            Ok(session)
        })
    }

    fn pace_pointing(&self) -> bool {
        self.pace_pointing
    }

    fn audio_policy(&self) -> AudioPolicy {
        AudioPolicy::Continuous
    }

    fn encode(&mut self, message: Outbound<'_>) -> Frames {
        match message {
            Outbound::Text(text) => {
                self.tool_turn.reset();
                self.pending_tool_image = None;
                return Frames {
                    now: Vec::new(),
                    after_screen: Some(json!({"realtimeInput":{"text":text}})),
                };
            }
            Outbound::Audio(pcm) => {
                let bytes: Vec<_> = pcm.into_iter().flat_map(i16::to_le_bytes).collect();
                json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":STANDARD.encode(bytes)}}})
            }
            Outbound::Image(data) => {
                if self.tool_turn.open {
                    self.pending_tool_image = Some(data.to_owned());
                }
                json!({"clientContent":{"turns":[{"role":"user","parts":[{"inlineData":{"mimeType":"image/jpeg","data":data}}]}],"turnComplete":false}})
            }
            Outbound::Commit => json!({"realtimeInput":{"audioStreamEnd":true}}),
            Outbound::Answers { items, complete } => {
                self.tool_turn.on_answers(complete);
                let mut attached_image = complete
                    .then(|| self.pending_tool_image.take())
                    .flatten();
                let len = items.len();
                let responses: Vec<_> = items
                    .into_iter()
                    .enumerate()
                    .map(|(idx, answer)| {
                        let response = if answer.correction {
                            answer.output
                        } else {
                            json!({"result":answer.output})
                        };
                        let mut entry =
                            json!({"id":answer.id,"name":answer.name,"response":response});
                        if idx + 1 == len
                            && !answer.correction
                            && let Some(data) = attached_image.take()
                        {
                            entry["parts"] =
                                json!([{"inlineData":{"mimeType":"image/jpeg","data":data}}]);
                        }
                        entry
                    })
                    .collect();
                json!({"toolResponse":{"functionResponses":responses}})
            }
            Outbound::Respond => unreachable!("Gemini generates its own response"),
            Outbound::AudioVideo { .. } | Outbound::PlaybackAck { .. }
            | Outbound::Playback { .. } | Outbound::Truncate { .. } => return Frames::default(),
        }.into()
    }

    fn decode(
        &mut self,
        value: Value,
        stale: &dyn Fn(Option<&str>) -> bool,
    ) -> Result<Vec<Event>, ModelError> {
        let mut events = Vec::new();
        if let Some(notice) = value.get("goAway") {
            if !notice.is_object() {
                return Err(invalid_response());
            }
            events.push(Event::GoAway);
        }
        if let Some(usage) = value.get("usageMetadata") {
            events.push(Event::Usage(gemini_usage(usage)));
        }
        let content = &value["serverContent"];
        let eligible = content["interrupted"] != true && !stale(None);
        if content["interrupted"] == true {
            self.fallback = Some(String::new());
            self.tool_turn.reset();
            self.pending_tool_image = None;
            events.push(Event::Interrupted);
        }
        let withdrawn = value["toolCallCancellation"]["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|id| id.as_str().map(String::from).ok_or_else(invalid_response))
            .collect::<Result<Vec<_>, _>>()?;
        let mut calls = Vec::new();
        if eligible && let Some(call) = value.get("toolCall") {
            for call in call["functionCalls"]
                .as_array()
                .filter(|calls| !calls.is_empty())
                .ok_or_else(|| {
                    ModelError::Protocol("Expected a nonempty functionCalls array".into())
                })?
            {
                let id = call["id"].as_str().unwrap_or_default();
                if withdrawn.iter().any(|old| old == id) {
                    continue;
                }
                calls.push(ToolCall {
                    id: id.into(),
                    name: call["name"].as_str().unwrap_or_default().into(),
                    args: Ok(if call["name"] == "save_screenshot" {
                        call["args"].clone()
                    } else {
                        call.get("args")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                    }),
                });
            }
        }
        if !withdrawn.is_empty() {
            events.push(Event::Withdraw(withdrawn));
        }
        if !calls.is_empty() {
            self.tool_turn.on_calls();
            self.pending_tool_image = None;
            events.push(Event::Calls(calls));
        }
        if let Some(text) = content["inputTranscription"]["text"].as_str() {
            events.push(Event::Transcript(text.into()));
        }
        if content["inputTranscription"]["finished"] == true && content["interrupted"] != true {
            events.push(Event::Committed);
        }
        if eligible {
            for part in content["modelTurn"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if part["thought"] == true {
                    continue;
                }
                if let Some(data) = part.get("inlineData") {
                    self.tool_turn.on_output();
                    events.push(Event::Audio {
                        pcm: decode_audio(data)?,
                        item: None,
                    });
                }
                if let Some(text) = part["text"].as_str().filter(|text| !text.is_empty())
                    && let Some(fallback) = &mut self.fallback
                {
                    self.tool_turn.on_output();
                    fallback.push_str(text);
                    if content["turnComplete"] != true {
                        events.push(Event::Progress);
                    }
                }
            }
            if let Some(text) = content["outputTranscription"]["text"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                self.fallback = None;
                self.tool_turn.on_output();
                events.push(Event::Text(text.into()));
            }
            if content["generationComplete"] == true {
                self.tool_turn.on_gen_complete();
            }
        }
        if content["turnComplete"] == true {
            let mut emitted_text = false;
            if let Some(text) = self.fallback.replace(String::new())
                && eligible
                && !text.is_empty()
            {
                emitted_text = true;
                events.push(Event::Text(text));
            }
            if emitted_text || !eligible || !self.tool_turn.take_trailing_done() {
                self.tool_turn.reset();
                self.pending_tool_image = None;
                events.push(Event::Done {
                    id: None,
                    usage: Value::Null,
                    status: Completion::Completed,
                });
            } else {
                self.pending_tool_image = None;
            }
        }
        Ok(events)
    }

    fn interrupted(&mut self) {
        self.fallback = Some(String::new());
        self.tool_turn.reset();
        self.pending_tool_image = None;
    }
}

fn is_pcm_24k(mime: &str) -> bool {
    let mut parts = mime.split(';');
    let Some(kind) = parts.next() else {
        return false;
    };
    if !kind.trim().eq_ignore_ascii_case("audio/pcm") {
        return false;
    }
    for param in parts {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        let Some((key, value)) = param.split_once('=') else {
            return false;
        };
        if !key.trim().eq_ignore_ascii_case("rate") || value.trim() != "24000" {
            return false;
        }
    }
    true
}

fn decode_audio(data: &Value) -> Result<Pcm, ModelError> {
    let mime = data["mimeType"].as_str().ok_or_else(invalid_response)?;
    if !is_pcm_24k(mime) {
        return Err(ModelError::Protocol("Expected 24 kHz PCM audio".into()));
    }
    media::pcm(data["data"].as_str().ok_or_else(invalid_response)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::TaskKind,
        models::brain::{base_instructions, history},
    };

    #[tokio::test]
    async fn live_setup_and_http_requests_share_sampling_and_thinking() {
        use crate::models::{
            Brain, BrainInput,
            brain::gemini_http::GeminiHttp,
            exchange::{
                http_reply,
                interactive::tests::{ctx, read, stream_client, write},
            },
        };
        use futures::{StreamExt, TryStreamExt, stream};
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        for (thinking, thinking_budget, effort, expected) in [
            (Some(false), None, None, json!({"thinkingBudget":0})),
            (None, None, Some("none"), json!({"thinkingBudget":0})),
            (
                Some(false),
                None,
                Some("minimal"),
                json!({"thinkingLevel":"MINIMAL"}),
            ),
            (None, Some(512), None, json!({"thinkingBudget":512})),
            (
                None,
                None,
                Some("minimal"),
                json!({"thinkingLevel":"MINIMAL"}),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut profile = ProfileConfig {
                endpoint: Some(format!("http://{addr}")),
                model: Some("test".into()),
                temperature: Some(0.25),
                top_p: Some(0.75),
                thinking,
                thinking_budget,
                reasoning_effort: effort.map(String::from),
                ..Default::default()
            };
            let http = GeminiHttp::new(&profile, None, MotorMode::Direct, media::Vision::default())
                .unwrap();
            let input = stream::iter([BrainInput::Text("test".into())]).boxed();
            let records = [json!({"candidates":[{"content":{"parts":[{"text":"ok"}]}}]})];
            let (result, body) = tokio::join!(
                http.open(ctx(), input).try_collect::<Vec<_>>(),
                http_reply(&listener, &records)
            );
            result.unwrap();
            assert_eq!(
                body["generationConfig"],
                json!({
                    "temperature":0.25, "topP":0.75, "thinkingConfig":expected
                })
            );

            profile.endpoint = Some(format!("ws://{addr}"));
            let live = Live::new(&profile, None).unwrap();
            let (_input, _events) = stream_client(&live);
            let mut socket = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            let setup = read(&mut socket).await["setup"].take();
            let mut shared = body["generationConfig"].clone();
            shared["responseModalities"] = json!(["AUDIO"]);
            shared["mediaResolution"] = json!("MEDIA_RESOLUTION_HIGH");
            assert_eq!(setup["generationConfig"], shared);
            assert_eq!(
                setup["contextWindowCompression"],
                json!({"slidingWindow":{}})
            );
            assert!(setup.get("sessionResumption").is_none());
            write(&mut socket, json!({"setupComplete":{}})).await;
        }
    }

    fn pcm(mime: &str, bytes: &[u8]) -> Value {
        json!({ "mimeType": mime, "data": STANDARD.encode(bytes) })
    }

    #[test]
    fn spoken_transcript_wins_across_packets_and_thought_media_is_private() {
        let mut wire = GeminiLive {
            model: "models/live".into(),
            stable_prefix: false,
            fallback: Some(String::new()),
            generation_config: json!({}),
            tool_turn: ToolTurnState::default(),
            pending_tool_image: None,
            pace_pointing: false,
        };
        let mut text = String::new();
        for content in [
            json!({"modelTurn":{"parts":[{"thought":true,"text":"private","inlineData":pcm("audio/pcm", &[1,0])},{"text":"draft"}]}}),
            json!({"modelTurn":{"parts":[{"text":"same"}]},"outputTranscription":{"text":"spoken"}}),
            json!({"modelTurn":{"parts":[{"text":"duplicate"}]},"turnComplete":true}),
        ] {
            for event in wire
                .decode(json!({"serverContent":content}), &|_| false)
                .unwrap()
            {
                match event {
                    Event::Text(delta) => text.push_str(&delta),
                    Event::Audio { .. } => panic!("thought audio leaked"),
                    _ => {}
                }
            }
        }
        assert_eq!(text, "spoken");
        let events = wire.decode(json!({"serverContent":{"modelTurn":{"parts":[{"text":"fallback"}]},"turnComplete":true}}), &|_| false).unwrap();
        assert!(
            matches!(&events[..], [Event::Text(text), Event::Done { .. }] if text == "fallback")
        );
    }

    #[test]
    fn withdrawal_precedes_new_calls_and_suppresses_the_same_id() {
        let mut wire = GeminiLive {
            model: "models/live".into(),
            stable_prefix: false,
            fallback: Some(String::new()),
            generation_config: json!({}),
            tool_turn: ToolTurnState::default(),
            pending_tool_image: None,
            pace_pointing: false,
        };
        let events = wire.decode(json!({
            "toolCallCancellation":{"ids":["old"]},
            "toolCall":{"functionCalls":[{"id":"old","name":"click"},{"id":"new","name":"inspect"}]}
        }), &|_| false).unwrap();
        assert!(
            matches!(&events[..], [Event::Withdraw(ids), Event::Calls(calls)] if ids == &["old"] && calls.len()==1 && calls[0].id=="new")
        );
    }

    #[test]
    fn tool_free_brain_keeps_instructions_but_speech_never_receives_them() {
        let wire = GeminiLive {
            model: "models/live".into(),
            stable_prefix: false,
            fallback: Some(String::new()),
            generation_config: generation_config(media::Vision::default()).unwrap(),
            tool_turn: ToolTurnState::default(),
            pending_tool_image: None,
            pace_pointing: false,
        };
        let prefix = EpochSnapshot {
            task_kind: TaskKind::Guide,
            anchors: Default::default(),
            summary: "previous turn".into(),
            memory: None,
        };
        let base = base_instructions(MotorMode::Direct, prefix.task_kind, false);
        let brain = wire.request(&prefix, Some(Vec::new()), Some(&base));
        let speech = wire.request(&prefix, None, None);
        assert!(
            brain["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("previous turn")
        );
        assert!(speech.get("systemInstruction").is_none());
        assert!(brain.get("tools").is_none() && speech.get("tools").is_none());
        assert_eq!(
            brain["contextWindowCompression"],
            json!({"slidingWindow":{}})
        );
        assert!(speech.get("contextWindowCompression").is_none());
        assert!(speech.get("sessionResumption").is_none());
    }

    #[test]
    fn audio_is_little_endian_16_bit_samples_in_order() {
        let bytes = [0x01, 0x00, 0xff, 0xff, 0x00, 0x80, 0xff, 0x7f];
        for mime in ["audio/pcm;rate=24000", "audio/pcm"] {
            let samples = decode_audio(&pcm(mime, &bytes)).unwrap();
            assert_eq!(samples, [1, -1, i16::MIN, i16::MAX]);
        }
        assert!(decode_audio(&pcm("audio/pcm", &[])).unwrap().is_empty());
    }

    #[test]
    fn a_half_sample_is_rejected_instead_of_silently_dropped() {
        for len in [1, 3, 101] {
            assert!(
                decode_audio(&pcm("audio/pcm", &vec![0; len])).is_err(),
                "{len}"
            );
        }
    }

    #[test]
    fn other_formats_and_malformed_events_are_protocol_errors() {
        let bad = [
            pcm("audio/pcm;rate=16000", &[0, 0]),
            json!({ "data": "AAA=" }),
            json!({ "mimeType": "audio/pcm" }),
            json!({ "mimeType": "audio/pcm", "data": "not base64!" }),
        ];
        for data in bad {
            assert!(
                matches!(decode_audio(&data), Err(ModelError::Protocol(_))),
                "{data}"
            );
        }
    }

    #[test]
    fn gemini_declarations_omit_additional_properties_across_modes() {
        fn has_additional_properties(value: &Value) -> bool {
            match value {
                Value::Object(map) => {
                    map.contains_key("additionalProperties")
                        || map.values().any(has_additional_properties)
                }
                Value::Array(items) => items.iter().any(has_additional_properties),
                _ => false,
            }
        }

        for motor in [
            super::super::MotorMode::Direct,
            super::super::MotorMode::Grounded,
            super::super::MotorMode::Unspecified,
        ] {
            for mode in [TaskKind::Run, TaskKind::Plan, TaskKind::Guide] {
                let decls =
                    gemini_declarations(history::declarations_for_mode(motor, mode, true, true));
                assert!(!decls.is_empty());
                for decl in &decls {
                    assert!(
                        !has_additional_properties(decl),
                        "unexpected additionalProperties in Gemini declaration {motor:?}/{mode:?}: {decl}"
                    );
                }
            }
        }
    }

    #[test]
    fn decode_audio_accepts_spaced_and_case_insensitive_24k_pcm_mime() {
        let bytes = [0x01, 0x00, 0xff, 0xff];
        for mime in [
            "audio/pcm; rate=24000",
            "Audio/PCM; RATE=24000",
            "audio/pcm; rate = 24000",
        ] {
            let samples = decode_audio(&pcm(mime, &bytes)).unwrap();
            assert_eq!(samples, [1, -1], "{mime}");
        }
        for bad in [
            "audio/pcm; rate=16000",
            "audio/pcm; rate=24000; channels=2",
            "audio/wav; rate=24000",
        ] {
            assert!(
                matches!(
                    decode_audio(&pcm(bad, &bytes)),
                    Err(ModelError::Protocol(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn decode_treats_null_tool_call_args_as_empty_object() {
        let mut wire = GeminiLive {
            model: "models/gemini-4-live".into(),
            stable_prefix: false,
            fallback: Some(String::new()),
            generation_config: generation_config(media::Vision::default()).unwrap(),
            tool_turn: ToolTurnState::default(),
            pending_tool_image: None,
            pace_pointing: false,
        };
        let events = wire
            .decode(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "c1", "name": "clear", "args": null}
                        ]
                    }
                }),
                &|_| false,
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::Calls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "c1");
                assert_eq!(calls[0].name, "clear");
                assert_eq!(calls[0].args.as_ref().unwrap(), &json!({}));
            }
            _ => panic!("expected tool call event"),
        }
    }

    #[test]
    fn setup_sends_instructions_by_session_kind_and_mode() {
        let wire = GeminiLive {
            model: "models/gemini-4-live".into(),
            stable_prefix: true,
            fallback: Some(String::new()),
            generation_config: generation_config(media::Vision::default()).unwrap(),
            tool_turn: ToolTurnState::default(),
            pending_tool_image: None,
            pace_pointing: false,
        };
        let prefix = crate::models::exchange::interactive::tests::snapshot_with_memory();
        let instructions = |setup: &Value| {
            setup["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .map(str::to_owned)
        };
        for motor in [MotorMode::Direct, MotorMode::Grounded] {
            for mode in [TaskKind::Run, TaskKind::Plan, TaskKind::Guide] {
                let base = base_instructions(motor, mode, true);
                let setup = wire.request(&prefix, Some(vec![json!({"name":"click"})]), Some(&base));
                let text = instructions(&setup).unwrap();
                assert!(text.starts_with(&base), "{motor:?} {mode:?}");
                assert!(text.contains("Reference data only"), "{motor:?} {mode:?}");
                assert!(setup["tools"].is_array());
            }
        }
        // A conversational Brain without tools still gets instructions.
        let base = base_instructions(MotorMode::Direct, TaskKind::Run, false);
        let setup = wire.request(&prefix, Some(Vec::new()), Some(&base));
        assert!(instructions(&setup).unwrap().starts_with(&base));
        assert!(setup.get("tools").is_none());
        // A transcription-only session gets no instructions and no memory.
        let setup = wire.request(&prefix, None, None);
        assert!(setup.get("systemInstruction").is_none());
        assert!(setup.get("tools").is_none());
        assert!(!setup.to_string().contains("remember this"));
    }

    #[test]
    fn vision_detail_defaults_to_high_and_omits_original() {
        let config = |detail: &str| {
            generation_config(media::Vision {
                image_detail: detail.into(),
                ..Default::default()
            })
        };
        for detail in ["auto", "high"] {
            assert_eq!(
                config(detail).unwrap(),
                json!({"responseModalities":["AUDIO"],"mediaResolution":"MEDIA_RESOLUTION_HIGH"})
            );
        }
        assert_eq!(
            config("low").unwrap()["mediaResolution"],
            "MEDIA_RESOLUTION_LOW"
        );
        assert_eq!(
            config("original").unwrap(),
            json!({"responseModalities":["AUDIO"]})
        );
        assert!(matches!(config("invalid"), Err(ModelError::Config(_))));
    }

    #[test]
    fn fast_tool_response_suppresses_only_the_tool_turns_trailing_turn_complete() {
        use crate::models::exchange::interactive::Answer;

        let new_wire = || GeminiLive {
            model: "models/gemini-4-live".into(),
            stable_prefix: false,
            fallback: Some(String::new()),
            generation_config: json!({}),
            tool_turn: ToolTurnState::default(),
            pending_tool_image: None,
            pace_pointing: false,
        };
        let call = |id: &str, name: &str| json!({"toolCall":{"functionCalls":[{"id":id,"name":name,"args":{}}]}});
        let answer = |wire: &mut GeminiLive, id: &str, name: &str, complete: bool| {
            let _ = wire.encode(Outbound::Answers {
                items: vec![Answer {
                    id,
                    name,
                    output: json!({"status":"executed"}),
                    correction: false,
                }],
                complete,
            });
        };
        let has_done = |events: &[Event]| events.iter().any(|e| matches!(e, Event::Done { .. }));

        // (i) toolCall -> Answers(complete=true) -> generationComplete -> turnComplete + usageMetadata
        let mut wire = new_wire();
        assert!(!has_done(
            &wire.decode(call("c1", "inspect"), &|_| false).unwrap()
        ));
        answer(&mut wire, "c1", "inspect", true);
        assert!(!has_done(
            &wire
                .decode(
                    json!({"serverContent":{"generationComplete":true}}),
                    &|_| false
                )
                .unwrap()
        ));
        let trailing = wire
            .decode(
                json!({
                    "serverContent":{"turnComplete":true},
                    "usageMetadata":{"promptTokenCount":10,"responseTokenCount":5}
                }),
                &|_| false,
            )
            .unwrap();
        assert!(trailing.iter().any(|e| matches!(e, Event::Usage(_))));
        assert!(!has_done(&trailing));

        // (ii) follow-up toolCall -> Answers(complete=true) -> combined generationComplete + turnComplete
        assert!(!has_done(
            &wire.decode(call("c2", "click"), &|_| false).unwrap()
        ));
        answer(&mut wire, "c2", "click", true);
        let combined = wire
            .decode(
                json!({"serverContent":{"generationComplete":true,"turnComplete":true}}),
                &|_| false,
            )
            .unwrap();
        assert!(!has_done(&combined));

        // (iii) follow-up audio + outputTranscription + generationComplete + turnComplete -> Done emitted
        let spoken = wire
            .decode(
                json!({
                    "serverContent":{
                        "modelTurn":{"parts":[{"inlineData":pcm("audio/pcm;rate=24000", &[1, 0])}]},
                        "outputTranscription":{"text":"Done."}
                    }
                }),
                &|_| false,
            )
            .unwrap();
        assert!(spoken.iter().any(|e| matches!(e, Event::Audio { .. })));
        assert!(spoken.iter().any(|e| matches!(e, Event::Text(_))));
        assert!(!has_done(
            &wire
                .decode(
                    json!({"serverContent":{"generationComplete":true}}),
                    &|_| false
                )
                .unwrap()
        ));
        assert!(has_done(
            &wire
                .decode(json!({"serverContent":{"turnComplete":true}}), &|_| false)
                .unwrap()
        ));

        // (iv) silent follow-up generationComplete + turnComplete -> Done emitted
        assert!(!has_done(
            &wire.decode(call("c3", "inspect"), &|_| false).unwrap()
        ));
        answer(&mut wire, "c3", "inspect", true);
        assert!(!has_done(
            &wire
                .decode(
                    json!({"serverContent":{"generationComplete":true,"turnComplete":true}}),
                    &|_| false
                )
                .unwrap()
        ));
        assert!(has_done(
            &wire
                .decode(
                    json!({"serverContent":{"generationComplete":true,"turnComplete":true}}),
                    &|_| false
                )
                .unwrap()
        ));

        // (v) mock without generationComplete: toolCall -> Answers -> turnComplete -> Done emitted
        let mut wire = new_wire();
        assert!(!has_done(
            &wire.decode(call("c4", "inspect"), &|_| false).unwrap()
        ));
        answer(&mut wire, "c4", "inspect", true);
        assert!(has_done(
            &wire
                .decode(json!({"serverContent":{"turnComplete":true}}), &|_| false)
                .unwrap()
        ));

        // (vi) partial batch (complete=false) does not suppress Done
        let mut wire = new_wire();
        assert!(!has_done(
            &wire.decode(call("c5", "inspect"), &|_| false).unwrap()
        ));
        answer(&mut wire, "c5", "inspect", false);
        assert!(has_done(
            &wire
                .decode(
                    json!({"serverContent":{"generationComplete":true,"turnComplete":true}}),
                    &|_| false
                )
                .unwrap()
        ));
    }

    #[test]
    fn gemini_live_encodes_images_as_client_content_and_attaches_tool_frame_once() {
        use crate::models::exchange::interactive::Answer;

        let new_wire = || GeminiLive {
            model: "models/gemini-4-live".into(),
            stable_prefix: false,
            fallback: Some(String::new()),
            generation_config: json!({}),
            tool_turn: ToolTurnState::default(),
            pending_tool_image: None,
            pace_pointing: false,
        };

        let mut wire = new_wire();
        let text_frames = wire.encode(Outbound::Text("hello"));
        assert!(text_frames.now.is_empty());
        assert_eq!(
            text_frames.after_screen,
            Some(json!({"realtimeInput":{"text":"hello"}}))
        );

        let img_frames = wire.encode(Outbound::Image("img0"));
        assert_eq!(img_frames.after_screen, None);
        assert_eq!(
            img_frames.now,
            vec![json!({
                "clientContent": {
                    "turns": [{"role":"user","parts":[{"inlineData":{"mimeType":"image/jpeg","data":"img0"}}]}],
                    "turnComplete": false
                }
            })]
        );
        assert!(wire.pending_tool_image.is_none());

        // Inside an open tool turn, the uploaded image is attached once to the final non-correction response.
        wire.decode(
            json!({"toolCall":{"functionCalls":[{"id":"c1","name":"click","args":{}}]}}),
            &|_| false,
        )
        .unwrap();
        let _ = wire.encode(Outbound::Image("img1"));
        assert_eq!(wire.pending_tool_image.as_deref(), Some("img1"));
        let answers = wire.encode(Outbound::Answers {
            items: vec![Answer {
                id: "c1",
                name: "click",
                output: json!({"status":"verified"}),
                correction: false,
            }],
            complete: true,
        });
        assert_eq!(
            answers.now[0]["toolResponse"]["functionResponses"][0]["parts"][0]["inlineData"]["data"],
            "img1"
        );
        assert!(wire.pending_tool_image.is_none());

        // Interrupted and new tool calls discard any unattached pending image.
        wire.decode(
            json!({"toolCall":{"functionCalls":[{"id":"c2","name":"wait","args":{}}]}}),
            &|_| false,
        )
        .unwrap();
        let _ = wire.encode(Outbound::Image("stale"));
        wire.interrupted();
        assert!(wire.pending_tool_image.is_none());

        wire.decode(
            json!({"toolCall":{"functionCalls":[{"id":"c3","name":"wait","args":{}}]}}),
            &|_| false,
        )
        .unwrap();
        let _ = wire.encode(Outbound::Image("old_call"));
        wire.decode(
            json!({"toolCall":{"functionCalls":[{"id":"c4","name":"wait","args":{}}]}}),
            &|_| false,
        )
        .unwrap();
        assert!(wire.pending_tool_image.is_none());
    }
}
