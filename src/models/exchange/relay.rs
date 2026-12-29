//! One loopback listener and one validated upstream per foreground invocation.
//! Each socket carries one POST. Dropping the listener task drops all streams.
mod translate;

use super::{AtomicOutputState, OutputState, bounded::AttemptGuard, usage::Billing};
use crate::{
    config::shell::RelayAdmission,
    connect::descriptor::ShellKind,
    models::{
        Ctx, ResolvedRoute, SessionMeter, UsageOrigin,
        WireProtocol::{self, *},
        brain::{gemini_http, transport::Transport},
    },
};
use futures::{StreamExt, stream::FuturesUnordered};
use serde_json::Value;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout_at},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_HEADERS: usize = 100;
const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHUNK_LINE: usize = 1024;
const MAX_TRAILER_BYTES: usize = 8 * 1024;
const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;
const IO_BLOCK_BYTES: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 4;

const BAD: u16 = 400;
const GATEWAY: u16 = 502;
// Internal sentinel, mapped to a client error before writing the status line.
const FEATURE: u16 = 1;
type Result<T> = std::result::Result<T, u16>;
type Input = BufReader<TcpStream>;

pub(crate) struct Relay {
    pub(crate) base: String,
    pub(crate) key: Zeroizing<String>,
    _shutdown: tokio_util::sync::DropGuard,
}

pub(crate) struct Dispatch {
    pub admission: RelayAdmission,
    pub meter: SessionMeter,
    pub ctx: Ctx,
}

struct Server {
    ctx: Ctx,
    key: Zeroizing<String>,
    source: WireProtocol,
    billing: Billing,
    transport: Transport,
    streaming: Option<Transport>,
}

pub(crate) async fn listen(dispatch: Dispatch, kind: ShellKind) -> Result<Relay> {
    let Dispatch {
        admission:
            RelayAdmission {
                plan,
                key: credential,
                pending,
            },
        meter,
        ctx,
    } = dispatch;
    let deadline = ctx.deadline;
    let cancel = ctx.cancellation_token.clone();
    let route = plan.route();
    let source = kind.relay_protocol().map_err(|_| BAD)?;
    let make = |stream| {
        let base = route.endpoint.as_str();
        let (endpoint, header) = match route.protocol {
            GeminiHttp => {
                let model = route.model.as_deref().ok_or(BAD)?;
                let url = if stream {
                    gemini_http::streaming_endpoint(base, model)
                } else {
                    gemini_http::endpoint(base, model)
                };
                // Transport accepts query-free bases. Set alt once at dispatch.
                (
                    url.trim_end_matches("?alt=sse").to_owned(),
                    "x-goog-api-key",
                )
            }
            AnthropicMessages => (base.to_owned(), "x-api-key"),
            _ => (base.to_owned(), "authorization"),
        };
        let mut client = Transport::new(&endpoint, credential.as_ref().map(|k| k.expose()), header)
            .map_err(|_| GATEWAY)?;
        client.public_http_headers.clone_from(&route.http_headers);
        Ok::<_, u16>(client)
    };
    if cancel.is_cancelled() {
        return Err(504);
    }
    let key = Zeroizing::new(format!(
        "{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    ));
    let server = Server {
        ctx,
        source,
        key: key.clone(),
        transport: make(false)?,
        streaming: (route.protocol == GeminiHttp)
            .then(|| make(true))
            .transpose()?,
        billing: Billing::new(route, &meter, &pending),
    };
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| GATEWAY)?;
    let base = format!("http://{}", listener.local_addr().map_err(|_| GATEWAY)?);
    let stop = cancel.child_token();
    let guard = stop.clone().drop_guard();
    tokio::spawn(async move {
        let mut connections = FuturesUnordered::new();
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                _ = connections.next(), if !connections.is_empty() => (),
                incoming = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                    let Ok((socket, _)) = incoming else { break };
                    connections.push(server.serve(socket, deadline));
                }
            }
        }
    });
    Ok(Relay {
        base,
        key,
        _shutdown: guard,
    })
}

struct Head {
    length: Option<usize>,
    expect: bool,
    gemini_stream: bool,
    beta_query: bool,
    version: Option<String>,
    beta: Option<String>,
}

async fn line<'a>(
    input: &mut Input,
    buf: &'a mut Vec<u8>,
    max: usize,
    error: u16,
) -> Result<&'a str> {
    buf.clear();
    input
        .take(max as u64 + 1)
        .read_until(b'\n', buf)
        .await
        .map_err(|_| BAD)?;
    if buf.len() > max {
        return Err(error);
    }
    let bytes = buf.strip_suffix(b"\r\n").ok_or(BAD)?;
    if bytes.iter().any(|&b| (b < 32 && b != b'\t') || b == 127) {
        return Err(BAD);
    }
    std::str::from_utf8(bytes).map_err(|_| BAD)
}

fn field(line: &str) -> Result<(String, &str)> {
    let (name, value) = line.split_once(':').ok_or(BAD)?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        return Err(BAD);
    }
    Ok((name.to_ascii_lowercase(), value.trim_matches([' ', '\t'])))
}

fn path(target: &str) -> Result<(WireProtocol, bool, bool)> {
    Ok(match target {
        "/v1/responses" => (OpenAiResponses, false, false),
        "/v1/messages" => (AnthropicMessages, false, false),
        "/v1/messages?beta=true" => (AnthropicMessages, false, true),
        "/v1/chat/completions" => (OpenAiChat, false, false),
        _ => {
            let (model, action) = target
                .strip_prefix("/v1beta/models/")
                .or_else(|| target.strip_prefix("/v1/models/"))
                .and_then(|s| s.split_once(':'))
                .ok_or(404u16)?;
            if model.is_empty() || model.contains(['/', '?', '#']) {
                return Err(404);
            }
            (
                GeminiHttp,
                match action {
                    "generateContent" => false,
                    "streamGenerateContent?alt=sse" => true,
                    _ => return Err(404),
                },
                false,
            )
        }
    })
}

async fn head(input: &mut Input, server: &Server) -> Result<Head> {
    let mut buf = Vec::new();
    let start = line(input, &mut buf, MAX_HEADER_BYTES, 431).await?;
    let mut parts = start.split(' ');
    if parts.next() != Some("POST") {
        return Err(405);
    }
    let (source, gemini_stream, beta_query) = path(parts.next().ok_or(BAD)?)?;
    if parts.next() != Some("HTTP/1.1") || parts.next().is_some() {
        return Err(BAD);
    }
    if source != server.source {
        return Err(FEATURE);
    }
    let mut remaining = MAX_HEADER_BYTES - buf.len();
    let mut head = Head {
        length: None,
        expect: false,
        gemini_stream,
        beta_query,
        version: None,
        beta: None,
    };
    let (mut host, mut auth, mut chunked, mut json) = (false, false, false, false);
    for count in 0..=MAX_HEADERS {
        let raw = line(input, &mut buf, remaining, 431).await?;
        remaining -= raw.len() + 2;
        if raw.is_empty() {
            break;
        }
        if count == MAX_HEADERS {
            return Err(431);
        }
        let (name, value) = field(raw)?;
        match name.as_str() {
            "host" if !host && !value.is_empty() => host = true,
            "authorization" | "x-api-key" | "x-goog-api-key" => {
                let token = match name.as_str() {
                    "authorization" => value
                        .split_once(' ')
                        .filter(|(t, _)| t.eq_ignore_ascii_case("bearer"))
                        .map(|(_, v)| v),
                    "x-api-key" if source == AnthropicMessages => Some(value),
                    "x-goog-api-key" if source == GeminiHttp => Some(value),
                    _ => None,
                };
                if auth || token != Some(server.key.as_str()) {
                    return Err(401);
                }
                auth = true;
            }
            "content-length" if head.length.is_none() && !chunked => {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(BAD);
                }
                let n = value.parse().map_err(|_| 413u16)?;
                head.length = Some(n);
            }
            "transfer-encoding"
                if !chunked && head.length.is_none() && value.eq_ignore_ascii_case("chunked") =>
            {
                chunked = true
            }
            "connection"
                if value
                    .split(',')
                    .any(|v| v.trim().eq_ignore_ascii_case("upgrade")) =>
            {
                return Err(BAD);
            }
            "host" | "upgrade" | "transfer-encoding" | "content-length" => return Err(BAD),
            "content-type" => {
                if json
                    || !value
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("application/json")
                {
                    return Err(415);
                }
                json = true;
            }
            "content-encoding" if !value.eq_ignore_ascii_case("identity") => return Err(415),
            "expect" => {
                if head.expect || !value.eq_ignore_ascii_case("100-continue") {
                    return Err(417);
                }
                head.expect = true;
            }
            "anthropic-version" => head.version = Some(value.into()),
            "anthropic-beta" => head.beta = Some(value.into()),
            _ => {}
        }
    }
    if !host {
        return Err(BAD);
    }
    if !auth {
        return Err(401);
    }
    if !chunked && head.length.is_none() {
        return Err(411);
    }
    if head.length.is_some_and(|n| n > MAX_REQUEST_BYTES) {
        return Err(413);
    }
    if !json {
        return Err(415);
    }
    Ok(head)
}

async fn body(input: &mut Input, head: &Head) -> Result<Vec<u8>> {
    if head.expect {
        input
            .get_mut()
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .map_err(|_| BAD)?;
    }
    let mut buf = Vec::new();
    let mut body = Vec::new();
    loop {
        let n = if let Some(n) = head.length {
            n
        } else {
            let chunk = line(input, &mut buf, MAX_CHUNK_LINE, BAD).await?;
            let hex = chunk.split(';').next().ok_or(BAD)?;
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(BAD);
            }
            usize::from_str_radix(hex, 16).map_err(|_| 413u16)?
        };
        if n > MAX_REQUEST_BYTES - body.len() {
            return Err(413);
        }
        if n == 0 && head.length.is_none() {
            let mut remaining = MAX_TRAILER_BYTES;
            loop {
                let trailer = line(input, &mut buf, remaining, 431).await?;
                if trailer.is_empty() {
                    break;
                }
                remaining -= trailer.len() + 2;
                match field(trailer)?.0.as_str() {
                    "content-length" | "transfer-encoding" | "host" | "authorization"
                    | "x-api-key" | "x-goog-api-key" | "connection" | "upgrade" => return Err(BAD),
                    _ => {}
                }
            }
            break;
        }
        let start = body.len();
        body.resize(start + n, 0);
        input
            .read_exact(&mut body[start..])
            .await
            .map_err(|_| BAD)?;
        if head.length.is_some() {
            break;
        }
        if !line(input, &mut buf, 2, BAD).await?.is_empty() {
            return Err(BAD);
        }
    }
    if !input.buffer().is_empty() {
        return Err(BAD);
    }
    Ok(body)
}

#[derive(Default)]
struct Final(AtomicOutputState);

impl Final {
    async fn send(&self, client: &mut TcpStream, bytes: &[u8]) -> Result<()> {
        let n = client.write(bytes).await.map_err(|_| GATEWAY)?;
        if n == 0
            || !self
                .0
                .transition(OutputState::Draft, OutputState::OutputCommitted)
        {
            return Err(GATEWAY);
        }
        client.write_all(&bytes[n..]).await.map_err(|_| GATEWAY)
    }
}

impl Drop for Final {
    fn drop(&mut self) {
        let _ = self.0.transition(self.0.load(), OutputState::Aborted);
    }
}

impl Server {
    async fn serve(&self, socket: TcpStream, deadline: Instant) {
        let mut input = BufReader::with_capacity(IO_BLOCK_BYTES, socket);
        let output = Final::default();
        let route = self.billing.route().unwrap();
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(route.timeout_secs))
            .map_or(deadline, |d| d.min(deadline));
        let result = timeout_at(deadline, self.exchange(&mut input, &output, route))
            .await
            .unwrap_or(Err(504));
        if let Err(status) = result {
            if output.0.load() != OutputState::Draft {
                return;
            }
            let (status, code) = match status {
                FEATURE => (400, "unsupported_relay_feature"),
                GATEWAY | 504 => (status, "relay_upstream_error"),
                _ => (status, "invalid_relay_request"),
            };
            let reason = reqwest::StatusCode::from_u16(status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("Error");
            let msg = format!(
                "HTTP/1.1 {status} {reason}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{{\"error\":{{\"code\":\"{code}\"}}}}"
            );
            if output.send(input.get_mut(), msg.as_bytes()).await.is_err() {
                return;
            }
        }
        let _ = output
            .0
            .transition(OutputState::OutputCommitted, OutputState::Settled);
    }

    async fn exchange(
        &self,
        input: &mut Input,
        output: &Final,
        route: &ResolvedRoute,
    ) -> Result<()> {
        let head = head(input, self).await?;
        let mut raw = body(input, &head).await?;
        let mut data: Value = serde_json::from_slice(&raw).map_err(|_| BAD)?;
        if !data.is_object() {
            return Err(BAD);
        }
        let streaming = if self.source == GeminiHttp {
            head.gemini_stream
        } else {
            match data.get("stream") {
                None => false,
                Some(v) => v.as_bool().ok_or(BAD)?,
            }
        };
        let translated = self.source != route.protocol;
        if translated {
            if head.beta_query || head.beta.is_some() {
                return Err(FEATURE);
            }
            data = translate::request(self.source, data, streaming).ok_or(FEATURE)?;
        }
        let model = route.model.as_deref();
        let override_model =
            route.protocol != GeminiHttp && model.is_some() && data["model"].as_str() != model;
        if override_model {
            data["model"] = model.into();
        }
        if translated || override_model {
            raw = serde_json::to_vec(&data).map_err(|_| BAD)?;
        }
        drop(data);
        let request = match route.protocol {
            OpenAiChat => self.transport.post("/chat/completions"),
            OpenAiResponses => self.transport.post("/responses"),
            AnthropicMessages => {
                let mut request = self.transport.post("/messages").header(
                    "anthropic-version",
                    head.version.as_deref().unwrap_or("2023-06-01"),
                );
                if head.beta_query {
                    request = request.query(&[("beta", "true")]);
                }
                if let Some(beta) = head.beta {
                    request = request.header("anthropic-beta", beta);
                }
                request
            }
            GeminiHttp if streaming => self
                .streaming
                .as_ref()
                .ok_or(GATEWAY)?
                .post("")
                .query(&[("alt", "sse")]),
            GeminiHttp => self.transport.post(""),
            _ => return Err(FEATURE),
        };
        let mut attempt =
            AttemptGuard::start(&self.ctx, &self.billing, None, UsageOrigin::RelayBrain)
                .await
                .map_err(|_| GATEWAY)?;
        let upstream = request
            .version(reqwest::Version::HTTP_11)
            .header("connection", "close")
            .header("accept-encoding", "identity")
            .header(
                "accept",
                if streaming {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            )
            .header("content-type", "application/json")
            .body(raw)
            .send()
            .await
            .map_err(upstream_error)?;
        if !upstream.status().is_success()
            || upstream
                .headers()
                .get("content-encoding")
                .is_some_and(|v| v != "identity")
        {
            return Err(if upstream.status().as_u16() == 504 {
                504
            } else {
                GATEWAY
            });
        }
        let is_sse = upstream
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/event-stream"));
        if is_sse != streaming {
            return Err(GATEWAY);
        }
        let client = input.get_mut();
        let mut stream = upstream.bytes_stream();
        let mut buf = Vec::new();
        if !streaming {
            while let Some(block) = stream.next().await {
                let block = block.map_err(upstream_error)?;
                if block.len() > MAX_REQUEST_BYTES - buf.len() {
                    return Err(GATEWAY);
                }
                buf.extend_from_slice(&block);
            }
            let value: Value = serde_json::from_slice(&buf).map_err(|_| GATEWAY)?;
            if !value.is_object() {
                return Err(GATEWAY);
            }
            attempt.observe(&value);
            if translated {
                buf = translate::Reply::new(self.source).complete(&value)?;
            }
            output.send(client, b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n").await?;
            return client.write_all(&buf).await.map_err(|_| GATEWAY);
        }
        let mut reply = translated.then(|| translate::Reply::new(self.source));
        let mut line_start = 0;
        while let Some(block) = stream.next().await {
            let block = block.map_err(upstream_error)?;
            for part in block.chunks(IO_BLOCK_BYTES) {
                for line in part.split_inclusive(|b| *b == b'\n') {
                    if line.len() > MAX_SSE_EVENT_BYTES - buf.len() {
                        return Err(GATEWAY);
                    }
                    buf.extend_from_slice(line);
                    if !line.ends_with(b"\n") {
                        continue;
                    }
                    if !matches!(&buf[line_start..], b"\r\n" | b"\n") {
                        line_start = buf.len();
                        continue;
                    }
                    let decoded = event_data(&buf);
                    if let Some(event) = if translated {
                        decoded?
                    } else {
                        decoded.unwrap_or(None)
                    } {
                        if let Some(value) = &event {
                            attempt.observe(value);
                        }
                        if let Some(reply) = &mut reply {
                            let bytes = reply.event(event.as_ref())?;
                            send_event(client, output, &bytes).await?;
                        }
                    }
                    buf.clear();
                    line_start = 0;
                }
                if !translated {
                    send_event(client, output, part).await?;
                }
            }
        }
        if !buf.is_empty() {
            return Err(GATEWAY);
        }
        if let Some(reply) = &mut reply {
            send_event(client, output, &reply.event(None)?).await?;
        }
        if output.0.load() == OutputState::Draft {
            return Err(GATEWAY);
        }
        Ok(())
    }
}

fn upstream_error(error: reqwest::Error) -> u16 {
    if error.is_timeout() { 504 } else { GATEWAY }
}

async fn send_event(client: &mut TcpStream, output: &Final, bytes: &[u8]) -> Result<()> {
    if !bytes.is_empty() && output.0.load() == OutputState::Draft {
        output
            .send(
                client,
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\n\r\n",
            )
            .await?;
    }
    client.write_all(bytes).await.map_err(|_| GATEWAY)
}

// The raw bytes, including comments, ids and [DONE], never pass through a codec.
fn event_data(buf: &[u8]) -> Result<Option<Option<Value>>> {
    let mut data = String::new();
    for line in std::str::from_utf8(buf).map_err(|_| GATEWAY)?.lines() {
        if let Some(s) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(s.strip_prefix(' ').unwrap_or(s));
        }
    }
    match data.trim() {
        "" => Ok(None),
        "[DONE]" => Ok(Some(None)),
        s => serde_json::from_str(s)
            .map(|v| Some(Some(v)))
            .map_err(|_| GATEWAY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::CapabilityRole;
    use futures::FutureExt;
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn relay_and_native_settle_once_on_the_same_pending_lock() {
        use crate::models::{BrainPlan, Catalog, RoutePlan, SessionMeter, Tariff};
        let app = crate::config::AppConfig::from_toml_str(
            r#"
            version=1
            [routing]
            brain="local"
            [providers.local]
            kind="openai-compat"
            model="fixture"
            endpoint="http://127.0.0.1:1/v1"
        "#,
        )
        .unwrap();
        let BrainPlan::Remote(mut route) =
            RoutePlan::resolve(&app, &Catalog::builtin()).unwrap().brain
        else {
            panic!()
        };
        route.tariff = Some(Tariff::Flat {
            fresh_in_nano: 1000,
            cached_in_nano: 1000,
            out_nano: 1000,
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let meter =
            SessionMeter::new(Some(50)).with_usage_sink(Arc::new(move |e| tx.send(e).unwrap()));
        let pending = Arc::default();
        let billing = Billing::new(&route, &meter, &pending);
        let ctx = super::super::bounded::tests::context();
        let mut relay = AttemptGuard::start(&ctx, &billing, None, UsageOrigin::RelayBrain)
            .await
            .unwrap();
        relay.observe(
            &event_data(b"data: {\"usage\":{\"input_tokens\":1}}\r\n\r\n")
                .unwrap()
                .flatten()
                .unwrap(),
        );
        relay.observe(&json!({"usage":{"input_tokens":8}}));
        relay.observe(&json!({"usage":{"output_tokens":2}}));
        let native = AttemptGuard::start(&ctx, &billing, None, UsageOrigin::NativeBrain);
        tokio::pin!(native);
        assert!(native.as_mut().now_or_never().is_none());
        drop(relay);
        let event = rx.try_recv().unwrap();
        assert_eq!(
            (event.origin, event.role, event.usage.output_tokens),
            (UsageOrigin::RelayBrain, CapabilityRole::Brain, 2)
        );
        assert_eq!(meter.known_micro_usd(), 10);
        let mut native = native.await.unwrap();
        native.observe(&json!({"response":{"usage":{"input_tokens":5}}}));
        drop(native);
        assert_eq!(rx.try_recv().unwrap().origin, UsageOrigin::NativeBrain);
        let mut partial = AttemptGuard::start(&ctx, &billing, None, UsageOrigin::RelayBrain)
            .await
            .unwrap();
        partial.observe(&json!({"usage":{"input_tokens":8}}));
        drop(partial);
        assert!(meter.has_unknown() && rx.try_recv().is_err());
        assert_eq!(meter.known_micro_usd(), 15);
    }
}
