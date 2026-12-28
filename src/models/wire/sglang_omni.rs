//! SGLang-Omni session protocol over the shared realtime transport.
use futures::future::BoxFuture;
use serde_json::{Value, json};

use super::realtime::{self, AudioCodec, pcm_format};
use crate::{
    config::EpochSnapshot,
    models::{
        AudioEncoding, AudioFormat, ContinuationTrigger, ImagePrerequisite,
        InteractiveCapabilities, ModelError, ProfileConfig, UsageScope,
        brain::{
            MotorMode,
            transport::{Socket, Transport, invalid_response, receive_live, send},
        },
        exchange::interactive::{
            AudioPolicy, Event, Frames, InteractiveWire, Live, Outbound, ToolCall, negotiate,
            tools_permitted,
        },
    },
};

pub(in crate::models) fn client(
    profile: &ProfileConfig,
    key: Option<&str>,
    motor: MotorMode,
) -> Result<Live, ModelError> {
    let wire = SglangOmni {
        model: profile.model.clone(),
        granted: Value::Null,
        audio: AudioCodec::new(AudioFormat::PCM16_16K_MONO, AudioFormat::PCM16_24K_MONO),
        capture_samples: 0,
        sequence: 0,
        last_frame_ms: None,
    };
    Ok(Live::with_wire(
        Transport::realtime(realtime::route(profile)?, key)?,
        wire,
        motor,
        true,
        profile,
    ))
}

#[derive(Clone)]
struct SglangOmni {
    model: Option<String>,
    granted: Value,
    audio: AudioCodec,
    capture_samples: u64,
    sequence: u64,
    last_frame_ms: Option<u64>,
}

fn event(mut packet: Value) -> Value {
    packet["event_id"] = json!(uuid::Uuid::new_v4());
    packet
}

fn contains(list: &Value, name: &str) -> bool {
    list.as_array()
        .is_some_and(|items| items.iter().any(|item| item == name))
}

fn format(rate: u32) -> Value {
    json!({"type":"audio/pcm","rate":rate})
}

impl SglangOmni {
    fn check_model(&self, config: &Value) -> Result<(), ModelError> {
        if let Some(model) = &self.model
            && config.get("model").is_some_and(|name| name != model)
        {
            return Err(ModelError::Protocol(
                "Unexpected SGLang session model".into(),
            ));
        }
        Ok(())
    }

    fn update_grant(&mut self, granted: &Value) -> Result<(), ModelError> {
        for (field, audio) in [
            ("input_audio_format", self.audio.input),
            ("output_audio_format", self.audio.output),
        ] {
            if let Some(value) = granted.get(field)
                && pcm_format(value)? != audio
            {
                return Err(ModelError::Protocol(
                    "SGLang audio format changed during setup".into(),
                ));
            }
        }
        if let Some(fields) = granted.as_object() {
            for (name, value) in fields {
                if name == "function_names" {
                    if let Some(list) = self.granted[name].as_array_mut() {
                        list.retain(|entry| entry.as_str().is_some_and(|s| contains(value, s)));
                    }
                } else {
                    self.granted[name] = value.clone();
                }
            }
        }
        Ok(())
    }
}

impl InteractiveWire for SglangOmni {
    fn preflight<'a>(
        &'a mut self,
        transport: &'a Transport,
    ) -> BoxFuture<'a, Result<(), ModelError>> {
        Box::pin(async move {
            let reply = transport.realtime_capabilities().await?;
            let info = reply.get("capabilities").unwrap_or(&reply);
            self.check_model(info)?;
            let input = pcm_format(&info["input_audio_format"])?;
            let output = pcm_format(&info["output_audio_format"])?;
            if input.encoding != AudioEncoding::Pcm16Le || output.encoding != AudioEncoding::Pcm16Le
            {
                return Err(ModelError::Protocol("SGLang requires mono PCM16".into()));
            }
            self.audio = AudioCodec::new(input, output);
            self.granted = info.clone();
            Ok(())
        })
    }

    fn allows_tool(&self, name: &str) -> bool {
        tools_permitted(&self.granted) && contains(&self.granted["function_names"], name)
    }

    fn setup<'a>(
        &'a mut self,
        socket: &'a mut Socket,
        prefix: &'a EpochSnapshot,
        tools: Option<Vec<Value>>,
        base: Option<&'a str>,
    ) -> super::Setup<'a> {
        Box::pin(async move {
            let initial = receive_live(socket).await?.ok_or_else(invalid_response)?;
            if initial["type"] != "session.created" {
                return Err(invalid_response());
            }
            self.check_model(&initial["session"])?;
            self.update_grant(&initial["session"]["sglang"]["granted"])?;
            let mut tools = tools.unwrap_or_default();
            tools.retain(|tool| {
                tool["name"]
                    .as_str()
                    .is_some_and(|name| self.allows_tool(name))
            });
            let declared = !tools.is_empty() && tools_permitted(&initial["session"]);
            if let Some(names) = self.granted["function_names"].as_array_mut() {
                names.retain(|name| tools.iter().any(|tool| tool["name"] == *name));
            }
            let mut config = realtime::instructions(tools, prefix, true, base);
            if !declared {
                realtime::remove_tools(&mut config);
            }
            config["type"] = json!("realtime");
            if let Some(model) = &self.model {
                config["model"] = json!(model);
            }
            config["audio"] = json!({
                "input":{"format":format(self.audio.input.sample_rate_hz)},
                "output":{"format":format(self.audio.output.sample_rate_hz)}
            });
            let turn = &self.granted["turn_control"];
            if contains(turn, "server_vad") {
                config["audio"]["input"]["turn_detection"] = json!({"type":"server_vad"});
            }
            let update = event(json!({"type":"session.update","session":config}));
            let event_id = update["event_id"].clone();
            send(socket, update).await?;
            let ack = receive_live(socket).await?.ok_or_else(invalid_response)?;
            let session = &ack["session"];
            if ack["type"] != "session.updated"
                || !session.is_object()
                || ack.get("client_event_id").is_some_and(|id| *id != event_id)
                || initial["session"]["id"]
                    .as_str()
                    .is_some_and(|id| session["id"] != id)
            {
                return Err(invalid_response());
            }
            self.check_model(session)?;
            for (direction, audio) in [("input", self.audio.input), ("output", self.audio.output)] {
                if let Some(f) = session["audio"][direction].get("format")
                    && pcm_format(f)? != audio
                {
                    return Err(invalid_response());
                }
            }
            self.update_grant(&session["sglang"]["granted"])?;
            let caps = &self.granted;
            let fps = caps["input_image_format"]["max_frames_per_unit"]
                .as_u64()
                .map(|frames| {
                    let ms = caps["native_unit_ms"].as_u64().unwrap_or(1000).max(1);
                    (frames.saturating_mul(1000) / ms).clamp(1, 15) as u8
                });
            let input = &caps["input_modalities"];
            let output = &caps["output_modalities"];
            let tools = declared
                && tools_permitted(caps)
                && caps["function_names"]
                    .as_array()
                    .is_some_and(|list| !list.is_empty());
            let mut result = negotiate(
                session,
                InteractiveCapabilities {
                    audio_input: input.is_null() || contains(input, "audio"),
                    audio_output: output.is_null() || contains(output, "audio"),
                    audio_input_format: Some(self.audio.input),
                    audio_output_format: Some(self.audio.output),
                    vision: contains(input, "image") || (input.is_null() && caps["vision"] == true),
                    image_prerequisite: Some(ImagePrerequisite::None),
                    max_fps: fps,
                    tools,
                    continuation: Some(ContinuationTrigger::ToolResponse),
                    cancellation: caps["supports_cancel"] == true,
                    truncate: caps["supports_truncate"] == true,
                    requires_capabilities_preflight: true,
                    no_response_create: true,
                    usage: UsageScope::Live,
                    ..Default::default()
                },
            )?;
            if result.capabilities.tools
                && prefix.task_kind == crate::control::TaskKind::Run
                && !self.allows_tool(crate::models::FINISH_TOOL_NAME)
            {
                return Err(ModelError::Config(
                    "The granted tools for Run must include finish".into(),
                ));
            }
            result.capabilities.resume = false;
            Ok(result)
        })
    }

    fn audio_policy(&self) -> AudioPolicy {
        AudioPolicy::Continuous
    }

    fn encode(&mut self, message: Outbound<'_>) -> Frames {
        let packet = match message {
            Outbound::Text(text) => json!({"type":"sglang.say","text":text}),
            Outbound::Audio(pcm) => {
                let seq = self.sequence;
                self.sequence += 1;
                self.capture_samples += pcm.len() as u64;
                json!({"type":"input_audio_buffer.append","audio":self.audio.encode(pcm),"sglang":{"seq":seq}})
            }
            Outbound::Image(data) => {
                let ms =
                    (self.capture_samples / 16).max(self.last_frame_ms.map_or(0, |last| last + 1));
                self.last_frame_ms = Some(ms);
                json!({"type":"sglang.input_image.append","image":data,"sglang":{"t_ms":ms}})
            }
            Outbound::Answers { items, .. } => {
                return Frames {
                    now: items.into_iter().map(|answer| event(realtime::item(json!({
                        "type":"function_call_output","call_id":answer.id,"output":answer.output.to_string()
                    })))).collect(),
                    after_screen:None,
                };
            }
            Outbound::Commit if self.granted["client_commit"] == true => {
                json!({"type":"input_audio_buffer.commit"})
            }
            Outbound::Commit => json!({"type":"sglang.input_audio.end"}),
            Outbound::Truncate {
                item_id,
                content_index,
                audio_end_ms,
            } => json!({
                "type":"conversation.item.truncate","item_id":item_id,"content_index":content_index,"audio_end_ms":audio_end_ms
            }),
            Outbound::Respond
            | Outbound::Playback { .. }
            | Outbound::AudioVideo { .. }
            | Outbound::PlaybackAck { .. } => return Frames::default(),
        };
        event(packet).into()
    }

    fn cancel(&self, _id: &str) -> Option<Value> {
        Some(event(json!({"type":"response.cancel"})))
    }

    fn decode(
        &mut self,
        packet: Value,
        stale: &dyn Fn(Option<&str>) -> bool,
    ) -> Result<Vec<Event>, ModelError> {
        let id = packet["response_id"].as_str();
        match packet["type"].as_str() {
            Some("response.output_audio.delta" | "response.audio.delta") if !stale(id) => {
                Ok(vec![self.audio.decode(&packet)?])
            }
            Some("response.function_call_arguments.done") if !stale(id) => {
                let name = packet["name"].as_str().ok_or_else(invalid_response)?;
                if !self.allows_tool(name) {
                    return Err(invalid_response());
                }
                Ok(vec![Event::Calls(vec![ToolCall {
                    name: name.to_owned(),
                    id: packet["call_id"]
                        .as_str()
                        .ok_or_else(invalid_response)?
                        .to_owned(),
                    args: serde_json::from_str(
                        packet["arguments"].as_str().ok_or_else(invalid_response)?,
                    )
                    .map_err(|_| invalid_response()),
                }])])
            }
            Some("sglang.output.stop") if !stale(id) => Ok(vec![Event::Interrupted]),
            _ => realtime::decode(packet, stale),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::ResultMsg;
    use crate::models::{
        BrainEvent, BrainInput,
        exchange::interactive::tests::{observation, read, stream_client, write},
    };
    use futures::StreamExt;
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{Request, Response},
        },
    };

    fn profile(listener: &TcpListener) -> ProfileConfig {
        ProfileConfig {
            endpoint: Some(format!("ws://{}/v1", listener.local_addr().unwrap())),
            model: Some("omni".into()),
            adapter: "sglang-omni-realtime".into(),
            ..Default::default()
        }
    }

    fn capabilities() -> Value {
        json!({
            "model":"omni",
            "input_modalities":["image","audio"],
            "output_modalities":["audio","text"],
            "input_audio_format":{"type":"audio/pcm","rate":16000},
            "output_audio_format":{"type":"audio/pcm","rate":24000},
            "function_names":["inspect","finish","not_a_desktop_tool"],
            "native_unit_ms":1000,
            "input_image_format":{"max_frames_per_unit":4}
        })
    }

    async fn preflight(listener: &TcpListener, status: &str, body: Value) {
        let (mut socket, _) = timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        let request = String::from_utf8(request).unwrap();
        assert!(request.starts_with("GET /v1/realtime/capabilities HTTP/1.1\r\n"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("\r\nauthorization: bearer loopback\r\n")
        );
        assert!(
            timeout(Duration::from_millis(40), listener.accept())
                .await
                .is_err()
        );
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.to_string().len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn authenticated_preflight_limits_tools_and_real_media_never_creates_a_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&profile(&listener), Some("loopback"), MotorMode::Direct).unwrap();
        let (input, mut events) = stream_client(&live);
        preflight(&listener, "200 OK", capabilities()).await;
        let mut ws = accept_hdr_async(
            listener.accept().await.unwrap().0,
            |req: &Request, response: Response| {
                assert_eq!(req.uri(), "/v1/realtime?model=omni");
                assert_eq!(req.headers()["authorization"], "Bearer loopback");
                Ok(response)
            },
        )
        .await
        .unwrap();
        write(
            &mut ws,
            json!({"type":"session.created","session":{"id":"sg","model":"omni"}}),
        )
        .await;
        let setup = read(&mut ws).await;
        assert_eq!(setup["type"], "session.update");
        let names: Vec<_> = setup["session"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|declaration| declaration["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["finish", "inspect"]);
        assert_eq!(setup["session"]["audio"]["input"]["format"]["rate"], 16000);
        write(&mut ws,json!({"type":"session.updated","client_event_id":setup["event_id"],"session":{"id":"sg","sglang":{"granted":capabilities()}}})).await;
        assert!(matches!(
            events.next().await,
            Some(Ok(BrainEvent::EpochStarted { .. }))
        ));
        input
            .unbounded_send(BrainInput::Text("ready".into()))
            .unwrap();
        let say = read(&mut ws).await;
        assert_eq!(say["type"], "sglang.say");
        assert_eq!(say["text"], "ready");
        let mut previous = 0;
        for seq in 0..2 {
            input
                .unbounded_send(BrainInput::Audio(vec![3; 320]))
                .unwrap();
            let packet = read(&mut ws).await;
            assert_eq!(packet["type"], "input_audio_buffer.append");
            assert_eq!(packet["sglang"]["seq"], seq);
            input
                .unbounded_send(BrainInput::Observation {
                    observation: observation(seq + 1, seq as u8),
                    scene_revision: 1,
                })
                .unwrap();
            let packet = read(&mut ws).await;
            assert_eq!(packet["type"], "sglang.input_image.append");
            assert!(packet["image"].as_str().unwrap().starts_with("/9j/"));
            assert!(packet["event_id"].is_string());
            let ms = packet["sglang"]["t_ms"].as_u64().unwrap();
            assert!(ms > previous);
            previous = ms;
            assert!(matches!(
                events.next().await,
                Some(Ok(BrainEvent::FrameDelivery { .. }))
            ));
        }
        write(&mut ws,json!({"type":"response.function_call_arguments.done","call_id":"check","name":"inspect","arguments":"{}"})).await;
        assert!(matches!(
            events.next().await,
            Some(Ok(BrainEvent::Update { .. }))
        ));
        input
            .unbounded_send(BrainInput::ToolResult {
                command_id: "check".into(),
                result: ResultMsg::Planned {
                    observation_id: 2,
                    preview: None,
                },
            })
            .unwrap();
        let result = read(&mut ws).await;
        assert_eq!(result["type"], "conversation.item.create");
        assert_eq!(result["item"]["type"], "function_call_output");
        assert_eq!(result["item"]["call_id"], "check");
        assert!(
            timeout(Duration::from_millis(100), ws.next())
                .await
                .is_err()
        );
        write(&mut ws,json!({"type":"response.function_call_arguments.done","call_id":"bad","name":"click","arguments":"{}"})).await;
        assert!(matches!(
            events.next().await,
            Some(Err(ModelError::Protocol(_)))
        ));
    }

    #[tokio::test]
    async fn task_seam_run_detects_a_grant_that_dropped_finish_before_upload() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&profile(&listener), Some("loopback"), MotorMode::Direct).unwrap();
        let (input, mut events) = stream_client(&live);
        input
            .unbounded_send(BrainInput::Text("work".into()))
            .unwrap();
        preflight(&listener, "200 OK", capabilities()).await;
        let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        write(
            &mut ws,
            json!({"type":"session.created","session":{"id":"s"}}),
        )
        .await;
        let setup = read(&mut ws).await;
        write(
            &mut ws,
            json!({"type":"session.updated","client_event_id":setup["event_id"],
            "session":{"id":"s","sglang":{"granted":{"function_names":["inspect"]}}}}),
        )
        .await;
        assert!(
            matches!(events.next().await, Some(Err(ModelError::Config(message))) if message.contains("finish"))
        );
        assert!(!matches!(ws.next().await, Some(Ok(Message::Text(_)))));
    }

    #[tokio::test]
    async fn redirects_and_invalid_audio_do_not_upgrade() {
        for status in [
            "302 Found\r\nLocation: /other",
            "401 Unauthorized",
            "200 OK",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let live = client(&profile(&listener), Some("loopback"), MotorMode::Direct).unwrap();
            let (_input, mut events) = stream_client(&live);
            let mut caps = capabilities();
            caps["input_audio_format"]["rate"] = json!(0);
            preflight(&listener, status, caps).await;
            assert!(matches!(
                timeout(Duration::from_secs(2), events.next())
                    .await
                    .unwrap(),
                Some(Err(_))
            ));
            assert!(
                timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err()
            );
        }
    }
    #[tokio::test]
    async fn setup_cannot_change_the_preflight_rate_or_expand_the_named_subset() {
        for change_rate in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let live = client(&profile(&listener), Some("loopback"), MotorMode::Direct).unwrap();
            let (_input, mut events) = stream_client(&live);
            preflight(&listener, "200 OK", capabilities()).await;
            let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            write(
                &mut ws,
                json!({"type":"session.created","session":{"id":"s"}}),
            )
            .await;
            let update = read(&mut ws).await;
            let mut caps = capabilities();
            if change_rate {
                caps["output_audio_format"]["rate"] = json!(16000);
            } else {
                caps["function_names"] = json!(["click"]);
            }
            write(&mut ws,json!({"type":"session.updated","client_event_id":update["event_id"],"session":{"id":"s","sglang":{"granted":caps}}})).await;
            if !change_rate {
                assert!(matches!(
                    events.next().await,
                    Some(Ok(BrainEvent::EpochStarted { .. }))
                ));
                write(&mut ws,json!({"type":"response.function_call_arguments.done","name":"click","call_id":"added","arguments":"{}"})).await;
            }
            assert!(matches!(
                events.next().await,
                Some(Err(ModelError::Protocol(_)))
            ));
        }
    }
}
