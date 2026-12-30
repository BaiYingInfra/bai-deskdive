//! Optional streaming PCM synthesis of assistant speech.
use std::{
    borrow::Cow,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::future::BoxFuture;
use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, HeaderMap};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle};

use super::{
    InteractiveCapabilities, ModelError, Pcm, PlaybackKey, SessionMeter,
    brain::transport::{self, Transport, parse_endpoint},
    catalog::is_local_host,
};
use crate::{
    audio::{AudioBackend, AudioError, PlaybackPosition, heard_prefix},
    config::{CredentialsStore, ProviderConfig, SecretValue, VoiceOutputSettings},
};

pub trait VoiceOutput: Send + Sync {
    fn stream_sentences(&self) -> bool {
        false
    }

    /// Mono signed PCM at play_keyed_24k's source rate. Reject incompatible
    /// formats before playback and leave the committed text intact.
    fn synthesize<'a>(&'a self, final_reply: &'a str) -> BoxFuture<'a, Result<Pcm, ModelError>>;

    /// Submit one utterance under the response's key and return the number
    /// of source samples submitted. Only the playback cursor confirms delivery.
    fn play_stream<'a>(
        &'a self,
        text: &'a str,
        audio: &'a dyn AudioBackend,
        key: PlaybackKey,
    ) -> BoxFuture<'a, Result<usize, ModelError>> {
        Box::pin(async move {
            let pcm = self.synthesize(text).await?;
            for packet in pcm.chunks(PACKET_SAMPLES) {
                play_packet(audio, key, packet.to_vec()).await?;
            }
            Ok(pcm.len())
        })
    }
}

pub const PCM_RATE_HZ: u32 = crate::audio::TAP_PLAYBACK_RATE_HZ;
const PACKET_SAMPLES: usize = 480;
// Match the Owner's one-minute playback queue, including chunked responses.
const MAX_PCM_BYTES: usize = PCM_RATE_HZ as usize * 60 * size_of::<i16>();

/// The caller supplies only a committed final answer, never a streaming delta.
pub fn eligible(enabled: bool, brain_audio_output: bool, final_reply: &str) -> bool {
    enabled && !brain_audio_output && !final_reply.trim().is_empty()
}

/// Call after committing the text. Dropping this future cancels pending synthesis.
pub async fn play_final(
    output: Option<&dyn VoiceOutput>,
    brain_audio_output: bool,
    final_reply: &str,
    audio: &dyn AudioBackend,
    key: PlaybackKey,
) -> Result<(), ModelError> {
    let text = visible_answer(final_reply);
    if eligible(output.is_some(), brain_audio_output, &text)
        && let Some(output) = output
    {
        output.play_stream(&text, audio, key).await?;
    }
    Ok(())
}

async fn play_packet(
    audio: &dyn AudioBackend,
    key: PlaybackKey,
    pcm: Pcm,
) -> Result<(), ModelError> {
    audio
        .play_keyed_24k(key, pcm)
        .await
        .map_err(|_| ModelError::Unavailable("Voice playback failed".into()))
}

struct Http {
    transport: Transport,
    model: Option<String>,
    voice: Option<String>,
    sample_rate: Option<u32>,
    meter: SessionMeter,
    local: bool,
    active: tokio::sync::Semaphore,
    stream_sentences: bool,
}

/// Resolve only explicitly named credentials. A loopback endpoint never
/// receives an environment or file credential from the runtime.
pub fn resolve_api_key(
    settings: &VoiceOutputSettings,
    store: &dyn CredentialsStore,
) -> Result<Option<SecretValue>, ModelError> {
    if !settings.enabled || (settings.api_key_env.is_none() && settings.credential_name.is_none()) {
        return Ok(None);
    }
    let endpoint = settings
        .endpoint
        .as_deref()
        .ok_or_else(|| ModelError::Config("Voice output requires an endpoint".into()))?;
    if super::speech::loopback(&parse_endpoint(endpoint)?) {
        return Ok(None);
    }
    let (key, _) = store.resolve(&ProviderConfig {
        kind: "direct".into(),
        endpoint: settings.endpoint.clone(),
        api_key_env: settings.api_key_env.clone(),
        credential_name: settings.credential_name.clone(),
        ..Default::default()
    })?;
    Ok(key)
}

pub fn build_with_store(
    settings: &VoiceOutputSettings,
    store: &dyn CredentialsStore,
    meter: SessionMeter,
) -> Result<Option<Arc<dyn VoiceOutput>>, ModelError> {
    let key = resolve_api_key(settings, store)?;
    build(settings, key.as_ref().map(SecretValue::expose), meter)
}

/// Bind only the configured endpoint. No provider defaults or redirect fallback.
pub fn build(
    settings: &VoiceOutputSettings,
    api_key: Option<&str>,
    meter: SessionMeter,
) -> Result<Option<Arc<dyn VoiceOutput>>, ModelError> {
    if !settings.enabled {
        return Ok(None);
    }
    let endpoint = settings
        .endpoint
        .as_deref()
        .ok_or_else(|| ModelError::Config("Voice output requires an endpoint".into()))?;
    let mut url = parse_endpoint(endpoint)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ModelError::Config("Voice output requires HTTP".into()));
    }
    if settings.sample_rate.is_some_and(|rate| rate != PCM_RATE_HZ) {
        return Err(ModelError::Config(
            "Voice output requires 24 kHz PCM".into(),
        ));
    }
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/v1") && !path.ends_with("/audio/speech") {
        url.set_path(&format!("{path}/v1"));
    }
    Ok(Some(Arc::new(Http {
        transport: Transport::new(url.as_str(), api_key, "authorization")?,
        model: settings.model.clone(),
        voice: settings.voice.clone(),
        sample_rate: settings.sample_rate,
        meter,
        local: is_local_host(&url),
        active: tokio::sync::Semaphore::new(1),
        stream_sentences: settings.stream_sentences,
    })))
}

impl VoiceOutput for Http {
    fn stream_sentences(&self) -> bool {
        self.stream_sentences
    }

    fn synthesize<'a>(&'a self, final_reply: &'a str) -> BoxFuture<'a, Result<Pcm, ModelError>> {
        Box::pin(async move {
            let mut pcm = Vec::new();
            self.stream_pcm(final_reply, |packet| {
                pcm.extend(packet);
                std::future::ready(Ok(()))
            })
            .await?;
            Ok(pcm)
        })
    }

    fn play_stream<'a>(
        &'a self,
        text: &'a str,
        audio: &'a dyn AudioBackend,
        key: PlaybackKey,
    ) -> BoxFuture<'a, Result<usize, ModelError>> {
        Box::pin(self.stream_pcm(text, move |packet| play_packet(audio, key, packet)))
    }
}

impl Http {
    async fn stream_pcm<F>(
        &self,
        text: &str,
        mut emit: impl FnMut(Pcm) -> F,
    ) -> Result<usize, ModelError>
    where
        F: Future<Output = Result<(), ModelError>>,
    {
        let _active = self
            .active
            .try_acquire()
            .map_err(|_| ModelError::Unavailable("Voice synthesis busy".into()))?;
        let mut body = json!({"input": text, "response_format": "pcm"});
        if let Some(model) = &self.model {
            body["model"] = json!(model);
        }
        if let Some(voice) = &self.voice {
            body["voice"] = json!(voice);
        }
        // Raw PCM carries no token counts or tariff. Apply the session's
        // unpriced-route rule without inventing a sixth CapabilityRole.
        if self.meter.exceeded() || (!self.local && self.meter.limit().is_some()) {
            return Err(ModelError::Unavailable(
                "Voice output blocked by spending limit".into(),
            ));
        }
        self.meter.mark_unpriced();
        let mut response = self
            .transport
            .post("/audio/speech")
            .timeout(Duration::from_secs(60))
            .json(&body)
            .send()
            .await
            .map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(transport::http_error(response).await.error);
        }
        if is_wav_content_type(response.headers()) {
            let mut wav_bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
                if chunk.len() > MAX_PCM_BYTES - wav_bytes.len() {
                    return Err(invalid_pcm());
                }
                wav_bytes.extend_from_slice(&chunk);
            }
            let pcm = decode_wav_to_24k_mono(&wav_bytes).ok_or_else(invalid_pcm)?;
            if pcm.is_empty() {
                return Err(invalid_pcm());
            }
            for chunk in pcm.chunks(PACKET_SAMPLES) {
                emit(chunk.to_vec()).await?;
            }
            return Ok(pcm.len());
        }
        if !compatible_pcm(response.headers(), self.sample_rate)
            || response
                .content_length()
                .is_some_and(|len| len > MAX_PCM_BYTES as u64 || !len.is_multiple_of(2))
        {
            return Err(invalid_pcm());
        }
        let mut bytes = Vec::with_capacity(PACKET_SAMPLES * 2);
        let mut total = 0;
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if chunk.len() > MAX_PCM_BYTES - total {
                return Err(invalid_pcm());
            }
            let mut rest = chunk.as_ref();
            while !rest.is_empty() {
                let n = rest.len().min(PACKET_SAMPLES * 2 - bytes.len());
                bytes.extend_from_slice(&rest[..n]);
                total += n;
                rest = &rest[n..];
                if bytes.len() == total {
                    // A signature can straddle several HTTP body chunks.
                    if CONTAINERS.iter().any(|h| bytes.starts_with(h)) {
                        return Err(invalid_pcm());
                    }
                    if CONTAINERS.iter().any(|h| h.starts_with(&bytes)) {
                        continue;
                    }
                }
                let (samples, _) = bytes.as_chunks::<2>();
                if !samples.is_empty() {
                    let packet = samples.iter().map(|&s| i16::from_le_bytes(s)).collect();
                    bytes.drain(..samples.len() * 2);
                    emit(packet).await?;
                }
            }
        }
        if total == 0 || !total.is_multiple_of(2) {
            return Err(invalid_pcm());
        }
        // A one-sample response may share the start of a longer signature.
        if let [lo, hi] = bytes[..] {
            emit(vec![i16::from_le_bytes([lo, hi])]).await?;
        }
        Ok(total / 2)
    }
}

const CONTAINERS: &[&[u8]] = &[
    b"RIFF",
    b"RIFX",
    b"RF64",
    b"BW64",
    b"WAVE",
    b"FORM",
    b"OggS",
    b"fLaC",
    b"ID3",
    b"caff",
    b".snd",
    b"\x1a\x45\xdf\xa3",
];

fn transport_error(error: reqwest::Error) -> ModelError {
    if error.is_timeout() {
        ModelError::DeadlineExceeded
    } else {
        transport::transport_error("Voice synthesis request failed", &error)
    }
}

fn is_wav_content_type(headers: &HeaderMap) -> bool {
    let mut types = headers.get_all(CONTENT_TYPE).iter();
    let Some(mime) = types.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    if types.next().is_some() || headers.contains_key(CONTENT_ENCODING) {
        return false;
    }
    let kind = mime.split(';').next().unwrap_or_default().trim();
    kind.eq_ignore_ascii_case("audio/wav")
        || kind.eq_ignore_ascii_case("audio/x-wav")
        || kind.eq_ignore_ascii_case("audio/wave")
}

/// Parse a RIFF/WAVE 16-bit signed PCM payload (mono or multi-channel, any
/// sample rate in 8..=96 kHz) and linearly resample to 24 kHz mono.
fn decode_wav_to_24k_mono(raw: &[u8]) -> Option<Pcm> {
    if raw.len() < 44 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12;
    let mut fmt_info: Option<(u16, u16, u32, u16)> = None; // (format, channels, rate, bits)
    let mut data_slice: Option<&[u8]> = None;
    while offset + 8 <= raw.len() {
        let id = &raw[offset..offset + 4];
        let size = u32::from_le_bytes([
            raw[offset + 4],
            raw[offset + 5],
            raw[offset + 6],
            raw[offset + 7],
        ]) as usize;
        offset += 8;
        if offset + size > raw.len() {
            return None;
        }
        if id == b"fmt " && size >= 16 {
            let audio_fmt = u16::from_le_bytes([raw[offset], raw[offset + 1]]);
            let channels = u16::from_le_bytes([raw[offset + 2], raw[offset + 3]]);
            let sample_rate = u32::from_le_bytes([
                raw[offset + 4],
                raw[offset + 5],
                raw[offset + 6],
                raw[offset + 7],
            ]);
            let bits = u16::from_le_bytes([raw[offset + 14], raw[offset + 15]]);
            fmt_info = Some((audio_fmt, channels, sample_rate, bits));
        } else if id == b"data" {
            data_slice = Some(&raw[offset..offset + size]);
            break;
        }
        offset += size + (size & 1);
    }
    let (audio_fmt, channels, src_rate, bits) = fmt_info?;
    let data = data_slice?;
    if audio_fmt != 1 || bits != 16 || channels == 0 || !(8_000..=96_000).contains(&src_rate) {
        return None;
    }
    let frame_bytes = usize::from(channels) * 2;
    if frame_bytes == 0 || data.len() < frame_bytes {
        return None;
    }
    let frames = data.len() / frame_bytes;
    let mut mono = Vec::with_capacity(frames);
    for i in 0..frames {
        let base = i * frame_bytes;
        let mut acc = 0_i32;
        for ch in 0..usize::from(channels) {
            let p = base + ch * 2;
            acc += i32::from(i16::from_le_bytes([data[p], data[p + 1]]));
        }
        mono.push((acc / i32::from(channels)) as i16);
    }
    if src_rate == PCM_RATE_HZ {
        return Some(mono);
    }
    let out_len = ((mono.len() as u64) * u64::from(PCM_RATE_HZ) / u64::from(src_rate)) as usize;
    if out_len == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * f64::from(src_rate) / f64::from(PCM_RATE_HZ);
        let idx = (pos.floor() as usize).min(mono.len() - 1);
        let next = (idx + 1).min(mono.len() - 1);
        let frac = pos - pos.floor();
        let sample = f64::from(mono[idx]) * (1.0 - frac) + f64::from(mono[next]) * frac;
        out.push(sample.clamp(-32_767.0, 32_767.0).round() as i16);
    }
    Some(out)
}

fn invalid_pcm() -> ModelError {
    ModelError::Protocol("Expected mono signed 16-bit little-endian PCM at 24 kHz".into())
}

// Raw s16le has no header. Require an explicit rate from configuration or
// the response, and reject any contradicting format declarations.
fn compatible_pcm(headers: &HeaderMap, configured_rate: Option<u32>) -> bool {
    let mut types = headers.get_all(CONTENT_TYPE).iter();
    let Some(mime) = types.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    if types.next().is_some() || headers.contains_key(CONTENT_ENCODING) {
        return false;
    }
    let mut parts = mime.split(';');
    let kind = parts.next().unwrap_or_default().trim();
    if !kind.eq_ignore_ascii_case("audio/pcm")
        && !kind.eq_ignore_ascii_case("application/octet-stream")
    {
        return false;
    }
    let mut rate = configured_rate;
    for param in parts {
        let Some((key, value)) = param.split_once('=') else {
            return false;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "rate" if value.parse() == Ok(PCM_RATE_HZ) => rate = Some(PCM_RATE_HZ),
            "channels" if value == "1" => {}
            "format" if value.eq_ignore_ascii_case("s16le") => {}
            _ => return false,
        }
    }
    rate == Some(PCM_RATE_HZ)
}

/// Check the record before emitting any of its text. A call can first
/// appear as an argument fragment or in a terminal output array.
pub fn has_tool_delta(record: &Value) -> bool {
    match record {
        Value::Array(items) => items.iter().any(has_tool_delta),
        Value::Object(fields) => fields.iter().any(|(name, value)| match name.as_str() {
            "tool_calls" => !value.is_null() && value.as_array().is_none_or(|a| !a.is_empty()),
            "function_call" | "functionCall" => !value.is_null(),
            "type" => matches!(
                value.as_str(),
                Some(
                    "function_call"
                        | "tool_use"
                        | "input_json_delta"
                        | "response.function_call_arguments.delta"
                        | "response.function_call_arguments.done"
                )
            ),
            "choices" | "delta" | "message" | "content_block" | "item" | "response" | "output"
            | "candidates" | "content" | "parts" => has_tool_delta(value),
            _ => false,
        }),
        _ => false,
    }
}

/// The codec supplies assistant text only. Some models also put private
/// thought blocks in that text, including tags split between records.
pub fn visible_answer(mut text: &str) -> Cow<'_, str> {
    if !text.contains('<') {
        return Cow::Borrowed(text);
    }
    let mut visible = String::new();
    let mut hidden = Vec::<&str>::new();
    while let Some((before, tag)) = text.split_once('<') {
        if hidden.is_empty() {
            visible.push_str(before);
        }
        if tag.starts_with(|c: char| c.is_whitespace() || c.is_ascii_digit() || c == '=') {
            if hidden.is_empty() {
                visible.push('<');
            }
            text = tag;
            continue;
        }
        let Some((markup, rest)) = tag.split_once('>') else {
            return Cow::Owned(visible);
        };
        let name = markup
            .trim_start_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or_default();
        if [
            "think",
            "thinking",
            "thought",
            "reasoning",
            "analysis",
            "tool_call",
            "tool_calls",
            "function_call",
        ]
        .iter()
        .any(|tag| name.eq_ignore_ascii_case(tag))
        {
            if markup.starts_with('/') {
                if hidden
                    .last()
                    .is_some_and(|open| open.eq_ignore_ascii_case(name))
                {
                    hidden.pop();
                }
            } else {
                hidden.push(name);
            }
        } else if hidden.is_empty() {
            visible.push('<');
            visible.push_str(markup);
            visible.push('>');
        }
        text = rest;
    }
    if hidden.is_empty() {
        visible.push_str(text);
    }
    Cow::Owned(visible)
}

// Withhold punctuation inside unfinished emphasis or links. Only the visible
// label belongs in the synthesis request, even when a URL contains a period.
fn speech_text(text: &str) -> Cow<'_, str> {
    let visible = visible_answer(text);
    if !visible.contains(['*', '[']) {
        return visible;
    }
    let mut plain = String::new();
    let mut rest = visible.as_ref();
    while let Some(index) = rest.find(['*', '[']) {
        plain.push_str(&rest[..index]);
        rest = &rest[index..];
        if let Some(link) = rest.strip_prefix('[') {
            let Some((label, url)) = link.split_once("](") else {
                break;
            };
            let Some((_, tail)) = url.split_once(')') else {
                break;
            };
            plain.push_str(label);
            rest = tail;
        } else {
            let marker = if rest.starts_with("**") { "**" } else { "*" };
            let Some((emphasis, tail)) = rest[marker.len()..].split_once(marker) else {
                break;
            };
            plain.push_str(emphasis);
            rest = tail;
        }
    }
    plain.push_str(rest);
    Cow::Owned(plain)
}

fn sentence(text: &str, finished: bool) -> Option<&str> {
    for (index, c) in text.char_indices() {
        let end = index + c.len_utf8();
        match c {
            // Do not speculate across markup, code or argument fragments.
            '<' if text[end..].starts_with(|c: char| c.is_alphabetic() || c == '/') => return None,
            '`' | '[' | '{' | '*' => return None,
            '.' if text[end..].starts_with(char::is_alphanumeric) => continue,
            '.' | '!' | '?' | '。' | '！' | '？' => return Some(&text[..end]),
            _ => {}
        }
    }
    (finished && !text.trim().is_empty()).then_some(text)
}

pub(crate) fn first_sentence_ready(text: &str) -> bool {
    sentence(&speech_text(text), false).is_some()
}

/// One immutable settlement for both conversation history and provider replay.
#[derive(Clone)]
pub struct HeardPrefix {
    pub position: PlaybackPosition,
    pub text: String,
}

/// Sentence ends are cumulative source sample offsets under one playback key.
/// A partial HTTP body never establishes a sentence boundary.
#[derive(Default)]
struct SentenceCursor {
    ends: Vec<(usize, String)>,
}

impl SentenceCursor {
    fn submitted(&self) -> usize {
        self.ends.last().map_or(0, |(end, _)| *end)
    }

    fn settle(&self, key: PlaybackKey, position: Option<PlaybackPosition>) -> HeardPrefix {
        let mut position = heard_prefix(key, self.submitted(), position);
        let mut text = String::new();
        let limit = position.confirmed_samples(key);
        position.samples = 0;
        if let Some(limit) = limit {
            for (end, sentence) in &self.ends {
                if *end > limit {
                    break;
                }
                position.samples = *end;
                text.push_str(sentence);
            }
        }
        HeardPrefix {
            position,
            text: text.trim().to_owned(),
        }
    }
}

/// One bounded HTTP response, including a response following tool results.
/// The codec retains any text beyond the single waiting sentence.
pub struct SentenceSpeech {
    output: Arc<dyn VoiceOutput>,
    audio: Arc<dyn AudioBackend>,
    key: PlaybackKey,
    cursor: Arc<Mutex<SentenceCursor>>,
    offset: usize,
    closed: bool,
    next: Option<mpsc::Sender<String>>,
    worker: Option<JoinHandle<Result<(), ModelError>>>,
    worker_abort: Option<tokio::task::AbortHandle>,
    settled: Option<HeardPrefix>,
}

/// A disabled route or a Brain with native audio retains its normal final path.
pub fn stream_sentences(
    output: Option<Arc<dyn VoiceOutput>>,
    brain_audio_output: bool,
    audio: Arc<dyn AudioBackend>,
    key: PlaybackKey,
    strict_confirmed_playback: bool,
) -> Result<Option<SentenceSpeech>, ModelError> {
    let Some(output) = output.filter(|_| !brain_audio_output) else {
        return Ok(None);
    };
    InteractiveCapabilities::default().validate(
        false,
        strict_confirmed_playback,
        audio.playback_precision(),
    )?;
    Ok(output.stream_sentences().then(|| SentenceSpeech {
        output,
        audio,
        key,
        cursor: Default::default(),
        offset: 0,
        closed: false,
        next: None,
        worker: None,
        worker_abort: None,
        settled: None,
    }))
}

impl SentenceSpeech {
    fn start(&mut self, first: String) {
        let (tx, mut rx) = mpsc::channel(1);
        self.next = Some(tx);
        let output = self.output.clone();
        let audio = self.audio.clone();
        let key = self.key;
        let cursor = self.cursor.clone();
        let worker = tokio::spawn(async move {
            let mut part = first;
            loop {
                let count = output.play_stream(part.trim(), audio.as_ref(), key).await?;
                if count == 0 {
                    return Err(invalid_pcm());
                }
                {
                    let mut cursor = cursor.lock().unwrap();
                    let end = cursor.submitted() + count;
                    cursor.ends.push((end, part));
                }
                let Some(next) = rx.recv().await else {
                    return Ok(());
                };
                part = next;
            }
        });
        self.worker_abort = Some(worker.abort_handle());
        self.worker = Some(worker);
    }

    /// Pass the codec's cumulative visible text after each accepted delta.
    /// Never wait for synthesis here: the next record can revoke this response.
    pub fn on_visible_text(&mut self, text: &str) {
        if self.closed || self.next.as_ref().is_some_and(|tx| tx.capacity() == 0) {
            return;
        }
        let text = speech_text(text);
        while let Some(part) = text.get(self.offset..).and_then(|s| sentence(s, false)) {
            if let Some(next) = &self.next {
                let Ok(slot) = next.try_reserve() else { break };
                slot.send(part.to_owned());
            } else {
                self.start(part.to_owned());
            }
            self.offset += part.len();
        }
    }

    /// Drain the remaining text only after successful final validation.
    pub async fn finish(&mut self, text: &str) -> Result<(), ModelError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let text = speech_text(text);
        while let Some(part) = text.get(self.offset..).and_then(|s| sentence(s, true)) {
            if let Some(next) = &self.next {
                let Ok(slot) = next.reserve().await else {
                    break;
                };
                slot.send(part.to_owned());
            } else {
                self.start(part.to_owned());
            }
            self.offset += part.len();
        }
        self.next = None;
        if let Some(worker) = &mut self.worker {
            let result = worker.await;
            self.worker = None;
            result.map_err(|_| ModelError::Cancelled)??;
        }
        Ok(())
    }

    /// Hand remaining sentences to the caller's playback slot without blocking
    /// the control loop. Callers abort or interrupt through this handle.
    pub fn finish_future(
        &mut self,
        text: &str,
    ) -> Option<BoxFuture<'static, Result<(), ModelError>>> {
        if self.closed {
            return None;
        }
        self.closed = true;
        let text = speech_text(text);
        let mut pending = Vec::new();
        while let Some(part) = text.get(self.offset..).and_then(|s| sentence(s, true)) {
            pending.push(part.to_owned());
            self.offset += part.len();
        }
        if pending.is_empty() && self.worker.is_none() {
            return None;
        }
        if self.next.is_none() && !pending.is_empty() {
            let first = pending.remove(0);
            self.start(first);
        }
        let tx = self.next.take();
        let worker = self.worker.take();
        Some(Box::pin(async move {
            if let Some(tx) = tx {
                for part in pending {
                    if tx.send(part).await.is_err() {
                        break;
                    }
                }
            }
            if let Some(worker) = worker {
                let result = worker.await;
                result.map_err(|_| ModelError::Cancelled)??;
            }
            Ok(())
        }))
    }

    /// Synchronously stop active synthesis so pause/handoff never awaits TTS.
    pub fn abort_now(&mut self) {
        self.closed = true;
        self.next = None;
        if let Some(handle) = self.worker_abort.take() {
            handle.abort();
        }
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }

    /// Synchronously stop synthesis, settle the confirmed prefix, and mark playback interrupted.
    pub fn abort_and_settle(&mut self) -> HeardPrefix {
        if let Some(heard) = &self.settled {
            return heard.clone();
        }
        self.abort_now();
        let heard = self.confirmed_prefix();
        self.settled = Some(heard.clone());
        if self.offset != 0 {
            self.audio.interrupted(heard.position);
        }
        heard
    }

    pub fn confirmed_prefix(&self) -> HeardPrefix {
        self.settled.clone().unwrap_or_else(|| {
            self.cursor
                .lock()
                .unwrap()
                .settle(self.key, self.audio.snapshot_playback(self.key))
        })
    }

    /// Cancel only speech. The caller still owns the Brain stream and validates
    /// the tool batch, including any remaining argument fragments.
    pub async fn on_late_tool_delta(&mut self) -> Result<HeardPrefix, AudioError> {
        self.interrupt().await
    }

    pub async fn interrupt(&mut self) -> Result<HeardPrefix, AudioError> {
        if let Some(heard) = &self.settled {
            return Ok(heard.clone());
        }
        self.closed = true;
        self.next = None;
        if let Some(handle) = self.worker_abort.take() {
            handle.abort();
        }
        if let Some(worker) = self.worker.take() {
            worker.abort();
            // No producer may enqueue behind the flush on the new generation.
            let _ = worker.await;
        }
        let heard = self.confirmed_prefix();
        self.settled = Some(heard.clone());
        if self.offset != 0 {
            self.audio.interrupted(heard.position);
            self.audio.flush_playback().await?;
        }
        Ok(heard)
    }
}

impl Drop for SentenceSpeech {
    fn drop(&mut self) {
        if let Some(worker) = &self.worker {
            worker.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::MockAudio,
        models::{OutputId, brain::history::EpochId},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        time::timeout,
    };

    const KEY: PlaybackKey = PlaybackKey {
        epoch: EpochId(3),
        output_id: OutputId(4),
    };
    const REPLY: &str = "Committed reply 你好";

    async fn endpoint() -> (TcpListener, VoiceOutputSettings) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = VoiceOutputSettings {
            enabled: true,
            endpoint: Some(format!(
                "http://{}/v1/audio/speech",
                listener.local_addr().unwrap()
            )),
            model: Some("tts".into()),
            voice: Some("local".into()),
            sample_rate: Some(PCM_RATE_HZ),
            ..Default::default()
        };
        (listener, settings)
    }

    async fn request(listener: &TcpListener, input: &str) -> (TcpStream, String) {
        let (socket, _) = timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut stream = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
        }
        assert!(headers.starts_with("POST /v1/audio/speech "));
        let len = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        let mut body = vec![0; len];
        stream.read_exact(&mut body).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"model":"tts","voice":"local","input":input,"response_format":"pcm"})
        );
        (stream.into_inner(), headers)
    }

    async fn respond(listener: &TcpListener, status: u16, mime: &str, data: &[u8]) {
        let (mut stream, _) = request(listener, REPLY).await;
        let response = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.write_all(data).await.unwrap();
    }

    async fn chunked(listener: &TcpListener, input: &str) -> TcpStream {
        let (mut socket, _) = request(listener, input).await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
        socket
    }

    #[tokio::test]
    async fn odd_fragments_play_before_eof_in_bounded_keyed_packets() {
        let (listener, settings) = endpoint().await;
        let output = build(&settings, None, SessionMeter::new(None)).unwrap();
        let audio = MockAudio::new();
        let server = async {
            let mut socket = chunked(&listener, REPLY).await;
            socket
                .write_all(b"5\r\n\x34\x12\x00\x80\xff\r\n")
                .await
                .unwrap();
            timeout(Duration::from_secs(2), async {
                while !audio.is_playing() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("complete samples must play while HTTP is open");
            assert_eq!(audio.playback_key(), Some(KEY));
            assert_eq!(audio.take_playback(), [vec![0x1234, i16::MIN]]);
            socket.write_all(b"781\r\n\xff").await.unwrap();
            socket.write_all(&[0; 1920]).await.unwrap();
            socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        };
        let (result, ()) = tokio::join!(
            play_final(output.as_deref(), false, REPLY, &audio, KEY),
            server
        );
        result.unwrap();
        let packets = audio.take_playback();
        assert!(packets.iter().all(|p| (1..=480).contains(&p.len())));
        assert_eq!(packets.concat(), [vec![-1], vec![0; 960]].concat());
        assert_eq!(audio.playback_key(), Some(KEY));
    }

    #[tokio::test]
    async fn fragmented_containers_and_truncated_samples_are_rejected() {
        let (listener, settings) = endpoint().await;
        let output = build(&settings, None, SessionMeter::new(None)).unwrap();
        for prefix in [b"RIFF", b"OggS", b"fLaC", b"FORM", b"ID3\x04", b"WAVE"] {
            let audio = MockAudio::new();
            let (result, ()) = tokio::join!(
                play_final(output.as_deref(), false, REPLY, &audio, KEY),
                async {
                    let mut socket = chunked(&listener, REPLY).await;
                    let mut body = Vec::new();
                    for &byte in prefix {
                        body.extend_from_slice(b"1\r\n");
                        body.push(byte);
                        body.extend_from_slice(b"\r\n");
                    }
                    body.extend_from_slice(b"0\r\n\r\n");
                    socket.write_all(&body).await.unwrap();
                }
            );
            assert!(matches!(result, Err(ModelError::Protocol(_))));
            assert_eq!(audio.playback_key(), None);
        }
        let audio = MockAudio::new();
        let (result, ()) = tokio::join!(
            play_final(output.as_deref(), false, REPLY, &audio, KEY),
            async {
                let mut socket = chunked(&listener, REPLY).await;
                socket
                    .write_all(b"3\r\n\x01\x00\x02\r\n0\r\n\r\n")
                    .await
                    .unwrap();
            }
        );
        assert!(matches!(result, Err(ModelError::Protocol(_))));
        assert_eq!(audio.take_playback(), [vec![1]]);
    }

    #[tokio::test]
    async fn buffered_synthesis_shares_the_stream_limit_and_keeps_loopback_keyless() {
        let (listener, mut settings) = endpoint().await;
        settings.api_key_env = Some("CARGO_PKG_NAME".into());
        let dir = tempfile::tempdir().unwrap();
        let store = crate::config::EnvFileStore::new(dir.path().join("env"));
        let output = build_with_store(&settings, &store, SessionMeter::new(None))
            .unwrap()
            .unwrap();
        let (pcm, ()) = tokio::join!(output.synthesize(REPLY), async {
            let (mut socket, headers) = request(&listener, REPLY).await;
            assert!(!headers.to_ascii_lowercase().contains("authorization:"));
            let competing = timeout(Duration::from_secs(1), output.synthesize("second"))
                .await
                .unwrap();
            assert!(matches!(competing, Err(ModelError::Unavailable(_))));
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n\x34\r\n3\r\n\x12\x00\x80\r\n0\r\n\r\n").await.unwrap();
        });
        assert_eq!(pcm.unwrap(), [0x1234, i16::MIN]);
    }

    #[tokio::test]
    async fn only_explicit_remote_credentials_are_resolved() {
        use crate::config::{CredentialsStore, EnvFileStore, SecretValue};

        let dir = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(dir.path().join("env"));
        let (_, mut settings) = endpoint().await;
        settings.credential_name = Some("speech.account".into());
        assert!(resolve_api_key(&settings, &store).unwrap().is_none());
        settings.endpoint = Some("https://speech.example/v1".into());
        assert!(matches!(
            resolve_api_key(&settings, &store),
            Err(ModelError::MissingEnv { .. })
        ));
        store
            .store("speech.account", &SecretValue::new("file-key"))
            .unwrap();
        assert_eq!(
            resolve_api_key(&settings, &store)
                .unwrap()
                .unwrap()
                .expose(),
            "file-key"
        );
        settings.api_key_env = Some("CARGO_PKG_NAME".into());
        assert_eq!(
            resolve_api_key(&settings, &store)
                .unwrap()
                .unwrap()
                .expose(),
            "deskdive"
        );
        settings.enabled = false;
        assert!(resolve_api_key(&settings, &store).unwrap().is_none());
    }

    #[tokio::test]
    async fn tool_and_function_deltas_precede_text_in_the_same_record() {
        let (listener, mut settings) = endpoint().await;
        settings.stream_sentences = true;
        let voice = build(&settings, None, SessionMeter::new(None)).unwrap();
        let audio = Arc::new(MockAudio::new());
        for record in [
            json!({"choices":[{"delta":{"tool_calls":[{"index":0}],"content":"Unsafe."}}]}),
            json!({"choices":[{"delta":{"function_call":{"arguments":"raw."}}}]}),
            json!({"message":{"tool_calls":[{"function":{"name":"inspect"}}]}}),
            json!({"type":"response.function_call_arguments.delta","delta":"raw."}),
            json!({"type":"response.output_item.added","item":{"type":"function_call"}}),
            json!({"response":{"output":[{"type":"function_call"}]}}),
            json!({"content_block":{"type":"tool_use"}}),
            json!({"delta":{"type":"input_json_delta","partial_json":"raw."}}),
            json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"inspect"}}]}}]}),
        ] {
            let mut speech = stream_sentences(voice.clone(), false, audio.clone(), KEY, false)
                .unwrap()
                .unwrap();
            assert!(has_tool_delta(&record), "{record}");
            speech.on_late_tool_delta().await.unwrap();
            speech.on_visible_text("Unsafe.");
            speech.finish("Unsafe.").await.unwrap();
            assert!(audio.playback_key().is_none());
        }
        assert!(!has_tool_delta(&json!({"choices":[{"delta":{
            "tool_calls":[], "reasoning_content":"private.", "content":"ok."
        }}]})));
        assert!(
            timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
    }

    #[test]
    fn private_blocks_are_removed_without_losing_comparisons() {
        for (text, expected) in [
            (
                "<think>hidden <think>nested.</think> still hidden.</think>Done.",
                "Done.",
            ),
            ("<THINK>private.</THINK>Done.", "Done."),
            ("<think>private.</analysis>still private.", ""),
            ("<thought>private.</thought>Done.", "Done."),
            ("Done.<think>reason.", "Done."),
            ("Done.<thi", "Done."),
            (
                "<tool_call>{\"arguments\":\"private.\"}</tool_call>Done.",
                "Done.",
            ),
            ("2 < 3 and 4 > 3.", "2 < 3 and 4 > 3."),
            ("2 < 3.", "2 < 3."),
        ] {
            assert_eq!(visible_answer(text), expected);
        }
    }

    #[tokio::test]
    async fn late_tool_cuts_off_active_and_queued_speech_at_the_last_heard_sentence() {
        use crate::{audio::PlaybackPosition, models::PlaybackPrecision};
        let (listener, mut settings) = endpoint().await;
        let audio = Arc::new(MockAudio::new());
        let start = |settings: &VoiceOutputSettings| {
            let voice = build(settings, None, SessionMeter::new(None)).unwrap();
            assert!(
                stream_sentences(voice.clone(), true, audio.clone(), KEY, false)
                    .unwrap()
                    .is_none()
            );
            stream_sentences(voice, false, audio.clone(), KEY, false).unwrap()
        };
        assert!(start(&settings).is_none());
        settings.stream_sentences = true;
        let mut speech = start(&settings).unwrap();
        speech.on_visible_text("<thi");
        speech.on_visible_text("<think>Hidden. </thi");
        speech.on_visible_text("<think>Hidden. </think>答");
        let first = "<think>Hidden. </think>答复。";
        speech.on_visible_text(first);
        let mut socket = chunked(&listener, "答复。").await;
        speech.on_visible_text(&format!("{first} Next. Later."));
        assert!(
            timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
        socket
            .write_all(b"4\r\n\x01\x00\x02\x00\r\n0\r\n\r\n")
            .await
            .unwrap();
        let mut pending = chunked(&listener, "Next.").await;
        pending
            .write_all(b"4\r\n\x03\x00\x04\x00\r\n")
            .await
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while audio.playback().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(audio.playback_key(), Some(KEY));
        speech.on_visible_text(&format!("{first} Next. Later."));
        audio.set_playback_position(Some(PlaybackPosition {
            key: KEY,
            samples: 3,
            precision: PlaybackPrecision::Confirmed,
        }));
        let heard = speech.on_late_tool_delta().await.unwrap();
        assert_eq!(heard.text, "答复。");
        assert_eq!(heard.position.samples, 2);
        let raw = audio.raw_playback_position().unwrap();
        assert_eq!(raw.key, KEY);
        assert_eq!(raw.confirmed_samples(KEY), Some(3));
        assert!(audio.playback_position().is_none());
        assert_eq!(audio.heard_prefix(), Some(heard.position));
        assert!(audio.playback().is_empty());
        assert_eq!(audio.flush_count(), 1);
        speech.on_visible_text("Never speak this.");
        assert_eq!(speech.on_late_tool_delta().await.unwrap().text, "答复。");
        assert_eq!(audio.flush_count(), 1);
        assert!(
            timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
        // The open HTTP body was cancelled without waiting for a terminal chunk.
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(2), pending.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn pcm_uses_the_committed_reply_and_original_playback_key() {
        let (listener, mut settings) = endpoint().await;
        let meter = SessionMeter::new(None);
        for (path, rate, mime) in [
            (
                "/v1/audio/speech",
                Some(PCM_RATE_HZ),
                "application/octet-stream",
            ),
            (
                "/v1/",
                None,
                "Audio/PCM; RATE=24000; channels=1; format=s16le",
            ),
            ("", Some(PCM_RATE_HZ), "audio/pcm"),
        ] {
            settings.endpoint = Some(format!("http://{}{path}", listener.local_addr().unwrap()));
            settings.sample_rate = rate;
            let output = build(&settings, None, meter.clone()).unwrap();
            let audio = MockAudio::new();
            let (result, ()) = tokio::join!(
                play_final(output.as_deref(), false, REPLY, &audio, KEY),
                respond(&listener, 200, mime, &[0x34, 0x12, 0, 0x80, 0xff, 0xff]),
            );
            result.unwrap();
            assert_eq!(audio.playback_key(), Some(KEY));
            assert_eq!(audio.take_playback(), [vec![0x1234, i16::MIN, -1]]);
        }
        assert!(meter.has_unknown());
    }

    #[tokio::test]
    async fn reject_incompatible_or_missing_format_before_playback() {
        let (listener, mut settings) = endpoint().await;
        let audio = MockAudio::new();
        let meter = SessionMeter::new(None);
        settings.sample_rate = Some(16_000);
        assert!(matches!(
            build(&settings, None, meter.clone()),
            Err(ModelError::Config(_))
        ));
        settings.sample_rate = Some(PCM_RATE_HZ);
        let output = build(&settings, None, meter).unwrap();
        for (mime, data) in [
            ("audio/wav", &[0, 0][..]),
            ("audio/pcm;rate=16000", &[0, 0]),
            ("audio/pcm;rate=24000;channels=2", &[0; 4]),
            ("audio/pcm;rate=24000;format=f32le", &[0; 4]),
            ("audio/pcm;rate=24000", b"RIFF....WAVE"),
            ("audio/pcm;rate=24000", &[0]),
            ("audio/pcm;rate=24000", &[]),
        ] {
            let (result, ()) = tokio::join!(
                play_final(output.as_deref(), false, REPLY, &audio, KEY),
                respond(&listener, 200, mime, data),
            );
            assert!(matches!(result, Err(ModelError::Protocol(_))), "{mime}");
            assert_eq!(audio.playback_key(), None);
        }
    }

    #[test]
    fn raw_audio_requires_an_explicit_rate_and_cannot_override_it() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "audio/pcm".parse().unwrap());
        assert!(!compatible_pcm(&headers, None));
        headers.append(CONTENT_TYPE, "audio/pcm;rate=16000".parse().unwrap());
        assert!(!compatible_pcm(&headers, Some(PCM_RATE_HZ)));
    }

    #[tokio::test]
    async fn disabled_blank_and_brain_audio_skip_http_and_playback() {
        let (listener, settings) = endpoint().await;
        let audio = MockAudio::new();
        let meter = SessionMeter::new(None);
        let disabled = build(&Default::default(), None, meter.clone()).unwrap();
        assert!(disabled.is_none());
        let output = build(&settings, None, meter.clone()).unwrap();
        for (voice, brain_audio, text) in [
            (&disabled, false, REPLY),
            (&output, true, REPLY),
            (&output, false, " \n "),
        ] {
            play_final(voice.as_deref(), brain_audio, text, &audio, KEY)
                .await
                .unwrap();
        }
        assert!(!meter.has_unknown());
        assert!(
            timeout(Duration::from_millis(10), listener.accept())
                .await
                .is_err()
        );
        assert_eq!(audio.playback_key(), None);
    }

    #[tokio::test]
    async fn provider_errors_do_not_echo_secrets_or_change_the_text() {
        let (listener, settings) = endpoint().await;
        let output = build(&settings, Some("private-key"), SessionMeter::new(None)).unwrap();
        let audio = MockAudio::new();
        let text = REPLY.to_owned();
        let error = format!("private-key {text}");
        let (result, ()) = tokio::join!(
            play_final(output.as_deref(), false, &text, &audio, KEY),
            respond(&listener, 400, "text/plain", error.as_bytes()),
        );
        assert!(
            matches!(result, Err(ModelError::Http { status: 400, message }) if message == "Voice synthesis: HTTP 400")
        );
        assert_eq!(audio.playback_key(), None);
        assert_eq!(text, REPLY);
    }

    #[test]
    fn prop_voice_output_decodes_pcm_and_wav_headers_to_24k() {
        let mut h = HeaderMap::new();
        h.insert(CONTENT_TYPE, "audio/wav".parse().unwrap());
        assert!(is_wav_content_type(&h));
        h.insert(CONTENT_TYPE, "audio/pcm; rate=24000".parse().unwrap());
        assert!(!is_wav_content_type(&h));

        // Build a minimal 16 kHz mono 16-bit PCM RIFF/WAVE payload (160 samples = 10 ms).
        let samples: Vec<i16> = (0..160).map(|i| ((i as f32 * 0.2).sin() * 8000.0) as i16).collect();
        let data_bytes = (samples.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes()); // chunk size
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&16_000u32.to_le_bytes()); // sample rate
        wav.extend_from_slice(&(16_000u32 * 2).to_le_bytes()); // byte rate
        wav.extend_from_slice(&2u16.to_le_bytes()); // block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for s in &samples {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let decoded = decode_wav_to_24k_mono(&wav).expect("16 kHz mono WAV must decode to 24 kHz");
        assert_eq!(decoded.len(), 240, "160 @ 16k -> 240 @ 24k");
        assert!(decode_wav_to_24k_mono(b"not-a-wav").is_none());
    }
}
