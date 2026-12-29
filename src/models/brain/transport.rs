//! Shared transport for model streams. Dropping a stream drops its producer and socket.
use std::{future::Future, io, net::SocketAddr, time::Duration};

use futures::{
    FutureExt, SinkExt, StreamExt, TryStreamExt,
    io::{AsyncBufReadExt, AsyncReadExt},
    stream,
};
use reqwest::{
    Client, RequestBuilder,
    header::{CONTENT_TYPE, HeaderMap, HeaderValue},
};
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::mpsc,
    time::sleep_until,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{
        Error as WsError, Message, client::IntoClientRequest, error::ProtocolError,
        protocol::frame::coding::CloseCode,
    },
};
use url::Url;
use zeroize::Zeroizing;

use super::trace;
use crate::config::PublicHttpHeaders;
use crate::models::{Ctx, ModelError, Output};

mod proxy;

pub(in crate::models) const MAX_TRANSPORT_RETRIES: usize = super::MAX_RETRIES;
pub(in crate::models) const MAX_LENGTH_RECOVERIES: usize = 1;
pub(in crate::models) const MAX_EMPTY_RECOVERIES: usize = 2;
pub(crate) const MAX_SCHEMA_CORRECTIONS: usize = 3;
pub(in crate::models) const MAX_SCHEMA_STREAK: usize = 6;
pub(in crate::models) const MAX_WIRE_ATTEMPTS: usize = 9;

pub(in crate::models) fn ollama_endpoint(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/api/chat") {
        return base.to_owned();
    }
    format!("{}/api/chat", base.strip_suffix("/api").unwrap_or(base))
}

pub(in crate::models) fn disable_thinking(profile: &super::ProfileConfig) -> bool {
    let is_official_openai = profile
        .endpoint_url()
        .is_ok_and(|s| Url::parse(s).is_ok_and(|url| url.host_str() == Some("api.openai.com")));
    !profile.thinking.unwrap_or(is_official_openai)
}

pub struct Events<T>(mpsc::Sender<Result<T, ModelError>>);

impl<T> Events<T> {
    pub async fn emit(&self, event: T) -> Result<(), ModelError> {
        self.0
            .send(Ok(event))
            .await
            .map_err(|_| ModelError::Cancelled)
    }
}

pub fn output<T: Send + 'static, F>(ctx: Ctx, run: impl FnOnce(Events<T>) -> F) -> Output<T>
where
    F: Future<Output = Result<(), ModelError>> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(8);
    // Keep legacy unbound adapter streams compatible. Only Owner-bound
    // exchanges need typed numeric rejection details for the terminal reply.
    let bound = crate::models::exchange::ExchangeContext::current().is_some();
    let work = run(Events(tx.clone()));
    let driver = async move {
        if let Err(error) = work.await {
            let error = match error {
                ModelError::Http { message, .. } if !bound => ModelError::Transport(message),
                ModelError::Rpc { message, .. } if !bound => ModelError::Protocol(message),
                ModelError::Io { message, .. } if !bound => ModelError::Transport(message.into()),
                other => other,
            };
            let _ = tx.send(Err(error)).await;
        }
    }
    .fuse()
    .boxed();
    // One absolute deadline covers DNS, both address families, streaming and retries.
    let deadline = Box::pin(async move { sleep_until(ctx.deadline).await });
    stream::try_unfold(
        (deadline, ctx.cancellation_token, rx, driver),
        |(mut deadline, token, mut rx, mut driver)| async move {
            let next = tokio::select! {
                biased;
                _ = token.cancelled() => return Err(ModelError::Cancelled),
                _ = &mut deadline => return Err(ModelError::DeadlineExceeded),
                item = rx.recv() => item,
                () = &mut driver => rx.recv().await,
            }
            .transpose()?;
            Ok(next.map(|value| (value, (deadline, token, rx, driver))))
        },
    )
    .boxed()
}

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(in crate::models) fn transport_error(
    message: &'static str,
    mut error: &(dyn std::error::Error + 'static),
) -> ModelError {
    let https = error
        .downcast_ref::<reqwest::Error>()
        .is_some_and(|e| e.is_connect() && e.url().is_some_and(|url| url.scheme() == "https"));
    loop {
        if https && let Some(io) = error.downcast_ref::<io::Error>() {
            if let Some(source) = io.get_ref()
                && io.kind() != io::ErrorKind::InvalidData
            {
                error = source;
                continue;
            }
            if io.kind() == io::ErrorKind::InvalidData {
                return ModelError::Transport(format!("{message}: TLS handshake failed"));
            }
        }
        if https && !error.is::<reqwest::Error>() && error.to_string().contains("certificate") {
            return ModelError::Transport(format!("{message}: TLS handshake failed"));
        }
        #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
        if error.is::<native_tls::Error>() {
            return ModelError::Transport(format!("{message}: TLS handshake failed"));
        }
        if let Some(os_error) = error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
        {
            return ModelError::Io { os_error, message };
        }
        let Some(source) = error.source() else {
            return ModelError::Transport(message.into());
        };
        error = source;
    }
}

pub(in crate::models) async fn connect_tcp(url: &Url) -> Result<TcpStream, ModelError> {
    let (preferred, other) = resolve_tcp(url)
        .await
        .map_err(|e| transport_error("DNS lookup failed for WebSocket endpoint", &e))?;
    connect_addresses(&preferred, &other)
        .await
        .map_err(|e| transport_error("Cannot reach WebSocket endpoint", &e))
}

async fn resolve_tcp(url: &Url) -> io::Result<(Vec<SocketAddr>, Vec<SocketAddr>)> {
    let host = url
        .host_str()
        .ok_or(io::ErrorKind::InvalidInput)?
        .trim_matches(['[', ']']);
    let port = url
        .port_or_known_default()
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut addrs = tokio::net::lookup_host((host, port)).await?.peekable();
    let first = addrs
        .peek()
        .ok_or(io::ErrorKind::AddrNotAvailable)?
        .is_ipv4();
    Ok(addrs.partition(|addr| addr.is_ipv4() == first))
}

/// Don't wait for every IPv6 address to time out before trying IPv4, or vice versa.
async fn connect_addresses(
    preferred: &[SocketAddr],
    other: &[SocketAddr],
) -> io::Result<TcpStream> {
    let started = tokio::time::Instant::now();
    let result = race_addresses(preferred, other).await;
    tracing::debug!(
        connect_ms = started.elapsed().as_millis(),
        connected = result.is_ok(),
        "TCP connection"
    );
    result
}

async fn race_addresses(preferred: &[SocketAddr], other: &[SocketAddr]) -> io::Result<TcpStream> {
    let connect = TcpStream::connect(preferred);
    if other.is_empty() {
        return connect.await;
    }
    tokio::pin!(connect);
    tokio::select! {
        result = &mut connect => match result {
            Ok(socket) => Ok(socket),
            Err(_) => TcpStream::connect(other).await,
        },
        _ = tokio::time::sleep(Duration::from_millis(200)) => {
            let fallback = TcpStream::connect(other);
            tokio::pin!(fallback);
            futures::future::select_ok([connect, fallback]).await.map(|(socket, _)| socket)
        }
    }
}

#[derive(Clone)]
pub struct Transport {
    client: Client,
    base: Url,
    headers: HeaderMap,
    pub(in crate::models) public_http_headers: PublicHttpHeaders,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport").finish_non_exhaustive()
    }
}

pub fn parse_endpoint(endpoint: &str) -> Result<Url, ModelError> {
    let base =
        Url::parse(endpoint).map_err(|_| ModelError::Config("Invalid model endpoint".into()))?;
    if !matches!(base.scheme(), "http" | "https" | "ws" | "wss")
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(ModelError::Config(
            "Expected an HTTP or WebSocket base URL without credentials, query or fragment".into(),
        ));
    }
    Ok(base)
}

// Schannel does not read SSL_CERT_FILE. Keep its system roots and verification
// defaults, and give HTTP and WebSocket handshakes the same extra anchors.
#[cfg(all(target_os = "windows", target_arch = "aarch64"))]
fn native_connector(url: &Url) -> Result<Option<native_tls::TlsConnector>, ModelError> {
    if !matches!(url.scheme(), "https" | "wss") {
        return Ok(None);
    }
    let Some(path) = std::env::var_os("SSL_CERT_FILE") else {
        return Ok(None);
    };
    let invalid = || ModelError::Config("Cannot load certificates from SSL_CERT_FILE".into());
    let pem = std::fs::read_to_string(path).map_err(|_| invalid())?;
    let roots = native_tls::Certificate::stack_from_pem(pem.as_bytes()).map_err(|_| invalid())?;
    if roots.is_empty() {
        return Err(invalid());
    }
    let mut builder = native_tls::TlsConnector::builder();
    for root in roots {
        builder.add_root_certificate(root);
    }
    builder.build().map(Some).map_err(|_| invalid())
}

/// Use reqwest's system matcher, but never interpret a malformed selected
/// proxy as permission to send a diagnostic directly.
pub(in crate::models) fn http_proxied(url: &Url) -> Result<bool, ModelError> {
    use hyper_util::client::proxy::matcher::Matcher;
    use std::env;

    let invalid = || ModelError::Config("Invalid HTTP proxy".into());
    let key = match url.scheme() {
        "http" => "HTTP_PROXY",
        "https" => "HTTPS_PROXY",
        _ => return Err(ModelError::Config("Invalid HTTP endpoint".into())),
    };
    let uri = url.as_str().parse().map_err(|_| invalid())?;
    let variable = |name: &str| {
        env::var_os(name)
            .or_else(|| env::var_os(name.to_ascii_lowercase()))
            .filter(|s| !s.is_empty())
    };
    if env::var_os("REQUEST_METHOD").is_none()
        && let Some(raw) = variable(key).or_else(|| variable("ALL_PROXY"))
        && Matcher::builder()
            .all(raw.into_string().map_err(|_| invalid())?)
            .build()
            .intercept(&uri)
            .is_none()
    {
        return Err(invalid());
    }
    Ok(Matcher::from_system().intercept(&uri).is_some())
}

impl Transport {
    pub fn new(
        endpoint: &str,
        key: Option<&str>,
        header: &'static str,
    ) -> Result<Self, ModelError> {
        Self::build(endpoint, key, header, Client::builder())
    }

    fn build(
        endpoint: &str,
        key: Option<&str>,
        header: &'static str,
        client: reqwest::ClientBuilder,
    ) -> Result<Self, ModelError> {
        let base = parse_endpoint(endpoint)?;
        let mut headers = HeaderMap::new();
        if let Some(key) = key {
            let raw = Zeroizing::new(if header == "authorization" {
                format!("Bearer {key}")
            } else {
                key.to_owned()
            });
            let mut value = HeaderValue::from_str(&raw)
                .map_err(|_| ModelError::Config("Invalid API key format".into()))?;
            value.set_sensitive(true);
            headers.insert(header, value);
        }
        #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
        let client = match native_connector(&base)? {
            Some(connector) => client.use_preconfigured_tls(connector),
            None => client,
        };
        let client = client
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| ModelError::Transport("Cannot initialize HTTP client".into()))?;
        Ok(Self {
            client,
            base,
            headers,
            public_http_headers: PublicHttpHeaders::default(),
        })
    }

    pub(in crate::models) fn realtime(url: Url, key: Option<&str>) -> Result<Self, ModelError> {
        let mut base = url.clone();
        base.set_query(None);
        let mut transport = Self::new(base.as_str(), key, "authorization")?;
        transport.base = url;
        Ok(transport)
    }

    pub(in crate::models) fn is_local(&self) -> bool {
        crate::models::catalog::is_local_host(&self.base)
    }

    pub(in crate::models) fn is_direct_http_loopback(&self) -> bool {
        crate::models::catalog::is_direct_http_loopback(&self.base)
    }

    /// Derive the origin from the upgrade URL. A redirect must not carry
    /// the bearer credential to a different resource.
    pub(in crate::models) async fn realtime_capabilities(&self) -> Result<Value, ModelError> {
        let mut url = self.base.clone();
        let scheme = match url.scheme() {
            "ws" => "http",
            "wss" => "https",
            _ => return Err(ModelError::Config("Expected a WebSocket endpoint".into())),
        };
        url.set_scheme(scheme).map_err(|_| invalid_response())?;
        url.set_query(None);
        url.set_path("/v1/realtime/capabilities");
        let response = self
            .with_headers(self.client.get(url))
            .send()
            .await
            .map_err(|e| transport_error("Realtime capability request failed", &e))?;
        if !response.status().is_success() {
            return Err(http_error(response).await.error);
        }
        const LIMIT: usize = 64 * 1024;
        let mut body = Vec::new();
        let mut reader = response
            .bytes_stream()
            .map_err(io::Error::other)
            .into_async_read()
            .take((LIMIT + 1) as u64);
        reader
            .read_to_end(&mut body)
            .await
            .map_err(|e| transport_error("Realtime capability response failed", &e))?;
        if body.len() > LIMIT {
            return Err(invalid_response());
        }
        serde_json::from_slice(&body).map_err(|_| invalid_response())
    }

    pub fn websocket(&self) -> bool {
        matches!(self.base.scheme(), "ws" | "wss")
    }

    fn url(&self, path: &str) -> String {
        let base = self.base.as_str().trim_end_matches('/');
        if path == "/api/chat" {
            ollama_endpoint(base)
        } else if path.is_empty() || self.base.path().trim_end_matches('/').ends_with(path) {
            base.to_owned()
        } else {
            format!("{base}{path}")
        }
    }

    pub fn post(&self, path: &str) -> RequestBuilder {
        self.with_headers(self.client.post(self.url(path)))
    }

    fn with_headers(&self, request: RequestBuilder) -> RequestBuilder {
        let mut request = request.headers(self.headers.clone());
        for (name, value) in self.public_http_headers.iter() {
            request = request.header(name, value);
        }
        request
    }

    pub(crate) fn catalog_request(
        url: &Url,
        key: Option<&str>,
        adapter: &str,
        headers: &PublicHttpHeaders,
    ) -> Result<RequestBuilder, ModelError> {
        http_proxied(url)?;
        let header = match adapter {
            "anthropic" => "x-api-key",
            "gemini-http" => "x-goog-api-key",
            _ => "authorization",
        };
        let mut transport = Self::build(
            url.as_str(),
            key,
            header,
            Client::builder().retry(reqwest::retry::never()),
        )?;
        transport.public_http_headers.clone_from(headers);
        let mut request = transport.with_headers(transport.client.get(url.clone()));
        if adapter == "anthropic" {
            request = request.header("anthropic-version", "2023-06-01");
        }
        Ok(request)
    }

    pub async fn connect(&self, path: &str) -> Result<Socket, ModelError> {
        self.connect_metered(path, false, None).await
    }

    pub(in crate::models) async fn connect_metered(
        &self,
        path: &str,
        retry_once: bool,
        meter: Option<&super::UsageMeter>,
    ) -> Result<Socket, ModelError> {
        let url = self.url(path);
        let request = || {
            let mut request = url
                .as_str()
                .into_client_request()
                .map_err(|_| ModelError::Config("Invalid WebSocket endpoint".into()))?;
            request.headers_mut().extend(self.headers.clone());
            Ok::<_, ModelError>(request)
        };
        if retry_once {
            match ws_attempt(request()?).await {
                Ok(socket) => return Ok(socket),
                Err((error, false)) => return Err(error),
                Err((_, true)) => {}
            }
            if let Some(meter) = meter {
                meter.record_retry();
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        dial_ws(request()?).await
    }
}

pub(in crate::models) async fn dial_ws(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
) -> Result<Socket, ModelError> {
    ws_attempt(request).await.map_err(|(error, _)| error)
}

// Retain retry eligibility only for the metered first attempt.
async fn ws_attempt(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
) -> Result<Socket, (ModelError, bool)> {
    let url = Url::parse(&request.uri().to_string()).map_err(|_| {
        (
            ModelError::Config("Invalid WebSocket endpoint".into()),
            false,
        )
    })?;
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    let connector = native_connector(&url)
        .map_err(|error| (error, false))?
        .map(tokio_tungstenite::Connector::NativeTls);
    #[cfg(not(all(target_os = "windows", target_arch = "aarch64")))]
    let connector = None;
    let socket = proxy::connect(&url).await.map_err(|error| (error, false))?;
    let _ = socket.set_nodelay(true);
    // Keep the original authority for TLS verification, SNI and the upgrade.
    client_async_tls_with_config(request, socket, None, connector)
        .await
        .map(|(ws, _)| ws)
        .map_err(|error| {
            let status = match &error {
                WsError::Http(response) => Some(response.status().as_u16()),
                _ => None,
            };
            if url.scheme() == "wss"
                && matches!(&error, WsError::Io(e) if e.kind() == io::ErrorKind::InvalidData)
            {
                return (
                    ModelError::Transport("WebSocket TLS handshake failed".into()),
                    false,
                );
            }
            let (message, retryable) = handshake_error(error);
            let error = match status {
                Some(status) => ModelError::Http { status, message },
                None => ModelError::Transport(message),
            };
            (error, retryable)
        })
}

fn handshake_error(error: WsError) -> (String, bool) {
    if matches!(error, WsError::Tls(_)) {
        return ("WebSocket TLS handshake failed".into(), false);
    }
    if let WsError::Http(response) = error {
        let code = response.status().as_u16();
        let message = match code {
            401 | 403 => format!("WebSocket handshake rejected (HTTP {code}). Check your API key."),
            _ => format!("WebSocket handshake failed (HTTP {code})"),
        };
        return (message, code == 503);
    }
    let reset = match error {
        WsError::Io(error) => matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::UnexpectedEof
        ),
        WsError::ConnectionClosed
        | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
        _ => false,
    };
    let message = if reset {
        "WebSocket connection was reset before handshake completed"
    } else {
        "WebSocket handshake failed"
    };
    (message.into(), reset)
}

pub fn invalid_response() -> ModelError {
    ModelError::Protocol("Malformed model event".into())
}

// Treat even the provider's code and type as untrusted. Reject the entire
// field instead of truncating a credential or URL into a plausible label.
fn error_label(value: &Value) -> Option<String> {
    if value.is_i64() || value.is_u64() {
        return Some(value.to_string());
    }
    let label = value.as_str()?;
    if label.len() > 48
        || label == "error"
        || crate::config::looks_secret(label)
        || !label.starts_with(|c: char| c.is_ascii_alphabetic())
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
        || (label.len() >= 16 && label.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    let lower = label.to_ascii_lowercase();
    if [
        "token",
        "key",
        "secret",
        "bearer",
        "password",
        "credential",
        "auth",
        "sk_",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return None;
    }
    Some(label.to_owned())
}

// Never include the provider's free-form message, credentials or voice name.
fn exhausted_quota(error: &Value) -> bool {
    ["code", "type", "status"].iter().any(|field| {
        matches!(
            error[*field].as_str(),
            Some(
                "insufficient_quota"
                    | "quota_exceeded"
                    | "QUOTA_EXCEEDED"
                    | "billing_hard_limit_reached"
                    | "insufficient_balance"
            )
        )
    }) || error["message"].as_str().is_some_and(|message| {
        let message = message.to_ascii_lowercase();
        message.contains("exceeded your current quota") || message.contains("insufficient quota")
    })
}

fn voice_error(error: &Value) -> bool {
    error["param"] == "voice"
        || matches!(
            error["code"].as_str(),
            Some("invalid_voice" | "voice_not_found" | "unsupported_voice")
        )
}

pub(in crate::models) fn provider_message(prefix: &str, error: &Value) -> String {
    if exhausted_quota(error) {
        return format!("{prefix} (quota exhausted)");
    }
    if voice_error(error) {
        return format!("{prefix} (voice unavailable)");
    }
    match error_label(&error["code"]).or_else(|| error_label(&error["type"])) {
        Some(label) => format!("{prefix} ({label})"),
        None => prefix.to_owned(),
    }
}

fn check_error(value: &Value, prefix: &str) -> Result<(), ModelError> {
    let error = if !value["error"].is_null() {
        &value["error"]
    } else if value["type"] == "error" {
        value
    } else {
        return Ok(());
    };
    let message = provider_message(prefix, error);
    Err(
        match error["code"].as_i64().and_then(|v| i32::try_from(v).ok()) {
            Some(code) => ModelError::Rpc { code, message },
            None => ModelError::Protocol(message),
        },
    )
}

pub(in crate::models) async fn http_error(response: reqwest::Response) -> AttemptError {
    let status = response.status().as_u16();
    let path = response.url().path();
    let voice = if path.ends_with("/audio/speech") {
        "Voice synthesis: "
    } else if path.ends_with("/audio/transcriptions") {
        "Voice transcription: "
    } else {
        ""
    };
    let prefix = format!("{voice}HTTP {status}");
    // The transcription streaming probe needs only the status to retry.
    if matches!(status, 400 | 422 | 501) && path.ends_with("/audio/transcriptions") {
        return ModelError::Http {
            status,
            message: prefix,
        }
        .into();
    }
    let mut body = Vec::new();
    let mut reader = response
        .bytes_stream()
        .map_err(io::Error::other)
        .into_async_read()
        .take(4096);
    let mut error = Value::Null;
    if reader.read_to_end(&mut body).await.is_ok()
        && let Ok(mut value) = trace::json("http_error", None, body.len(), || {
            serde_json::from_slice::<Value>(&body)
        })
    {
        error = value.get_mut("error").map(Value::take).unwrap_or(value);
    }
    let limited = status == 429 && !exhausted_quota(&error) && !voice_error(&error);
    let message = if limited {
        format!("{prefix} (rate limit)")
    } else {
        provider_message(&prefix, &error)
    };
    AttemptError {
        error: ModelError::Http { status, message },
        limited: limited || (500..=599).contains(&status),
    }
}

fn ws_error(_: WsError) -> ModelError {
    ModelError::Transport("WebSocket connection failed".into())
}

pub(in crate::models) async fn ping(socket: &mut Socket) -> Result<(), ModelError> {
    socket
        .send(Message::Ping(Default::default()))
        .await
        .map_err(ws_error)
}

pub async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    value: Value,
) -> Result<(), ModelError> {
    socket
        .send(Message::text(value.to_string()))
        .await
        .map_err(ws_error)
}

// Realtime endpoints may echo a credential even in a string error code.
// Only a numeric HTTP status is safe to retain from a rejected event.
pub(in crate::models) async fn receive_live<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
) -> Result<Option<Value>, ModelError> {
    let value = receive_packet(socket).await?;
    if let Some(event) = &value
        && (!event["error"].is_null() || event["type"] == "error")
    {
        let code = event["error"]["code"]
            .as_u64()
            .or_else(|| event["code"].as_u64());
        let detail = if event["error"].is_object() {
            &event["error"]
        } else {
            event
        };
        let message = match code {
            _ if exhausted_quota(detail) => "Provider quota exhausted".to_owned(),
            _ if voice_error(detail) => "Provider voice unavailable".to_owned(),
            Some(429) => "Provider rate limit exceeded (429)".to_owned(),
            _ if rate_limited(detail) => "Provider rate limit exceeded".to_owned(),
            Some(status @ 100..=599) => format!("Provider rejected the request ({status})"),
            _ => "Provider rejected the request".to_owned(),
        };
        return Err(match code.and_then(|v| i32::try_from(v).ok()) {
            Some(code) => ModelError::Rpc { code, message },
            None => ModelError::Protocol(message),
        });
    }
    Ok(value)
}

pub async fn receive(socket: &mut Socket) -> Result<Option<Value>, ModelError> {
    let value = receive_packet(socket).await?;
    if let Some(event) = &value {
        check_error(event, "Provider rejected the request")?;
    }
    Ok(value)
}

async fn receive_packet<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
) -> Result<Option<Value>, ModelError> {
    while let Some(message) = socket.next().await {
        match message.map_err(ws_error)? {
            Message::Close(Some(frame)) if frame.code != CloseCode::Normal => {
                let code = u16::from(frame.code);
                return Err(ModelError::Transport(format!(
                    "WebSocket closed with code {code}"
                )));
            }
            Message::Close(_) => return Ok(None),
            Message::Ping(_) => socket.flush().await.map_err(ws_error)?,
            msg if msg.is_text() || msg.is_binary() => {
                let data = msg.into_data();
                if data.is_empty() {
                    continue;
                }
                let value = trace::json("websocket", None, data.len(), || {
                    serde_json::from_slice(&data)
                })
                .map_err(|_| invalid_response())?;
                return Ok(Some(value));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// SSE data records, newline-delimited JSON or a single JSON response. The UTF-8
/// decoder sees complete lines even when a network chunk splits a code point.
pub struct Records {
    lines: stream::BoxStream<'static, io::Result<String>>,
    single: bool,
    pub done: bool,
}

pub(in crate::models) struct AttemptError {
    pub error: ModelError,
    pub limited: bool,
}

impl From<ModelError> for AttemptError {
    fn from(error: ModelError) -> Self {
        Self {
            error,
            limited: false,
        }
    }
}

fn rate_limited(value: &Value) -> bool {
    ["code", "type"].iter().any(|field| {
        matches!(
            value[*field].as_str(),
            Some("rate_limit_exceeded" | "rate_limit_error" | "rate_limit")
        )
    })
}

impl AttemptError {
    pub(in crate::models) fn non_retryable(mut self) -> Self {
        self.limited = false;
        self
    }

    pub(in crate::models) fn provider(error: ModelError, value: &Value) -> Self {
        let limited = !exhausted_quota(value)
            && !voice_error(value)
            && (rate_limited(value) || value["code"] == 429 || value["code"] == "429");
        Self { error, limited }
    }
}

#[derive(Default)]
pub(crate) struct Recovery {
    wires: usize,
    transport: usize,
    length: usize,
    empty: usize,
}

impl Recovery {
    pub fn start(&mut self) -> Result<usize, ModelError> {
        if self.wires >= MAX_WIRE_ATTEMPTS {
            return Err(ModelError::Protocol("wire_attempts_exhausted".into()));
        }
        self.wires += 1;
        Ok(self.wires)
    }

    pub(in crate::models) fn transport(&mut self, error: AttemptError) -> Result<u64, ModelError> {
        if self.transport >= MAX_TRANSPORT_RETRIES || !error.limited {
            return Err(error.error);
        }
        self.transport += 1;
        Ok(if self.transport == 1 { 100 } else { 250 })
    }

    pub fn length(&mut self) -> Result<(), ModelError> {
        if self.length >= MAX_LENGTH_RECOVERIES {
            return Err(ModelError::Protocol("Incomplete response (length)".into()));
        }
        self.length += 1;
        Ok(())
    }

    pub fn empty(&mut self) -> Result<(), ModelError> {
        if self.empty >= MAX_EMPTY_RECOVERIES {
            return Err(ModelError::Protocol("empty_response".into()));
        }
        self.empty += 1;
        Ok(())
    }

    /// Three corrections exhaust one response. The fourth rejection starts
    /// a fresh response, but does not erase the Task's failure streak.
    pub fn schema(streak: &mut usize) -> Result<bool, ModelError> {
        *streak += 1;
        if *streak >= MAX_SCHEMA_STREAK {
            return Err(ModelError::Protocol("schema_recovery_exhausted".into()));
        }
        Ok(*streak == MAX_SCHEMA_CORRECTIONS + 1)
    }
}

#[test]
fn one_response_bounds_independent_recovery_paths() {
    let mut recovery = Recovery::default();
    let mut streak = 0;
    let retryable = || AttemptError {
        error: invalid_response(),
        limited: true,
    };
    assert_eq!(recovery.start().unwrap(), 1);
    for delay in [100, 250] {
        assert_eq!(recovery.transport(retryable()).unwrap(), delay);
        recovery.start().unwrap();
    }
    assert!(recovery.transport(retryable()).is_err());
    recovery.length().unwrap();
    assert!(recovery.length().is_err());
    recovery.start().unwrap();
    for _ in 0..2 {
        recovery.empty().unwrap();
        recovery.start().unwrap();
    }
    assert!(recovery.empty().is_err());
    for _ in 0..3 {
        assert!(!Recovery::schema(&mut streak).unwrap());
        recovery.start().unwrap();
    }
    assert!(recovery.start().is_err());
    assert!(Recovery::schema(&mut streak).unwrap());
    assert!(!Recovery::schema(&mut streak).unwrap());
    assert!(Recovery::schema(&mut streak).is_err());
}

fn is_single_json_content_type(header: &HeaderValue) -> bool {
    header
        .as_bytes()
        .split(|&b| b == b';')
        .next()
        .unwrap_or_default()
        .trim_ascii()
        .eq_ignore_ascii_case(b"application/json")
}

impl Records {
    pub(in crate::models) async fn attempt(request: RequestBuilder) -> Result<Self, AttemptError> {
        let started = tokio::time::Instant::now();
        let response = request.send().await;
        tracing::debug!(
            request_ms = started.elapsed().as_millis(),
            "HTTP request to headers"
        );
        let response = response.map_err(|e| AttemptError {
            limited: e.is_connect() || e.is_timeout(),
            error: transport_error("HTTP request failed", &e),
        })?;
        trace::http_status(response.status().as_u16());
        if !response.status().is_success() {
            return Err(http_error(response).await);
        }
        let single = response
            .headers()
            .get(CONTENT_TYPE)
            .is_some_and(is_single_json_content_type);
        let reader = response
            .bytes_stream()
            .map_err(io::Error::other)
            .into_async_read();
        let lines = futures::io::BufReader::new(reader).lines().boxed();
        Ok(Self {
            lines,
            single,
            done: false,
        })
    }

    pub(in crate::models) async fn next_attempt(&mut self) -> Result<Option<Value>, AttemptError> {
        if self.done {
            return Ok(None);
        }
        let mut data = String::new();
        while let Some(line) = self.lines.next().await {
            let line = line.map_err(|_| ModelError::Transport("HTTP stream interrupted".into()))?;
            if self.single {
                data.push_str(&line);
                data.push('\n');
            } else if line.is_empty() {
                if !data.trim().is_empty() {
                    break;
                }
                data.clear();
            } else if let Some(field) = line.strip_prefix("data:") {
                data.push_str(field.trim_start());
                data.push('\n');
            } else if line.starts_with([':', ' '])
                || line.starts_with("event:")
                || line.starts_with("id:")
                || line.starts_with("retry:")
            {
                continue;
            } else {
                data = line;
                break;
            }
        }
        let data = data.trim();
        if data == "[DONE]" {
            self.done = true;
            return Ok(None);
        }
        if data.is_empty() {
            return Ok(None);
        }
        let value = trace::json("http_record", None, data.len(), || {
            serde_json::from_str(data)
        })
        .map_err(|_| invalid_response())?;
        check_error(&value, "Provider reported an error").map_err(|e| {
            AttemptError::provider(
                e,
                if value["error"].is_null() {
                    &value
                } else {
                    &value["error"]
                },
            )
        })?;
        Ok(Some(value))
    }
}

#[cfg(test)]
mod ca_trust;

#[cfg(test)]
mod test_support {
    use tokio::{
        io::{AsyncRead, AsyncReadExt},
        process::Command,
    };

    // Proxy settings and trust roots are process-wide. Keep each policy
    // isolated from other tests, even under the parallel test harness.
    pub(super) fn isolated_test(module: &str, test: &str) -> Command {
        let (_, module) = module.split_once("::").unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .kill_on_drop(true)
            .arg("--exact")
            .arg(format!("{module}::{test}"))
            .arg("--include-ignored")
            .args(["--test-threads=1", "-q"])
            .env_remove("REQUEST_METHOD");
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
            command.env_remove(key).env_remove(key.to_ascii_lowercase());
        }
        command
    }

    pub(super) async fn check_child(command: &mut Command) {
        let output = command.output().await.unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub(super) async fn request_head(socket: &mut (impl AsyncRead + Unpin)) -> String {
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            assert_ne!(socket.read_buf(&mut bytes).await.unwrap(), 0);
        }
        String::from_utf8(bytes).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{check_child, isolated_test, request_head};
    use super::*;

    #[tokio::test]
    async fn routed_probe_and_watcher_follow_http_proxy_bypass() {
        use crate::{
            config::{EnvFileStore, ProviderConfig},
            diagnostics::{ModelEvidence, ProbeFailure, RoutedProbeError, probe, probe_routed},
            models::{CapabilityRole, Catalog},
        };
        use tokio::{io::AsyncWriteExt, net::TcpListener};

        const CASE: &str = "DESKDIVE_HTTP_PROBE";
        if let Ok(case) = std::env::var(CASE) {
            let endpoint = std::env::var("PROBE_ORIGIN").unwrap();
            let mut provider = ProviderConfig {
                kind: "ollama".into(),
                model: Some("selected".into()),
                endpoint: Some(endpoint.clone()),
                ..Default::default()
            };
            let route = Catalog::builtin()
                .resolve_provider("observer", &provider, CapabilityRole::Decide)
                .unwrap();
            assert_eq!(route.is_free_loopback(), case == "bypass");
            let transport = Transport::new(&endpoint, None, "authorization").unwrap();
            assert_eq!(transport.is_direct_http_loopback(), case == "bypass");
            probe(&Url::parse(&endpoint).unwrap()).await.unwrap();
            provider.kind = "openai-compat".into();
            provider.api_key_env = Some("PROBE_KEY".into());
            provider.http_headers = toml::from_str("x-project = 'active'").unwrap();
            if case == "refused" {
                provider.endpoint = Some(endpoint.replacen("http:", "https:", 1));
            }
            let result = probe_routed(&provider, &EnvFileStore::new("unused")).await;
            if matches!(case.as_str(), "invalid" | "refused") {
                assert!(matches!(
                    result,
                    Err(RoutedProbeError::Request(ProbeFailure::Http))
                ));
            } else {
                let report = result.unwrap();
                assert_eq!(report.status, 200);
                assert_eq!(report.authenticated, Some(true));
                assert_eq!(report.catalog, Some(true));
                assert_eq!(report.model, ModelEvidence::Listed);
            }
            return;
        }

        for case in ["proxy", "bypass", "invalid", "refused"] {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/prefix/v1beta/", origin.local_addr().unwrap());
            let mut child = isolated_test(
                module_path!(),
                "routed_probe_and_watcher_follow_http_proxy_bypass",
            );
            child
                .env(CASE, case)
                .env("PROBE_ORIGIN", &endpoint)
                .env("PROBE_KEY", "test-value")
                .env(
                    "ALL_PROXY",
                    format!("http://user:private@{}", proxy.local_addr().unwrap()),
                );
            if case == "bypass" {
                child.env("NO_PROXY", "127.0.0.1");
            } else if case == "invalid" {
                child.env("HTTP_PROXY", "unsupported://user:private@127.0.0.1");
            }
            let serve = async {
                let (mut socket, _) = origin.accept().await.unwrap();
                let head = request_head(&mut socket).await.to_ascii_lowercase();
                assert!(head.starts_with("get /prefix/v1beta/ "));
                assert!(!head.contains("authorization:") && !head.contains("x-project:"));
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                if case == "invalid" {
                    return;
                }
                if case == "refused" {
                    let (mut tunnel, _) = proxy.accept().await.unwrap();
                    let head = request_head(&mut tunnel).await.to_ascii_lowercase();
                    assert!(head.starts_with("connect ") && !head.contains("test-value"));
                    tunnel
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await
                        .unwrap();
                    return;
                }
                let proxied = case == "proxy";
                let target = if proxied { &proxy } else { &origin };
                let (mut socket, _) = target.accept().await.unwrap();
                let head = request_head(&mut socket).await.to_ascii_lowercase();
                let path = if proxied {
                    &endpoint
                } else {
                    "/prefix/v1beta/"
                };
                assert!(head.starts_with(&format!("get {path}models ")));
                assert_eq!(head.contains("\r\nproxy-authorization: basic "), proxied);
                assert!(head.contains("\r\nauthorization: bearer test-value"));
                assert!(head.contains("\r\nx-project: active"));
                let body = r#"{"data":[{"id":"selected"}]}"#;
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            };
            tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(serve, check_child(&mut child))
            })
            .await
            .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(50), origin.accept())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn happy_eyeballs_uses_one_deadline_and_no_delay_on_fast_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap();
        let start = tokio::time::Instant::now();
        let socket = connect_addresses(&[], &[target]).await.unwrap();
        assert_eq!(socket.peer_addr().unwrap(), target);
        assert_eq!(start.elapsed(), Duration::ZERO);
        let ctx = Ctx {
            budget: None,
            task_kind: Default::default(),
            command_origin: None,
            memory: Default::default(),
            session_id: "deadline".into(),
            generation_id: 1,
            deadline: start + Duration::from_secs(1),
            cancellation_token: Default::default(),
        };
        let mut events = output(ctx, |events| async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            events.emit(()).await?;
            std::future::pending().await
        });
        events.try_next().await.unwrap().unwrap();
        assert!(matches!(
            events.try_next().await,
            Err(ModelError::DeadlineExceeded)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[test]
    fn debug_redacts_http_and_websocket_headers() {
        for (header, expected) in [
            ("authorization", "Bearer not-a-real-credential"),
            ("x-goog-api-key", "not-a-real-credential"),
            ("x-api-key", "not-a-real-credential"),
        ] {
            let client = Transport::new(
                "https://example.test/private-route",
                Some("not-a-real-credential"),
                header,
            )
            .unwrap();
            assert_eq!(client.headers[header], expected);
            assert!(client.headers[header].is_sensitive());
            assert!(!format!("{client:?}").contains("not-a-real-credential"));
            assert!(!format!("{client:?}").contains("private-route"));
        }
    }

    #[tokio::test]
    async fn records_matches_application_json_media_type_case_insensitively_only() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn serve_once(content_type: &'static str, body: &'static str) -> Records {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 1024];
                let _ = stream.read(&mut req).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            Records::attempt(client.get(format!("http://{addr}/")))
                .await
                .map_err(|e| e.error)
                .unwrap()
        }

        // Case-insensitive application/json must buffer multi-line JSON as one document.
        let mut pretty =
            serve_once("Application/JSON; charset=utf-8", "{\n  \"ok\": true\n}\n").await;
        assert_eq!(
            pretty.next_attempt().await.map_err(|e| e.error).unwrap(),
            Some(serde_json::json!({"ok": true}))
        );
        assert_eq!(
            pretty.next_attempt().await.map_err(|e| e.error).unwrap(),
            None
        );

        // Streaming JSONL media types share the `application/json` prefix but must stream line-by-line.
        for media_type in ["application/jsonl", "application/jsonlines; charset=utf-8"] {
            let mut stream = serve_once(media_type, "{\"n\":1}\n{\"n\":2}\n").await;
            assert_eq!(
                stream.next_attempt().await.map_err(|e| e.error).unwrap(),
                Some(serde_json::json!({"n": 1}))
            );
            assert_eq!(
                stream.next_attempt().await.map_err(|e| e.error).unwrap(),
                Some(serde_json::json!({"n": 2}))
            );
            assert_eq!(
                stream.next_attempt().await.map_err(|e| e.error).unwrap(),
                None
            );
        }
    }
}
