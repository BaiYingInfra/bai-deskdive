//! Exercise the real Owner, contained stdio launcher, relay and HTTP client.
//! A private script represents each CLI. Both HTTP peers stay on loopback.
use deskdive::{
    config::{AppConfig, EnvFileStore, ProviderConfig, ShellProfile},
    models::WireProtocol::{self, *},
};
use serde_json::json;

fn app(kind: &str, protocol: WireProtocol, endpoint: String) -> AppConfig {
    let mut app = AppConfig::default();
    let profile: ShellProfile = serde_json::from_value(json!({
        "kind":kind,"desktop":"off","route":"relay",
        "relay_brain":{"provider":"local","model":"chosen"}
    }))
    .unwrap();
    app.shells.insert("peer".into(), profile);
    app.shell.selected = Some("peer".into());
    app.routing.prompt_target = deskdive::config::PromptTarget::AgentShell;
    app.providers.insert(
        "local".into(),
        ProviderConfig {
            kind: "vllm".into(),
            model: Some("default".into()),
            protocol: Some(protocol.as_str().into()),
            endpoint: Some(endpoint),
            timeout_secs: Some(3),
            ..Default::default()
        },
    );
    app
}

#[test]
fn every_shell_protocol_and_dialect_pair_is_admitted_before_lookup() {
    let protocols = [
        OpenAiResponses,
        AnthropicMessages,
        OpenAiChat,
        GeminiHttp,
        OpenAiRealtime,
        GeminiLive,
        DashScopeRealtime,
        VllmOmniRealtime,
        SglangOmniRealtime,
        Aggregate,
        OllamaChat,
        OpenAiDecisions,
        OpenAiTranscribe,
        GeminiDecisions,
        SystemOne,
        LegacyVlx,
        VlaMsgpack,
    ];
    let dir = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(dir.path().join("unused"));
    let mut counts = [0; 3];
    for (row, kind) in [
        "codex", "claude", "opencode", "gemini", "agy", "dsh", "cursor", "copilot", "qwen",
        "goose", "droid", "grok", "cline", "kiro", "custom",
    ]
    .into_iter()
    .enumerate()
    {
        for (column, protocol) in protocols.into_iter().enumerate() {
            let mut app = app(kind, protocol, "http://127.0.0.1:1/v1".into());
            let expected = if row >= 4 {
                Some("shell_relay_unsupported")
            } else if column < 4 {
                let index = if row == column {
                    0
                } else if column == 2 {
                    1
                } else {
                    2
                };
                counts[index] += 1;
                (index == 2).then_some("shell_relay_unsupported_dialect")
            } else if column <= 8 {
                Some("shell_relay_requires_turn_http")
            } else {
                Some("shell_relay_unsupported_dialect")
            };
            if expected.is_some() {
                app.providers.get_mut("local").unwrap().api_key_env =
                    Some("DESKDIVE_MISSING_TEST".into());
            }
            let admitted = app.shells["peer"].validate_route(&app, &store);
            assert_eq!(
                admitted.as_ref().err().map(|e| e.code()),
                expected,
                "{kind} {protocol:?}"
            );
            assert_eq!(matches!(admitted, Ok(Some(_))), expected.is_none());
        }
    }
    assert_eq!(counts, [4, 3, 9]);
}

#[cfg(target_os = "linux")]
mod loopback {
    use super::*;
    use deskdive::{
        control::{ControlHandle, ControlRuntime},
        daemon::{IpcResponse, ShellRequest},
        desktop::FakeDesktop,
        models::{
            CapabilityRole, SessionMeter, UsageEvent, UsageOrigin,
            routing::{RoutingConfig, build_models},
        },
        overlay::FakeOverlay,
    };
    use serde_json::Value;
    use std::{
        fs,
        net::SocketAddr,
        os::unix::fs::PermissionsExt,
        process::Command,
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::timeout,
    };
    use uuid::Uuid;

    fn isolated(test: &str) -> bool {
        if std::env::var_os("DESKDIVE_RELAY_TEST").is_some() {
            return true;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let output = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .current_dir(root)
            .env("DESKDIVE_RELAY_TEST", "1")
            .env("RELAY_UPSTREAM_KEY", "fixture-upstream")
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("TEMP", root)
            .env("TMP", root)
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env("ANTHROPIC_AUTH_TOKEN", "ambient")
            .env("GOOGLE_API_KEY", "ambient")
            .args([
                "--exact",
                &format!("loopback::{test}"),
                "--test-threads=1",
                "-q",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        false
    }

    const PEER: &str = r#"#!/usr/bin/python3 -B
import json,os,socket,sys
from pathlib import Path
kind=Path(__file__).name
env=os.environ
assert env["NO_PROXY"]=="127.0.0.1,localhost"
assert "RELAY_UPSTREAM_KEY" not in env
assert "ANTHROPIC_AUTH_TOKEN" not in env and "GOOGLE_API_KEY" not in env
assert Path(env["HOME"])!=Path.cwd()
if kind=="codex":
    key=env["OPENAI_API_KEY"]
    config=next(a for a in sys.argv if a.startswith("model_providers.deskdive="))
    assert 'wire_api="responses"' in config and "supports_websockets=false" in config
    assert "--skip-git-repo-check" in sys.argv and env["CODEX_HOME"]==env["HOME"]
    base=config.split('base_url="')[1].split('/v1"')[0]
elif kind=="claude":
    key=env["ANTHROPIC_API_KEY"]
    base=env["ANTHROPIC_BASE_URL"]
    assert "--strict-mcp-config" in sys.argv and env["CLAUDE_CONFIG_DIR"]==env["HOME"]
elif kind=="opencode":
    p=json.loads(env["OPENCODE_CONFIG_CONTENT"])["provider"]["deskdive"]["options"]
    key=p["apiKey"]
    base=p["baseURL"].removesuffix("/v1")
    assert env["XDG_CONFIG_HOME"].startswith(env["HOME"]+"/")
else:
    key=env["GEMINI_API_KEY"]
    base=env["GOOGLE_GEMINI_BASE_URL"]
    assert env["GEMINI_CLI_HOME"]==env["HOME"]
    assert env["GEMINI_CLI_TRUST_WORKSPACE"]=="true"
    assert json.loads((Path(env["HOME"])/".gemini/settings.json").read_text())["security"]["auth"]["selectedType"]=="gemini-api-key"
assert len(key)==64 and all(key not in arg for arg in sys.argv)
assert base.startswith("http://127.0.0.1:")
def emit(**fields):
    print(json.dumps(fields),flush=True)
if kind in ("gemini","opencode"):
    for result in [{"protocolVersion":1},{"sessionId":"agent"}]:
        req=json.loads(input())
        emit(jsonrpc="2.0",id=req["id"],result=result)
    req=json.loads(input())
    assert req["method"]=="session/prompt"
else:
    sys.stdin.read()
with socket.create_connection(("127.0.0.1",PORT)) as pipe:
    pipe.sendall((base+" "+key+"\n").encode())
    pipe.recv(1)
if kind=="codex":
    emit(type="thread.started",thread_id="agent")
    for msg in ("earlier","final"):
        emit(type="item.completed",item={"type":"agent_message","text":msg})
    emit(type="turn.completed",thread_id="agent")
elif kind=="claude":
    emit(type="result",session_id="agent",subtype="success",is_error=False,result="final")
else:
    emit(jsonrpc="2.0",id=req["id"],result={"stopReason":"end_turn"})
"#;

    struct Run {
        control: ControlHandle,
        request_id: Uuid,
        address: SocketAddr,
        key: String,
        pipe: TcpStream,
        upstream: TcpListener,
        meter: SessionMeter,
        events: Arc<Mutex<Vec<UsageEvent>>>,
    }

    impl Run {
        async fn start(kind: &str, protocol: WireProtocol) -> Self {
            let channel = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
            fs::write(
                kind,
                PEER.replace("PORT", &channel.local_addr().unwrap().port().to_string()),
            )
            .unwrap();
            fs::set_permissions(kind, fs::Permissions::from_mode(0o700)).unwrap();
            let mut app = app(
                kind,
                protocol,
                format!("http://{}/v1", upstream.local_addr().unwrap()),
            );
            app.providers.get_mut("local").unwrap().api_key_env = Some("RELAY_UPSTREAM_KEY".into());
            if kind == "opencode" {
                app.routing.brain = app
                    .shells
                    .get_mut("peer")
                    .unwrap()
                    .relay_brain
                    .take()
                    .unwrap();
            }
            app.bind_shell_routes(&EnvFileStore::new("absent"));
            app.routing.brain = "disabled".into();
            let events = Arc::new(Mutex::new(Vec::new()));
            let sink = events.clone();
            let meter = SessionMeter::new(Some(0))
                .with_usage_sink(Arc::new(move |e| sink.lock().unwrap().push(e)));
            let control = ControlHandle::start_with_runtime(
                (&app).into(),
                Arc::new(FakeDesktop::new()),
                Arc::new(FakeOverlay::new()),
                None,
                build_models(&RoutingConfig::default()).unwrap(),
                ControlRuntime {
                    session_meter: Some(meter.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let request_id = Uuid::new_v4();
            assert_eq!(
                control
                    .shell(ShellRequest::Start {
                        request_id,
                        prompt: "relay".into()
                    })
                    .await
                    .unwrap(),
                IpcResponse::Accepted
            );
            let (mut pipe, _) = timeout(Duration::from_secs(5), channel.accept())
                .await
                .unwrap()
                .unwrap();
            let mut buf = Vec::new();
            while !buf.ends_with(b"\n") {
                buf.push(pipe.read_u8().await.unwrap());
            }
            let (addr, token) = std::str::from_utf8(&buf)
                .unwrap()
                .trim()
                .split_once(' ')
                .unwrap();
            let address = addr.strip_prefix("http://").unwrap().parse().unwrap();
            Self {
                address,
                key: token.into(),
                pipe,
                upstream,
                meter,
                events,
                control,
                request_id,
            }
        }

        async fn finish(mut self) {
            self.pipe.write_all(b".").await.unwrap();
            timeout(Duration::from_secs(4), async {
                loop {
                    match self
                        .control
                        .shell(ShellRequest::Read {
                            request_id: self.request_id,
                        })
                        .await
                        .unwrap()
                    {
                        IpcResponse::Shell {
                            outcome: Some(_),
                            error: None,
                            text,
                            ..
                        } => {
                            assert!(matches!(text.as_deref(), Some("" | "final")));
                            break;
                        }
                        IpcResponse::Shell { outcome: None, .. } => tokio::task::yield_now().await,
                        other => panic!("{other:?}"),
                    }
                }
            })
            .await
            .unwrap();
            self.control.stop().await.unwrap();
            assert!(TcpStream::connect(self.address).await.is_err());
        }

        async fn post(&self, path: &str, body: &str) -> String {
            self.raw(&format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",self.key,body.len())).await
        }

        async fn raw(&self, request: &str) -> String {
            let mut socket = TcpStream::connect(self.address).await.unwrap();
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut reply = String::new();
            let _ = socket.read_to_string(&mut reply).await;
            reply
        }

        async fn mock(&self, body: &str, sse: bool) -> (String, Value) {
            let (mut socket, _) = timeout(Duration::from_secs(4), self.upstream.accept())
                .await
                .unwrap()
                .unwrap();
            let (head, msg) = read_http(&mut socket).await;
            assert!(head.contains("accept-encoding: identity"));
            assert!(head.contains("connection: close"));
            assert!(head.contains("fixture-upstream"));
            assert!(!head.contains(&self.key));
            let mime = if sse {
                "text/event-stream"
            } else {
                "application/json"
            };
            socket.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            (head, msg)
        }
    }

    async fn read_http(socket: &mut TcpStream) -> (String, Value) {
        let mut buf = Vec::new();
        while !buf.ends_with(b"\r\n\r\n") {
            buf.push(socket.read_u8().await.unwrap());
        }
        let header = String::from_utf8(buf).unwrap().to_ascii_lowercase();
        let len = header
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; len];
        socket.read_exact(&mut body).await.unwrap();
        (header, serde_json::from_slice(&body).unwrap())
    }

    const CHAT: &str = "/v1/chat/completions";
    const DONE: &str = ": comment\r\nid: 12\r\nevent: completion\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\r\n\r\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n";

    #[tokio::test]
    async fn real_invocations_preserve_four_wires_and_translate_three() {
        if !isolated("real_invocations_preserve_four_wires_and_translate_three") {
            return;
        }
        for (kind, wire, path, mut body) in [
            (
                "codex",
                OpenAiResponses,
                "/v1/responses",
                json!({"model":"caller","input":"question","max_output_tokens":42}),
            ),
            (
                "claude",
                AnthropicMessages,
                "/v1/messages",
                json!({"messages":[{"role":"user","content":"question"}],"max_tokens":42}),
            ),
            (
                "opencode",
                OpenAiChat,
                CHAT,
                json!({"messages":[],"max_completion_tokens":42}),
            ),
            (
                "gemini",
                GeminiHttp,
                "/v1beta/models/agent:generateContent",
                json!({"contents":[{"parts":[{"text":"question"}]}],"generationConfig":{"maxOutputTokens":42}}),
            ),
        ] {
            for upstream in
                [wire, OpenAiChat]
                    .into_iter()
                    .take(if wire == OpenAiChat { 1 } else { 2 })
            {
                let run = Run::start(kind, upstream).await;
                let translated = upstream != wire;
                if translated {
                    let mut unsupported = body.clone();
                    unsupported["unrepresentable"] = true.into();
                    let response = run.post(path, &unsupported.to_string()).await;
                    assert!(
                        response.starts_with("HTTP/1.1 400 ")
                            && response.contains("unsupported_relay_feature")
                    );
                    assert!(
                        timeout(Duration::from_millis(20), run.upstream.accept())
                            .await
                            .is_err()
                    );
                }
                let snapshot = body.to_string();
                let (response, events) = match upstream {
                    OpenAiResponses => (
                        r#"{"output_text":"hello","usage":{"input_tokens":11,"output_tokens":7}}"#,
                        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":7}}}\n\n",
                    ),
                    AnthropicMessages => (
                        r#"{"type":"message","content":[{"type":"text","text":"hello"}],"usage":{"input_tokens":9,"cache_read_input_tokens":2,"output_tokens":7}}"#,
                        "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":9,\"cache_read_input_tokens\":2}}}\n\nevent: message_delta\ndata: {\"usage\":{\"output_tokens\":7}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    ),
                    GeminiHttp => (
                        r#"{"candidates":[{"text":"hello"}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":7}}"#,
                        "data: {\"usageMetadata\":{\"promptTokenCount\":11,\"candidatesTokenCount\":7}}\n\n",
                    ),
                    _ => (
                        r#"{"choices":[{"message":{"content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7}}"#,
                        DONE,
                    ),
                };
                let (result, (head, request)) =
                    tokio::join!(run.post(path, &snapshot), run.mock(response, false));
                assert!(
                    result.starts_with("HTTP/1.1 200 ") && result.contains("hello"),
                    "{kind} {result}"
                );
                if translated {
                    assert_eq!(request["max_tokens"], 42);
                    assert!(head.starts_with("post /v1/chat/completions "));
                } else {
                    if wire != GeminiHttp {
                        body["model"] = "chosen".into();
                    }
                    assert_eq!(request, body);
                }
                let stream_path = if wire == GeminiHttp {
                    "/v1/models/agent:streamGenerateContent?alt=sse"
                } else {
                    path
                };
                let mut data = body.clone();
                if wire != GeminiHttp {
                    data["stream"] = true.into();
                }
                let text = data.to_string();
                let (result, (head, _)) =
                    tokio::join!(run.post(stream_path, &text), run.mock(events, true));
                if translated {
                    assert!(result.contains("hello"));
                    assert!(result.contains(match wire {
                        OpenAiResponses => "response.completed",
                        AnthropicMessages => "message_stop",
                        _ => "STOP",
                    }));
                } else {
                    assert!(result.ends_with(events));
                    if wire == GeminiHttp {
                        assert!(head.contains("/v1/models/chosen:streamgeneratecontent?alt=sse"));
                    }
                }
                if translated {
                    let tool = concat!(
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-a\",\"function\":{\"name\":\"read\",\"arguments\":\"{\"}}]}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let (reply, _) =
                        tokio::join!(run.post(stream_path, &text), run.mock(tool, true));
                    assert!(
                        reply.contains("call-a") && reply.contains("read"),
                        "{kind} {reply}"
                    );
                    assert!(reply.contains(match wire {
                        OpenAiResponses => "response.function_call_arguments.done",
                        AnthropicMessages => "input_json_delta",
                        _ => "functionCall",
                    }));
                    assert!(run.meter.has_unknown());
                }
                if translated {
                    let (reply, _) = tokio::join!(
                        run.post(path, &snapshot),
                        run.mock(r#"{"choices":["broken"]}"#, false)
                    );
                    assert!(reply.starts_with("HTTP/1.1 502 "));
                }
                let events = run.events.lock().unwrap().clone();
                assert_eq!(events.len(), 2, "{kind}");
                for e in events {
                    assert_eq!(
                        (e.origin, e.role),
                        (UsageOrigin::RelayBrain, CapabilityRole::Brain)
                    );
                    assert_eq!((e.usage.input_tokens, e.usage.output_tokens), (11, 7));
                }
                run.finish().await;
            }
        }
    }

    #[tokio::test]
    async fn framing_status_and_stream_boundaries() {
        if !isolated("framing_status_and_stream_boundaries") {
            return;
        }
        let run = Run::start("opencode", OpenAiChat).await;
        let start = format!(
            "POST {CHAT} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\n",
            run.key
        );
        for (status, extra) in [
            (
                400,
                "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n".to_owned(),
            ),
            (
                400,
                "Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}".into(),
            ),
            (400, "Upgrade: websocket\r\n\r\n".into()),
            (
                400,
                "Content-Length: 2\r\n\r\n{}GET / HTTP/1.1\r\n\r\n".into(),
            ),
            (
                400,
                "Transfer-Encoding: chunked\r\n\r\n0\r\nContent-Length: 3\r\n\r\n".into(),
            ),
            (400, "Transfer-Encoding: chunked\r\n\r\nZ\r\n".into()),
            (
                400,
                format!("Transfer-Encoding: chunked\r\n\r\n{}\r\n", "a".repeat(1025)),
            ),
            (411, "\r\n".into()),
            (413, "Content-Length: 33554433\r\n\r\n".into()),
            (413, "Transfer-Encoding: chunked\r\n\r\n2000001\r\n".into()),
            (415, "Content-Encoding: gzip\r\n\r\n".into()),
            (417, "Expect: unsupported\r\n\r\n".into()),
            (431, format!("X: {}\r\n\r\n", "a".repeat(32768))),
            (431, format!("{}\r\n", "X: a\r\n".repeat(100))),
            (
                431,
                format!(
                    "Transfer-Encoding: chunked\r\n\r\n0\r\nX: {}\r\n\r\n",
                    "a".repeat(8192)
                ),
            ),
        ] {
            let reply = run.raw(&format!("{start}{extra}")).await;
            assert!(
                reply.starts_with(&format!("HTTP/1.1 {status} ")),
                "{status}: {reply}"
            );
        }
        for (status, request) in [
            (
                401,
                format!("POST {CHAT} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            ),
            (404, "POST /v1/models?key=bad HTTP/1.1\r\n\r\n".into()),
            (405, "CONNECT invalid HTTP/1.1\r\n\r\n".into()),
        ] {
            assert!(
                run.raw(&request)
                    .await
                    .starts_with(&format!("HTTP/1.1 {status} "))
            );
        }
        assert!(
            timeout(Duration::from_millis(20), run.upstream.accept())
                .await
                .is_err()
        );
        let mut parked = Vec::new();
        for _ in 0..4 {
            let mut parked_socket = TcpStream::connect(run.address).await.unwrap();
            parked_socket
                .write_all(
                    format!("{start}Expect: 100-continue\r\nContent-Length: 2\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
            let mut interim = [0; 25];
            parked_socket.read_exact(&mut interim).await.unwrap();
            assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
            parked.push(parked_socket);
        }
        let mut fifth = TcpStream::connect(run.address).await.unwrap();
        fifth.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        assert!(
            timeout(Duration::from_millis(20), fifth.read_u8())
                .await
                .is_err()
        );
        drop(parked);
        let mut rejected = String::new();
        fifth.read_to_string(&mut rejected).await.unwrap();
        assert!(rejected.starts_with("HTTP/1.1 405 "));
        let mut socket = TcpStream::connect(run.address).await.unwrap();
        socket
            .write_all(
                format!("{start}Expect: 100-continue\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut interim = [0; 25];
        socket.read_exact(&mut interim).await.unwrap();
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
        socket
            .write_all(b"1;foo=bar\r\n{\r\n1\r\n}\r\n0\r\nX-Ok: yes\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        tokio::join!(run.mock("{}", false), async {
            socket.read_to_string(&mut reply).await.unwrap()
        });
        assert!(reply.starts_with("HTTP/1.1 200 ") && reply.contains("Connection: close"));
        assert!(run.meter.has_unknown() && run.events.lock().unwrap().is_empty());
        let (reply, _) = tokio::join!(run.post(CHAT, "{}"), run.mock("invalid", false));
        assert!(reply.starts_with("HTTP/1.1 502 "));
        let oversized = format!(": {}\n\n", "a".repeat(1024 * 1024));
        let (reply, _) = tokio::join!(
            run.post(CHAT, r#"{"stream":true}"#),
            run.mock(&oversized, true)
        );
        assert!(reply.starts_with("HTTP/1.1 200 ") && reply.len() <= 1024 * 1024 + 100);
        assert_eq!(reply.matches("HTTP/1.1").count(), 1);
        assert!(!reply.ends_with("\n\n"));
        let reply = run.post(CHAT, "{}").await;
        assert!(reply.starts_with("HTTP/1.1 504 "));
        run.finish().await;
    }

    #[tokio::test]
    async fn cancellation_drops_upstream_while_downstream_is_stalled() {
        if !isolated("cancellation_drops_upstream_while_downstream_is_stalled") {
            return;
        }
        let run = Run::start("opencode", OpenAiChat).await;
        let mut client = TcpStream::connect(run.address).await.unwrap();
        client.write_all(format!("POST {CHAT} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{{\"stream\":true}}",run.key).as_bytes()).await.unwrap();
        let (mut upstream, _) = run.upstream.accept().await.unwrap();
        read_http(&mut upstream).await;
        upstream
            .write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\n\r\n",
            )
            .await
            .unwrap();
        let block = format!(": {}\n\n", "z".repeat(16 * 1024 - 4));
        while let Ok(result) = timeout(
            Duration::from_millis(20),
            upstream.write_all(block.as_bytes()),
        )
        .await
        {
            result.unwrap();
        }
        let request_id = run.request_id;
        timeout(Duration::from_millis(100), async {
            let mut byte = [0];
            let (closed, acknowledgement) = tokio::join!(
                upstream.read(&mut byte),
                run.control.shell(ShellRequest::Cancel { request_id })
            );
            assert_eq!(acknowledgement.unwrap(), IpcResponse::Accepted);
            assert!(!matches!(closed, Ok(1)));
            assert!(TcpStream::connect(run.address).await.is_err());
        })
        .await
        .unwrap();
        run.control.stop().await.unwrap();
    }

    #[tokio::test]
    async fn anthropic_beta_query_passes_through_and_refuses_translation() {
        if !isolated("anthropic_beta_query_passes_through_and_refuses_translation") {
            return;
        }
        let body = json!({"messages":[{"role":"user","content":"question"}],"max_tokens":42});
        let snapshot = body.to_string();
        let passthrough = Run::start("claude", AnthropicMessages).await;
        let (reply, (head, request)) = tokio::join!(
            passthrough.post("/v1/messages?beta=true", &snapshot),
            passthrough.mock(
                r#"{"type":"message","content":[{"type":"text","text":"hello"}],"usage":{"input_tokens":11,"output_tokens":7}}"#,
                false
            )
        );
        assert!(
            reply.starts_with("HTTP/1.1 200 ") && reply.contains("hello"),
            "{reply}"
        );
        assert!(head.starts_with("post /v1/messages?beta=true "), "{head}");
        let mut expected = body;
        expected["model"] = "chosen".into();
        assert_eq!(request, expected);
        passthrough.finish().await;

        let translated = Run::start("claude", OpenAiChat).await;
        let rejected = translated.post("/v1/messages?beta=true", &snapshot).await;
        assert!(
            rejected.starts_with("HTTP/1.1 400 ") && rejected.contains("unsupported_relay_feature"),
            "{rejected}"
        );
        assert!(
            timeout(Duration::from_millis(20), translated.upstream.accept())
                .await
                .is_err()
        );
        translated.finish().await;
    }
}
