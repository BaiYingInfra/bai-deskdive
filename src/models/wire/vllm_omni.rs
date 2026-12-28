//! vLLM-Omni turn-based and native duplex realtime sessions.

use futures::future::BoxFuture;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::realtime::{self, AudioCodec, ResponseCalls, pcm_format};
use crate::{
    config::EpochSnapshot,
    models::{
        AudioEncoding, AudioFormat, ContinuationTrigger, ImagePrerequisite,
        InteractiveCapabilities, ModelError, NegotiatedSession, ProfileConfig, UsageScope,
        brain::{
            MotorMode,
            transport::{Socket, Transport, invalid_response, receive_live, send},
        },
        exchange::interactive::{
            AudioPolicy, Event, Frames, InteractiveWire, Live, Outbound, negotiate,
        },
    },
};

pub(in crate::models) fn client(
    profile: &ProfileConfig,
    key: Option<&str>,
    motor: MotorMode,
) -> Result<Live, ModelError> {
    let duplex = profile.duplex.unwrap_or(false);
    let mut url = realtime::endpoint(profile)?;
    url.query_pairs_mut()
        .append_pair("duplex", if duplex { "1" } else { "0" });
    if duplex {
        // Configure the session before a model in the URL can start it.
        url.query_pairs_mut().append_pair("autostart", "0");
    }
    if let Some(model) = profile.model.as_deref() {
        url.query_pairs_mut().append_pair("model", model);
    }
    let wire = VllmOmni {
        duplex,
        model: profile.model.clone(),
        audio: AudioCodec::new(
            if duplex {
                AudioFormat::PCM16_16K_MONO
            } else {
                AudioFormat::PCM16_24K_MONO
            },
            AudioFormat::PCM16_24K_MONO,
        ),
        calls: ResponseCalls::default(),
        automatic: false,
        epoch: None,
        resume: None,
    };
    Ok(Live::with_wire(
        Transport::realtime(url, key)?,
        wire,
        motor,
        true,
        profile,
    ))
}

#[derive(Clone)]
struct VllmOmni {
    duplex: bool,
    model: Option<String>,
    audio: AudioCodec,
    calls: ResponseCalls,
    automatic: bool,
    epoch: Option<u64>,
    resume: Option<Resume>,
}

#[derive(Clone)]
struct Resume {
    id: String,
    token: Zeroizing<String>,
    epoch: u64,
    generation: u64,
    cursor: u64,
}

impl Resume {
    fn ticket(created: &Value) -> Option<Self> {
        let session = &created["session"];
        if session["capabilities"]["supports_session_resume"] != true {
            return None;
        }
        Some(Self {
            id: session["id"].as_str()?.to_owned(),
            token: Zeroizing::new(created["resume_token"].as_str()?.to_owned()),
            epoch: session["epoch"].as_u64()?,
            generation: created["attachment_generation"].as_u64()?,
            cursor: created["server_event_seq"].as_u64().unwrap_or_default(),
        })
    }

    async fn attach(&mut self, transport: &Transport) -> Result<Socket, ModelError> {
        let mut socket = transport.connect("").await?;
        send(
            &mut socket,
            json!({"type":"session.resume","session_id":self.id,
            "resume_token":self.token.as_str(),"last_received_server_event_seq":self.cursor}),
        )
        .await?;
        let ack = receive_live(&mut socket)
            .await?
            .ok_or_else(invalid_response)?;
        let session = &ack["session"];
        let generation = ack["attachment_generation"]
            .as_u64()
            .ok_or_else(invalid_response)?;
        if ack["type"] != "session.resumed"
            || ack["session_id"] != self.id
            || session["id"] != self.id
            || session["epoch"] != self.epoch
            || generation <= self.generation
            || session["state"] != "open"
            || session
                .get("turn_state")
                .is_some_and(|state| state != "idle")
            || !session["active_response_id"].is_null()
            || !session["active_request_id"].is_null()
            || session.get("pending_function_calls").is_some_and(|calls| {
                !calls.is_null() && !calls.as_array().is_some_and(Vec::is_empty)
            })
        {
            return Err(ModelError::Protocol(
                "Realtime session cannot be resumed".into(),
            ));
        }
        self.generation = generation;
        self.token = Zeroizing::new(
            ack["resume_token"]
                .as_str()
                .ok_or_else(invalid_response)?
                .to_owned(),
        );
        Ok(socket)
    }
}

fn format(
    session: &Value,
    direction: &str,
    default: AudioFormat,
) -> Result<AudioFormat, ModelError> {
    let stream = &session["audio"][direction];
    let format = &session[format!("{direction}_audio_format")];
    let explicit = &session["capabilities"][format!("{direction}_audio_format")];
    if explicit.is_object() {
        return pcm_format(explicit);
    }
    if format.is_object() {
        return pcm_format(format);
    }
    let mut audio = if let Some(format) = stream.get("format") {
        pcm_format(format)?
    } else {
        default
    };
    match format.as_str() {
        Some("pcm_f32le" | "f32") => audio.encoding = AudioEncoding::PcmF32Le,
        Some("pcm16" | "pcm_s16le") | None if format.is_null() || format.is_string() => {}
        _ => return Err(invalid_response()),
    }
    if let Some(rate) = stream
        .get("sample_rate_hz")
        .or_else(|| session.get(format!("{direction}_audio_sample_rate_hz")))
    {
        audio.sample_rate_hz = pcm_format(&json!({"type":"audio/pcm","rate":rate}))?.sample_rate_hz;
    }
    Ok(audio)
}

impl VllmOmni {
    fn append(&mut self, pcm: Vec<i16>, image: Option<&str>) -> Frames {
        if pcm.is_empty() {
            return Frames::default();
        }
        let mut packet =
            json!({"type":"input_audio_buffer.append", "audio":self.audio.encode(pcm)});
        if self.duplex {
            packet["input_audio_format"] = json!(match self.audio.input.encoding {
                AudioEncoding::Pcm16Le => "pcm16",
                AudioEncoding::PcmF32Le => "pcm_f32le",
            });
            packet["sample_rate_hz"] = json!(self.audio.input.sample_rate_hz);
            if let Some(image) = image {
                packet["video_frames"] = json!([image]);
            }
        }
        packet.into()
    }

    async fn open_duplex(
        &mut self,
        socket: &mut Socket,
        mut config: Value,
    ) -> Result<NegotiatedSession, ModelError> {
        if let Some(model) = &self.model {
            config["model"] = json!(model);
        }
        config["modalities"] = json!(["audio", "text"]);
        config["input_audio_format"] = json!("pcm16");
        config["output_audio_format"] = json!("pcm16");
        config["turn_detection"] = Value::Null;
        config["playback_commit_policy"] = json!("ack_only");
        let tools = config.get("tools").is_some();
        send(socket, json!({"type":"session.update","session":config})).await?;
        let ack = receive_live(socket).await?.ok_or_else(invalid_response)?;
        let session = &ack["session"];
        if ack["type"] != "session.created"
            || !session.is_object()
            || !session["turn_detection"].is_null()
            || session.get("state").is_some_and(|state| state != "open")
            || session["capabilities"]["supports_input_append"] == false
        {
            return Err(invalid_response());
        }
        let caps = &session["capabilities"];
        self.audio = AudioCodec::new(
            format(session, "input", self.audio.input)?,
            format(session, "output", self.audio.output)?,
        );
        self.epoch = session["epoch"].as_u64();
        self.resume = Resume::ticket(&ack);
        self.automatic = caps["function_call_output_continuation"] != "client_response_create";
        let ack = caps["supports_playback_ack"]
            .as_bool()
            .unwrap_or(caps["supports_audio_truncate"] == true);
        let mut negotiated = negotiate(
            session,
            InteractiveCapabilities {
                audio_input: true,
                audio_output: true,
                audio_input_format: Some(self.audio.input),
                audio_output_format: Some(self.audio.output),
                vision: caps["supports_video_input"] != false,
                max_fps: (caps["supports_video_input"] != false).then_some(15),
                tools: tools
                    && caps["tool_mode"]
                        .as_str()
                        .is_none_or(|mode| mode == "declared"),
                continuation: Some(if self.automatic {
                    ContinuationTrigger::ToolResponse
                } else {
                    ContinuationTrigger::ResponseCreate
                }),
                image_prerequisite: Some(ImagePrerequisite::None),
                cancellation: caps["supports_barge_in"] == true,
                truncate: ack && caps["supports_audio_truncate"] != false,
                combined_av_frames: true,
                supports_playback_ack: ack,
                usage: UsageScope::Live,
                ..Default::default()
            },
        )?;
        negotiated.capabilities.cumulative_ack = ack && negotiated.capabilities.audio_output;
        negotiated.capabilities.resume = self.resume.is_some();
        Ok(negotiated)
    }
}

impl InteractiveWire for VllmOmni {
    fn setup<'a>(
        &'a mut self,
        socket: &'a mut Socket,
        prefix: &'a EpochSnapshot,
        tools: Option<Vec<Value>>,
        base: Option<&'a str>,
    ) -> super::Setup<'a> {
        Box::pin(async move {
            let config = realtime::instructions(tools.unwrap_or_default(), prefix, true, base);
            if self.duplex {
                return self.open_duplex(socket, config).await;
            }
            let mut result = realtime::setup_session(socket, config, UsageScope::Live).await?;
            result.capabilities.resume = false;
            Ok(result)
        })
    }

    fn resume<'a>(
        &'a mut self,
        transport: &'a Transport,
    ) -> Option<BoxFuture<'a, Result<Socket, ModelError>>> {
        self.resume.as_ref()?;
        Some(Box::pin(async move {
            let socket = self
                .resume
                .as_mut()
                .ok_or_else(invalid_response)?
                .attach(transport)
                .await?;
            self.audio = AudioCodec::new(self.audio.input, self.audio.output);
            self.calls = ResponseCalls::default();
            Ok(socket)
        }))
    }

    fn interrupted(&mut self) {
        self.calls = Default::default();
        self.resume = None;
    }

    fn audio_policy(&self) -> AudioPolicy {
        if self.duplex {
            AudioPolicy::Continuous
        } else {
            AudioPolicy::Buffered
        }
    }

    fn encode(&mut self, message: Outbound<'_>) -> Frames {
        match message {
            Outbound::Audio(pcm) => self.append(pcm, None),
            Outbound::AudioVideo { pcm, image } if self.duplex => self.append(pcm, Some(image)),
            Outbound::Image(_) if self.duplex => Frames::default(),
            Outbound::PlaybackAck {
                response_id,
                item_id,
                played_ms,
                truncate,
            } if self.duplex => {
                json!({"type":"playback.ack","response_id":response_id,"item_id":item_id,
                    "played_ms":played_ms,"committed_ms":played_ms,"truncate":truncate})
                .into()
            }
            Outbound::Commit if self.duplex => json!({"type":"input_audio_buffer.commit"}).into(),
            Outbound::Answers { items, .. } if self.automatic => {
                realtime::encode(Outbound::Answers {
                    items,
                    complete: false,
                })
            }
            other => realtime::encode(other),
        }
    }

    fn cancel(&self, id: &str) -> Option<Value> {
        Some(json!({"type":"response.cancel","response_id":id}))
    }

    fn decode(
        &mut self,
        packet: Value,
        stale: &dyn Fn(Option<&str>) -> bool,
    ) -> Result<Vec<Event>, ModelError> {
        if let Some(epoch) = self.epoch
            && packet
                .get("epoch")
                .or_else(|| packet["event"].get("epoch"))
                .is_some_and(|value| *value != epoch)
        {
            return Ok(Vec::new());
        }
        if let Some(ticket) = &mut self.resume
            && let Some(seq) = packet["server_event_seq"].as_u64()
        {
            if seq <= ticket.cursor {
                return Ok(Vec::new());
            }
            ticket.cursor = seq;
        }
        let id = packet["response_id"].as_str();
        match packet["type"].as_str() {
            Some("session.replaced" | "session.expired" | "session.resync_required") => {
                Err(invalid_response())
            }
            Some("response.listen") if id.is_none() => Ok(vec![Event::Listening]),
            Some("duplex.function_call.settled")
                if matches!(
                    packet["event"]["state"].as_str(),
                    Some("timed_out" | "cancelled")
                ) =>
            {
                let id = packet["event"]["call_id"]
                    .as_str()
                    .ok_or_else(invalid_response)?;
                self.calls.withdraw(id);
                Ok(vec![Event::Withdraw(vec![id.to_owned()])])
            }
            Some("response.output_audio.delta" | "response.audio.delta") if !stale(id) => {
                let audio = self.audio.decode(&packet)?;
                let mut events = Vec::new();
                if self.duplex
                    && matches!(&audio, Event::Audio{pcm,..} if !pcm.is_empty())
                    && let Some(id) = id
                {
                    events.push(Event::EngineTurn(id.to_owned()));
                }
                events.push(audio);
                Ok(events)
            }
            _ => self.calls.decode(packet, stale, false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::PointingCue,
        desktop::NormPoint,
        models::{
            Brain, BrainEvent, BrainInput,
            brain::PromptEpoch,
            exchange::interactive::tests::{observation, read, stream_client, write},
        },
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    use futures::StreamExt;
    use std::time::Duration;
    use tokio::{
        net::{TcpListener, TcpStream},
        time::timeout,
    };
    use tokio_tungstenite::{
        WebSocketStream, accept_hdr_async,
        tungstenite::handshake::server::{Request, Response},
    };

    fn profile(listener: &TcpListener, duplex: bool) -> ProfileConfig {
        ProfileConfig {
            adapter: "vllm-omni-realtime".into(),
            endpoint: Some(format!("ws://{}/v1", listener.local_addr().unwrap())),
            model: Some("native".into()),
            duplex: Some(duplex),
            ..Default::default()
        }
    }

    async fn accept(listener: &TcpListener, duplex: bool) -> WebSocketStream<TcpStream> {
        let (stream, _) = timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        accept_hdr_async(stream, |req: &Request, res: Response| {
            assert_eq!(req.uri().path(), "/v1/realtime");
            let query = req.uri().query().unwrap();
            assert!(query.contains(if duplex { "duplex=1" } else { "duplex=0" }));
            assert_eq!(query.contains("autostart=0"), duplex);
            Ok(res)
        })
        .await
        .unwrap()
    }

    fn duplex_wire() -> VllmOmni {
        VllmOmni {
            duplex: true,
            model: None,
            audio: AudioCodec::new(AudioFormat::PCM16_16K_MONO, AudioFormat::PCM16_24K_MONO),
            calls: ResponseCalls::default(),
            automatic: true,
            epoch: Some(3),
            resume: None,
        }
    }

    #[test]
    fn settled_calls_stay_withdrawn_until_response_done() {
        use crate::models::exchange::interactive::Completion;
        for state in ["timed_out", "cancelled"] {
            let mut wire = duplex_wire();
            let call = json!({"type":"function_call","call_id":"c","name":"text","arguments":r#"{"text":"old"}"#});
            for output in [json!([]), json!([call])] {
                let mut decode = |packet| wire.decode(packet, &|_| false).unwrap();
                decode(json!({"type":"response.output_item.done","item":call}));
                let withdrawn = decode(
                    json!({"type":"duplex.function_call.settled","event":{"state":state,"call_id":"c"}}),
                );
                assert!(matches!(&withdrawn[..], [Event::Withdraw(ids)] if ids == &["c"]));
                let done = decode(
                    json!({"type":"response.done","response":{"status":"completed","output":output}}),
                );
                assert!(matches!(
                    &done[..],
                    [Event::Done {
                        status: Completion::Completed,
                        ..
                    }]
                ));
                let next = decode(
                    json!({"type":"response.done","response":{"status":"completed","output":[call]}}),
                );
                assert!(
                    matches!(&next[..], [Event::Done{status:Completion::Tools(calls),..}] if calls.len()==1)
                );
            }
        }
    }

    #[test]
    fn cancelled_call_ignores_late_item_only_arguments_and_completes() {
        use crate::models::exchange::interactive::Completion;
        let mut wire = duplex_wire();
        let mut decode = |packet| wire.decode(packet, &|_| false).unwrap();
        let call = json!({"type":"function_call","id":"i","call_id":"c","name":"inspect"});
        decode(json!({"type":"response.output_item.added","item":call}));
        decode(
            json!({"type":"duplex.function_call.settled","event":{"state":"cancelled","call_id":"c"}}),
        );
        let late = decode(
            json!({"type":"response.function_call_arguments.delta","item_id":"i","delta":"{}"}),
        );
        let done = decode(
            json!({"type":"response.done","response":{"status":"completed","output":[call]}}),
        );
        assert!(matches!(
            &done[..],
            [Event::Done {
                status: Completion::Completed,
                ..
            }]
        ));
        assert!(late.is_empty());
    }

    #[test]
    fn mismatched_epoch_does_not_decode_or_advance_resume_cursor() {
        let mut wire = duplex_wire();
        wire.resume = Resume::ticket(
            &json!({"session":{"id":"s","epoch":3,"capabilities":{"supports_session_resume":true}},
            "attachment_generation":1,"resume_token":"test","server_event_seq":7}),
        );
        for packet in [
            json!({"type":"response.audio.delta","epoch":2,"server_event_seq":9,"delta":"invalid"}),
            json!({"type":"response.done","event":{"epoch":4},"server_event_seq":10,"response":{"status":"completed","output":[
                {"type":"function_call","call_id":"c","name":"inspect","arguments":"{}"}
            ]}}),
        ] {
            assert!(wire.decode(packet, &|_| false).unwrap().is_empty());
            assert_eq!(wire.resume.as_ref().unwrap().cursor, 7);
        }
        let current = json!({"type":"response.created","epoch":3,"server_event_seq":8});
        assert!(matches!(
            &wire.decode(current, &|_| false).unwrap()[..],
            [Event::Started(_)]
        ));
        assert_eq!(wire.resume.unwrap().cursor, 8);
    }

    #[tokio::test]
    async fn duplex_epoch_filters_packets_without_resume_and_after_interruption() {
        for resume in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let live = client(&profile(&listener, true), None, MotorMode::Direct).unwrap();
            let (_input, mut events) = stream_client(&live);
            let mut ws = accept(&listener, true).await;
            read(&mut ws).await;
            write(
                &mut ws,
                json!({"type":"session.created","session":{"id":"s","epoch":3,
                "capabilities":{"supports_session_resume":resume}},
                "attachment_generation":1,"resume_token":"test"}),
            )
            .await;
            assert!(matches!(
                events.next().await,
                Some(Ok(BrainEvent::EpochStarted { .. }))
            ));
            if resume {
                write(
                    &mut ws,
                    json!({"type":"response.created","response":{"id":"old"}}),
                )
                .await;
                write(&mut ws, json!({"type":"input_audio_buffer.speech_started"})).await;
                assert_eq!(
                    events.next().await.unwrap().unwrap(),
                    BrainEvent::Interrupted
                );
            }
            write(&mut ws, json!({"type":"response.audio.delta","epoch":2,"response_id":"new","delta":"invalid"})).await;
            write(&mut ws, json!({"type":"response.output_text.delta","event":{"epoch":4},"response_id":"new","delta":"wrong"})).await;
            write(&mut ws, json!({"type":"response.output_text.delta","epoch":3,"response_id":"new","delta":"current"})).await;
            assert_eq!(
                events.next().await.unwrap().unwrap(),
                BrainEvent::TextDelta("current".into())
            );
        }
    }

    #[tokio::test]
    async fn turn_mode_uses_ga_images_pcm24_and_only_completed_tool_items() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&profile(&listener, false), None, MotorMode::Direct).unwrap();
        let (input, mut events) = stream_client(&live);
        let mut ws = accept(&listener, false).await;
        write(&mut ws, json!({"type":"session.created"})).await;
        let setup = read(&mut ws).await;
        let session = &setup["session"];
        assert_eq!(
            session["audio"]["input"]["turn_detection"]["create_response"],
            false
        );
        assert_eq!(session["audio"]["input"]["format"]["rate"], 24000);
        write(&mut ws, json!({"type":"session.updated","session":session})).await;
        assert!(matches!(
            events.next().await,
            Some(Ok(BrainEvent::EpochStarted { .. }))
        ));
        input
            .unbounded_send(BrainInput::Observation {
                observation: observation(12, 50),
                scene_revision: 4,
            })
            .unwrap();
        assert_eq!(
            read(&mut ws).await["item"]["content"][0]["type"],
            "input_image"
        );
        assert!(matches!(
            events.next().await,
            Some(Ok(BrainEvent::FrameDelivery { .. }))
        ));
        input.unbounded_send(BrainInput::Audio(vec![1, 5])).unwrap();
        assert_eq!(
            STANDARD
                .decode(read(&mut ws).await["audio"].as_str().unwrap())
                .unwrap(),
            [1, 0, 3, 0, 5, 0]
        );
        let call =
            json!({"id":"i","type":"function_call","call_id":"c","name":"text","arguments":""});
        write(
            &mut ws,
            json!({"type":"response.output_item.added","response_id":"r","item":call}),
        )
        .await;
        let mut done = call;
        done["arguments"] = json!(r#"{"text":"go"}"#);
        write(
            &mut ws,
            json!({"type":"response.output_item.done","response_id":"r","item":done}),
        )
        .await;
        assert!(
            timeout(Duration::from_millis(50), events.next())
                .await
                .is_err()
        );
        write(
            &mut ws,
            json!({"type":"response.done","response":{"id":"r","status":"completed"}}),
        )
        .await;
        assert!(
            matches!(events.next().await,Some(Ok(BrainEvent::Update{envelope,..})) if envelope.command_id=="c" && envelope.observation_id==Some(12))
        );
    }

    #[tokio::test]
    async fn real_audio_carries_every_view_including_interrupted_clean_replacement() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&profile(&listener, true), None, MotorMode::Direct).unwrap();
        let (input, mut events) = stream_client(&live);
        let mut ws = accept(&listener, true).await;
        let setup = read(&mut ws).await;
        assert_eq!(setup["type"], "session.update");
        assert!(setup["session"]["turn_detection"].is_null());
        write(&mut ws,json!({"type":"session.created","session":{"id":"duplex","capabilities":{"vision":true}}})).await;
        let Some(Ok(BrainEvent::EpochStarted {
            connection_id,
            prompt_epoch,
        })) = events.next().await
        else {
            panic!()
        };
        let epoch = PromptEpoch {
            connection_id,
            prompt_epoch,
        };
        let source = observation(1, 100);
        input
            .unbounded_send(BrainInput::Observation {
                observation: source.clone(),
                scene_revision: 1,
            })
            .unwrap();
        let mut clean = Value::Null;
        for i in 1..=3 {
            if i == 2 {
                input
                    .unbounded_send(BrainInput::Pointing {
                        epoch,
                        observation: source.clone(),
                        scene_revision: 1,
                        cue: PointingCue {
                            observation_id: 1,
                            point: Some(NormPoint { x: 0.5, y: 0.5 }),
                            region: None,
                        },
                    })
                    .unwrap();
            } else if i == 3 {
                write(
                    &mut ws,
                    json!({"type":"response.created","response":{"id":"r"}}),
                )
                .await;
                write(&mut ws, json!({"type":"input_audio_buffer.speech_started"})).await;
                assert_eq!(
                    events.next().await.unwrap().unwrap(),
                    BrainEvent::Interrupted
                );
            }
            assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
            assert!(events.try_recv().is_err());
            input
                .unbounded_send(BrainInput::Audio(vec![i; 320]))
                .unwrap();
            let packet = read(&mut ws).await;
            assert_eq!(packet["type"], "input_audio_buffer.append");
            assert_eq!(packet["sample_rate_hz"], 16000);
            assert_eq!(
                packet["audio"],
                STANDARD.encode(i.to_le_bytes().repeat(320))
            );
            assert_eq!(packet["video_frames"].as_array().unwrap().len(), 1);
            let jpeg = packet["video_frames"][0].clone();
            assert!(jpeg.as_str().unwrap().starts_with("/9j/"));
            if i == 1 {
                assert!(matches!(
                    events.next().await,
                    Some(Ok(BrainEvent::FrameDelivery { .. }))
                ));
                clean = jpeg;
            } else {
                assert_eq!(jpeg == clean, i == 3);
                assert!(events.try_recv().is_err());
            }
        }
        assert_eq!(live.usage().images_sent, 3);
    }
    #[tokio::test]
    async fn negotiated_float_pcm_uses_a_continuous_fractional_clock() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&profile(&listener, true), None, MotorMode::Direct).unwrap();
        let (input, mut events) = stream_client(&live);
        let mut ws = accept(&listener, true).await;
        read(&mut ws).await;
        let audio = json!({"format":{"type":"pcm_f32le","rate":22050}});
        write(&mut ws,json!({"type":"session.created","session":{"id":"native","audio":{"input":audio,"output":audio}}})).await;
        assert!(matches!(
            events.next().await,
            Some(Ok(BrainEvent::EpochStarted { .. }))
        ));
        let mut wire_pcm = Vec::new();
        for n in [91, 229] {
            input
                .unbounded_send(BrainInput::Audio(vec![16384; n]))
                .unwrap();
            let message = read(&mut ws).await;
            assert_eq!(message["input_audio_format"], "pcm_f32le");
            assert_eq!(message["sample_rate_hz"], 22050);
            wire_pcm.extend(STANDARD.decode(message["audio"].as_str().unwrap()).unwrap());
        }
        assert_eq!(wire_pcm, 0.5f32.to_le_bytes().repeat(441));
        write(&mut ws,json!({"type":"response.output_audio.delta","delta":STANDARD.encode(wire_pcm),"sample_rate_hz":22050})).await;
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            BrainEvent::Audio(vec![16384; 480])
        );
        write(
            &mut ws,
            json!({"type":"response.output_audio.delta","delta":"AQ==","sample_rate_hz":22050}),
        )
        .await;
        assert!(matches!(
            events.next().await,
            Some(Err(ModelError::Protocol(_)))
        ));
    }

    #[tokio::test]
    async fn playback_ack_tracks_the_device_and_truncates_the_correct_response() {
        use crate::{
            audio::PlaybackPosition,
            models::{
                OutputId, PlaybackKey, PlaybackPrecision,
                brain::history::EpochId,
                exchange::{
                    ExchangeContext,
                    interactive::tests::{ctx, snapshot},
                },
            },
        };
        use futures::channel::mpsc;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&profile(&listener, true), None, MotorMode::Direct).unwrap();
        let (_input, rx) = mpsc::unbounded();
        let mut initial = snapshot();
        let key = PlaybackKey {
            epoch: EpochId(1),
            output_id: OutputId(5),
        };
        initial.playback = Some(key);
        initial.playback_precision = PlaybackPrecision::Confirmed;
        let played = Arc::new(AtomicUsize::new(0));
        let cursor = played.clone();
        let (owner, mut stream) = ExchangeContext::open(
            initial,
            move || {
                Some(PlaybackPosition {
                    key,
                    precision: PlaybackPrecision::Confirmed,
                    samples: cursor.load(Ordering::SeqCst),
                })
            },
            || live.open(ctx(), rx.boxed()),
        );
        let (tx, mut events) = mpsc::unbounded();
        tokio::spawn(async move {
            while let Some(event) = stream.next().await {
                let event = event.unwrap();
                if let BrainEvent::EpochStarted { connection_id, .. } = event {
                    owner.send_modify(|s| s.response.exchange.connection_id = connection_id);
                }
                if tx.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
        let mut ws = accept(&listener, true).await;
        read(&mut ws).await;
        write(&mut ws,json!({"type":"session.created","session":{"id":"native","capabilities":{"supports_playback_ack":true,"supports_audio_truncate":true}}})).await;
        assert!(matches!(
            events.next().await,
            Some(BrainEvent::EpochStarted { .. })
        ));
        write(
            &mut ws,
            json!({"type":"response.created","response":{"id":"talk"}}),
        )
        .await;
        write(&mut ws,json!({"type":"response.output_audio.delta","response_id":"talk","item_id":"audio","delta":STANDARD.encode([0;4800])})).await;
        assert!(matches!(events.next().await, Some(BrainEvent::Audio(_))));
        assert!(
            timeout(Duration::from_millis(140), ws.next())
                .await
                .is_err()
        );
        let ack = |played, truncate| {
            json!({"type":"playback.ack","response_id":"talk","item_id":"audio",
            "played_ms":played,"committed_ms":played,"truncate":truncate})
        };
        played.store(485, Ordering::SeqCst);
        assert_eq!(read(&mut ws).await, ack(20, false));
        played.store(960, Ordering::SeqCst);
        assert_eq!(read(&mut ws).await, ack(40, false));
        write(&mut ws, json!({"type":"input_audio_buffer.speech_started"})).await;
        assert_eq!(events.next().await, Some(BrainEvent::Interrupted));
        assert_eq!(read(&mut ws).await, ack(40, true));
    }

    #[tokio::test]
    async fn only_an_idle_unchanged_epoch_can_resume_and_replay_has_no_authority() {
        for mode in ["idle", "revoked", "pending", "busy"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let live = client(&profile(&listener, true), None, MotorMode::Direct).unwrap();
            let (_input, mut events) = stream_client(&live);
            let mut ws = accept(&listener, true).await;
            read(&mut ws).await;
            let mut session = json!({"id":"d","state":"open","epoch":3,"capabilities":{"supports_session_resume":true,"tool_mode":"declared"}});
            write(
                &mut ws,
                json!({"type":"session.created","session":session,"attachment_generation":1,
                "resume_token":"temporary","server_event_seq":7}),
            )
            .await;
            let Some(Ok(BrainEvent::EpochStarted {
                connection_id,
                prompt_epoch,
            })) = events.next().await
            else {
                panic!()
            };
            let call = json!({"type":"response.done","response":{"id":"r","status":"completed","output":[
                {"type":"function_call","call_id":"tool","name":"inspect","arguments":"{}"}
            ]}});
            if mode == "busy" {
                write(&mut ws, call.clone()).await;
                assert!(matches!(
                    events.next().await,
                    Some(Ok(BrainEvent::Update { .. }))
                ));
            }
            drop(ws);
            if mode == "busy" {
                assert!(matches!(
                    events.next().await,
                    Some(Err(ModelError::Transport(_)))
                ));
                assert!(
                    timeout(Duration::from_millis(100), listener.accept())
                        .await
                        .is_err()
                );
                continue;
            }
            let mut next = accept(&listener, true).await;
            assert_eq!(
                read(&mut next).await,
                json!({"type":"session.resume","session_id":"d",
                "resume_token":"temporary","last_received_server_event_seq":7})
            );
            if mode == "revoked" {
                session["epoch"] = json!(4);
            }
            if mode == "pending" {
                session["pending_function_calls"] = json!(["lost"]);
            }
            write(
                &mut next,
                json!({"type":"session.resumed","session_id":"d","session":session,
                "attachment_generation":2,"resume_token":"rotated"}),
            )
            .await;
            if mode == "idle" {
                assert!(
                    matches!(events.next().await,Some(Ok(BrainEvent::EpochStarted{connection_id:id,prompt_epoch:epoch})) if id!=connection_id && epoch==prompt_epoch)
                );
                write(&mut next, call).await;
                assert!(
                    timeout(Duration::from_millis(80), events.next())
                        .await
                        .is_err()
                );
            } else {
                assert!(matches!(
                    events.next().await,
                    Some(Err(ModelError::Protocol(_)))
                ));
            }
        }
    }
    #[tokio::test]
    async fn no_real_audio_expires_a_visual_barrier_without_a_fake_frame() {
        use crate::{
            control::{Evidence, ResultMsg},
            models::Verdict,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&profile(&listener, true), None, MotorMode::Direct).unwrap();
        let (input, mut events) = stream_client(&live);
        let mut ws = accept(&listener, true).await;
        read(&mut ws).await;
        write(&mut ws,json!({"type":"session.created","session":{"id":"d","capabilities":{"tool_mode":"declared"}}})).await;
        assert!(matches!(
            events.next().await,
            Some(Ok(BrainEvent::EpochStarted { .. }))
        ));
        write(&mut ws,json!({"type":"response.done","response":{"id":"r","status":"completed","output":[
            {"type":"function_call","name":"text","call_id":"one","arguments":r#"{"text":"go"}"#}
        ]}})).await;
        let Some(Ok(BrainEvent::Update { envelope, .. })) = events.next().await else {
            panic!()
        };
        input
            .unbounded_send(BrainInput::ToolResult {
                command_id: envelope.command_id,
                result: ResultMsg::Verified(Evidence {
                    observation_id: 8,
                    verdict: Verdict::Confirmed {
                        reason: "changed".into(),
                    },
                    elapsed: Duration::ZERO,
                }),
            })
            .unwrap();
        input
            .unbounded_send(BrainInput::Observation {
                observation: observation(8, 100),
                scene_revision: 2,
            })
            .unwrap();
        input.unbounded_send(BrainInput::Audio(vec![])).unwrap();
        assert!(
            timeout(Duration::from_millis(100), ws.next())
                .await
                .is_err()
        );
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(1050)).await;
        tokio::time::resume();
        let answer = read(&mut ws).await;
        assert_eq!(answer["item"]["call_id"], "one");
        assert_eq!(answer["item"]["type"], "function_call_output");
        let payload: Value =
            serde_json::from_str(answer["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(payload["frame_delivery"], "frame_delivery_timeout");
        assert_eq!(payload["retryable"], false);
        input
            .unbounded_send(BrainInput::Audio(vec![2; 320]))
            .unwrap();
        assert!(read(&mut ws).await.get("video_frames").is_none());
        assert_eq!(live.usage().images_sent, 0);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn while_waiting_for_pcm_only_the_latest_successor_survives() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&profile(&listener, true), None, MotorMode::Direct).unwrap();
        let (input, mut events) = stream_client(&live);
        let mut ws = accept(&listener, true).await;
        read(&mut ws).await;
        write(
            &mut ws,
            json!({"type":"session.created","session":{"id":"d","capabilities":{"max_fps":15}}}),
        )
        .await;
        assert!(matches!(
            events.next().await,
            Some(Ok(BrainEvent::EpochStarted { .. }))
        ));
        for id in 1..=3 {
            input
                .unbounded_send(BrainInput::Observation {
                    observation: observation(id, id as u8 * 60),
                    scene_revision: 2,
                })
                .unwrap();
        }
        for id in [1, 3] {
            assert!(
                timeout(Duration::from_millis(180), ws.next())
                    .await
                    .is_err()
            );
            input
                .unbounded_send(BrainInput::Audio(vec![10; 320]))
                .unwrap();
            assert!(read(&mut ws).await["video_frames"][0].is_string());
            assert!(
                matches!(events.next().await,Some(Ok(BrainEvent::FrameDelivery{delivery:crate::frame::FrameDelivery::Sent(received),..})) if received==id)
            );
        }
        assert_eq!(live.usage().images_sent, 2);
    }
}
