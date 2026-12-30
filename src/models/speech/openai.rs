//! Split live audio into bounded WAVs. Only a confirmed pause commits the
//! joined utterance. File transcription also flushes its last WAV on EOF.
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use futures::{FutureExt, StreamExt, future::BoxFuture};
use tokio::{
    sync::Notify,
    time::{Duration, Instant, timeout_at},
};
use uuid::Uuid;

use super::{
    Ctx, Input, ModelError, Output, Pcm, ProfileConfig, Speech, SpeechEvent, keyword::open_epoch,
};
use crate::models::brain::transport::{Events, Transport, invalid_response, output};
use crate::models::exchange::{
    bounded::{BoundedWire, Reports},
    usage::Billing,
};

const RATE: usize = 16_000;
const BLOCK: usize = RATE / 50;
const PRE_ROLL: usize = 4 * BLOCK; // 80 ms, including the first loud block
const MIN_FLOOR: f32 = 160.0;
const MAX_FLOOR: f32 = 512.0;
pub(super) const MAX_SAMPLES: usize = RATE * 30;
const SILENCE: usize = RATE * 2 / 5;
const PREVIEW_CHARS: usize = 512;
const PREVIEW_INTERVAL: Duration = Duration::from_millis(100);
const FAILED_RETRY_TTL: Duration = Duration::from_secs(60);
const MAX_PROMPT_BYTES: usize = 512;

fn stream_rejected(message: &str) -> bool {
    let status = message
        .split_once(" (")
        .map_or(message, |(status, _)| status);
    matches!(status, "HTTP 400" | "HTTP 422" | "HTTP 501")
}

#[derive(Clone)]
pub(super) struct Transcriber {
    billing: Billing,
    local: bool,
    timeout_secs: Option<u64>,
    transport: Transport,
    model: String,
    streaming: Arc<AtomicBool>,
    prompt_supported: Arc<AtomicBool>,
    context_prompt: Arc<RwLock<(String, Vec<String>)>>,
    last_failed: Arc<Mutex<Option<(Instant, Pcm)>>>,
    retry_notify: Arc<Notify>,
}

impl Transcriber {
    pub fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        billing: Billing,
    ) -> Result<Self, ModelError> {
        let endpoint = profile.endpoint_url()?;
        let transport = Transport::new(endpoint, key, "authorization")?.with_http_headers(&billing);
        if transport.websocket() {
            return Err(ModelError::Config(
                "Transcription requires an HTTP endpoint".into(),
            ));
        }
        let model = profile
            .model_id()
            .ok_or_else(|| ModelError::Config("Transcription requires a model".into()))?;
        Ok(Self {
            billing,
            timeout_secs: profile.timeout_secs,
            local: url::Url::parse(endpoint)
                .ok()
                .is_some_and(|url| super::loopback(&url)),
            transport,
            streaming: Arc::new(AtomicBool::new(model != "whisper-1")),
            prompt_supported: Arc::new(AtomicBool::new(true)),
            context_prompt: Arc::new(RwLock::new((String::new(), Vec::new()))),
            last_failed: Arc::new(Mutex::new(None)),
            retry_notify: Arc::new(Notify::new()),
            model,
        })
    }

    fn current_prompt(&self) -> (Option<String>, Vec<String>) {
        let guard = self.context_prompt.read().unwrap();
        let prompt = (self.local
            && self.prompt_supported.load(Ordering::Relaxed)
            && !guard.0.is_empty())
        .then(|| guard.0.clone());
        (prompt, guard.1.clone())
    }

    async fn transcribe(
        &self,
        ctx: &Ctx,
        pcm: Pcm,
        previews: Option<&Events<SpeechEvent>>,
        controlled: bool,
        can_upload: impl Fn() -> bool,
    ) -> Result<String, ModelError> {
        let try_stream = self.streaming.load(Ordering::Relaxed);
        let language = super::transcription_language(&self.billing);
        let (prompt_text, _) = self.current_prompt();
        let send = async |stream, prompt: Option<&str>| {
            let boundary = Uuid::new_v4().simple().to_string();
            let request = self
                .transport
                .post("/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(multipart(
                    &boundary,
                    &self.model,
                    language,
                    prompt,
                    &pcm,
                    stream,
                ));
            // Admission can wait behind another paid request. Recheck before
            // each attempt (including retry), but keep reading an admitted
            // response: it may contain a spoken Stop.
            let admitted = AtomicBool::new(false);
            let mut attempt = std::pin::pin!(BoundedWire::start(
                ctx,
                &self.billing,
                self.timeout_secs,
                Reports::Cumulative(None),
                || {
                    admitted.store(true, Ordering::Relaxed);
                    request
                },
            ));
            std::future::poll_fn(|cx| {
                if !admitted.load(Ordering::Relaxed) && !can_upload() {
                    return std::task::Poll::Ready(Err(ModelError::Cancelled));
                }
                attempt.as_mut().poll(cx).map_err(|e| e.error)
            })
            .await
        };
        let active_prompt = prompt_text.as_deref();
        let mut retried_without_prompt = false;
        let (mut records, retried_without_streaming) = match send(try_stream, active_prompt).await {
            Ok(records) => (records, false),
            Err(ModelError::Http {
                status: 400 | 422, ..
            }) if active_prompt.is_some() => {
                retried_without_prompt = true;
                match send(try_stream, None).await {
                    Ok(records) => (records, false),
                    Err(ModelError::Http {
                        status: 400 | 422 | 501,
                        ..
                    }) if try_stream => (send(false, None).await?, true),
                    Err(ModelError::Transport(ref msg)) if try_stream && stream_rejected(msg) => {
                        (send(false, None).await?, true)
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(ModelError::Http {
                status: 400 | 422 | 501,
                ..
            }) if try_stream => (send(false, active_prompt).await?, true),
            Err(ModelError::Transport(ref msg)) if try_stream && stream_rejected(msg) => {
                (send(false, active_prompt).await?, true)
            }
            Err(error) => return Err(error),
        };
        if retried_without_prompt {
            self.prompt_supported.store(false, Ordering::Relaxed);
        }
        let mut text = String::new();
        let mut due = None;
        let mut dirty = false;
        loop {
            let mut next = std::pin::pin!(records.next());
            // Coalesce each burst without cancelling the pending record read.
            let record = match (controlled, previews, due) {
                (true, Some(events), Some(at)) => match timeout_at(at, &mut next).await {
                    Ok(record) => record,
                    Err(_) => {
                        events.emit(SpeechEvent::Partial(preview(&text))).await?;
                        due = None;
                        next.await
                    }
                },
                _ => next.await,
            };
            let Some(record) = record.map_err(|e| e.error)? else {
                break;
            };
            match record["type"].as_str() {
                Some("transcript.text.delta") => {
                    let delta = record["delta"].as_str().ok_or_else(invalid_response)?;
                    if let Some(events) = previews
                        && !delta.is_empty()
                    {
                        text.push_str(delta);
                        if text.len() > PREVIEW_CHARS * 4 {
                            text = preview(&text);
                        }
                        let now = Instant::now();
                        if controlled {
                            due.get_or_insert(now + PREVIEW_INTERVAL);
                        } else if due.is_none_or(|at| now >= at) {
                            events.emit(SpeechEvent::Partial(preview(&text))).await?;
                            due = Some(now + PREVIEW_INTERVAL);
                            dirty = false;
                        } else {
                            dirty = true;
                        }
                    }
                }
                Some("transcript.text.done") | None => {
                    let final_text = record["text"].as_str().ok_or_else(invalid_response)?;
                    if retried_without_streaming {
                        self.streaming.store(false, Ordering::Relaxed);
                    }
                    if let Some(events) = previews
                        && dirty
                    {
                        events.emit(SpeechEvent::Partial(preview(&text))).await?;
                    }
                    return Ok(final_text.into());
                }
                _ => {}
            }
        }
        Err(ModelError::Protocol(
            "Transcription ended without final text".into(),
        ))
    }
}

fn preview(text: &str) -> String {
    if let Some((index, ch)) = text.char_indices().rev().nth(PREVIEW_CHARS - 1)
        && index > 0
    {
        format!("…{}", &text[index + ch.len_utf8()..])
    } else {
        text.into()
    }
}

fn append_segment(text: &mut String, segment: &str) {
    if !text.is_empty()
        && !segment.is_empty()
        && !text.ends_with(char::is_whitespace)
        && !segment.starts_with(char::is_whitespace)
    {
        text.push(' ');
    }
    text.push_str(segment);
}

// Zero padding can share a block with a short clip. Keep it in the WAV
// and count the trailing samples toward the pause without diluting the RMS.
fn block_level(block: &[i16]) -> (f32, usize) {
    let Some(last) = block.iter().rposition(|&s| s != 0) else {
        return (0.0, block.len());
    };
    let first = block.iter().take_while(|&&s| s == 0).count();
    let signal = &block[first..=last];
    let energy: i64 = signal.iter().map(|&s| i64::from(s).pow(2)).sum();
    let rms = (energy as f32 / signal.len() as f32).sqrt();
    (rms, block.len() - last - 1)
}

struct VoiceGate {
    floor: f32,
    pre_roll: VecDeque<i16>,
    controlled: bool,
    pending_samples: usize,
    in_speech: bool,
    quiet: usize,
    samples: Vec<i16>,
    spectral: super::vad::SpectralVad,
}

impl VoiceGate {
    fn new() -> Self {
        Self {
            floor: MIN_FLOOR,
            controlled: false,
            pre_roll: VecDeque::with_capacity(PRE_ROLL),
            pending_samples: 0,
            in_speech: false,
            quiet: 0,
            samples: Vec::new(),
            spectral: super::vad::SpectralVad::default(),
        }
    }

    // A clip consisting of just one loud block can also be confirmed by
    // digital silence or EOF. A lone spike amid mic noise doesn't qualify.
    fn isolated_burst(&self) -> bool {
        self.pending_samples != 0 && self.pending_samples == self.pre_roll.len()
    }

    fn starts(&mut self, block: &[i16], level: f32) -> bool {
        let raw_loud = level >= 3.0 * self.floor;
        let spectral_ok = !raw_loud || self.spectral.allows_speech(block);
        let loud = raw_loud && spectral_ok;
        if (loud && self.pending_samples != 0) || (level == 0.0 && self.isolated_burst()) {
            self.pending_samples = 0;
            return true;
        }

        self.pending_samples = if loud { block.len() } else { 0 };
        // Never feed a high-energy block rejected only by SpectralVad back into
        // the noise floor; otherwise rejected speech spikes floor to MAX_FLOOR
        // and swallows the entire utterance.
        if !raw_loud || level <= MAX_FLOOR {
            // Adapt upward quickly within the ambient cap so a short warm-up noise
            // raises the noise floor before speech starts, while decaying slowly.
            let alpha = if level > self.floor { 0.40 } else { 0.05 };
            self.floor = (self.floor + alpha * (level - self.floor)).clamp(MIN_FLOOR, MAX_FLOOR);
        }
        if level == 0.0 && !self.controlled {
            self.pre_roll.clear();
        } else {
            let excess = (self.pre_roll.len() + block.len()).saturating_sub(if self.controlled {
                RATE / 10 + BLOCK
            } else {
                PRE_ROLL
            });
            self.pre_roll.drain(..excess);
            self.pre_roll.extend(block);
        }
        false
    }
}

/// Strip model metadata tags (`<asr_text>`, `<|zh|>`, etc.), non-speech audio
/// markers (`[BLANK_AUDIO]`, `(laughter)`), and known whisper/ASR silence
/// hallucinations without altering real commands or numeric brackets.
fn clean_transcript(raw: &str) -> String {
    let mut s = raw.to_owned();
    // Strip SenseVoice / Qwen3-ASR angle-pipe tags `<|...|>` and `<asr_text>` tags.
    while let Some(start) = s.find("<|") {
        if let Some(rel_end) = s[start + 2..].find("|>") {
            s.replace_range(start..start + 2 + rel_end + 2, "");
        } else {
            break;
        }
    }
    // Strip Qwen3-ASR `language Chinese<asr_text>...` or `language None<asr_text>...`
    // prefix before removing bare `<asr_text>` tags so the metadata never leaks.
    if let Some(pos) = s.find("<asr_text>") {
        let prefix = s[..pos].trim();
        if prefix.is_empty()
            || prefix
                .get(..9)
                .is_some_and(|p| p.eq_ignore_ascii_case("language "))
        {
            s.drain(..pos + "<asr_text>".len());
        }
    }
    for tag in ["<asr_text>", "</asr_text>", "<|endoftext|>"] {
        if s.contains(tag) {
            s = s.replace(tag, "");
        }
    }
    for marker in [
        "[BLANK_AUDIO]",
        "[blank_audio]",
        "[MUSIC]",
        "[music]",
        "[SILENCE]",
        "[silence]",
        "[NOISE]",
        "[noise]",
        "[APPLAUSE]",
        "[LAUGHTER]",
        "(silence)",
        "(music)",
        "(laughter)",
        "(applause)",
        "[静音]",
        "[噪音]",
        "[噪声]",
        "[音乐]",
        "[掌声]",
        "[笑声]",
        "（静音）",
        "（噪音）",
        "（噪声）",
        "（音乐）",
        "（掌声）",
        "（笑声）",
    ] {
        if s.contains(marker) {
            s = s.replace(marker, "");
        }
    }
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let normalized = trimmed
        .trim_end_matches(['.', '!', '。', '！', '?', '？'])
        .trim()
        .to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "谢谢观看"
            | "感谢观看"
            | "感谢收看"
            | "请不吝点赞"
            | "请不吝点赞 订阅 转发 打赏支持明镜与点点栏目"
            | "字幕由社区提供"
            | "字幕提供"
            | "thank you for watching"
            | "thanks for watching"
            | "subtitles by amara.org"
            | "amara.org"
    ) {
        return String::new();
    }
    trimmed.to_owned()
}

/// Trim excessive leading/trailing silence from live microphone utterances
/// before local ASR upload, preserving 160 ms plosive margins on both sides.
fn trim_utterance_silence(samples: &[i16], floor: f32) -> Vec<i16> {
    const MARGIN_BLOCKS: usize = 8; // 160 ms at 20 ms/block
    if samples.len() <= BLOCK * (MARGIN_BLOCKS * 2 + 2) {
        return samples.to_vec();
    }
    let threshold = (2.0 * floor).max(MIN_FLOOR * 1.5);
    let total_blocks = samples.len().div_ceil(BLOCK);
    let mut first_voiced = None;
    let mut last_voiced = None;
    for i in 0..total_blocks {
        let start = i * BLOCK;
        let end = (start + BLOCK).min(samples.len());
        if block_level(&samples[start..end]).0 >= threshold {
            first_voiced.get_or_insert(i);
            last_voiced = Some(i);
        }
    }
    let (Some(first), Some(last)) = (first_voiced, last_voiced) else {
        return samples.to_vec();
    };
    let start_sample = first.saturating_sub(MARGIN_BLOCKS) * BLOCK;
    let end_sample = ((last + 1 + MARGIN_BLOCKS) * BLOCK).min(samples.len());
    samples[start_sample..end_sample].to_vec()
}

/// Normalize a comma-separated hotword prompt (never allowing newlines, which
/// cause Qwen3-ASR to translate Chinese speech into English).
fn sanitize_hotword_prompt(raw: &str) -> (String, Vec<String>) {
    let mut labels = Vec::new();
    let mut out = String::new();
    for part in raw.split([',', '，', '\n', '\r']) {
        let clean: String = part
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(24)
            .collect();
        let clean = clean.trim();
        if clean.is_empty() || labels.iter().any(|existing: &String| existing.eq_ignore_ascii_case(clean)) {
            continue;
        }
        let sep = if out.is_empty() { "" } else { ", " };
        if out.len() + sep.len() + clean.len() > MAX_PROMPT_BYTES {
            break;
        }
        out.push_str(sep);
        out.push_str(clean);
        labels.push(clean.to_owned());
        if labels.len() >= 48 {
            break;
        }
    }
    (out, labels)
}

fn is_dictation_utterance(text: &str) -> bool {
    let trimmed = text.trim();
    ["帮我输入", "请帮我输入", "请输入", "输入", "帮我打字", "请帮我打字", "请打字", "打字", "听写", "type ", "dictate "]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix) || trimmed.to_ascii_lowercase().starts_with(prefix))
}

fn homophone_skeleton(s: &str) -> String {
    s.trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '终' | '重' => 'z',
            '止' | '置' => 's',
            '发' => 'f',
            '松' | '送' => 'o',
            '设' => 'e',
            '制' => 's',
            '非' | '飞' => 'v',
            '叔' | '书' => 'u',
            '微' | '卫' => 'w',
            '心' | '信' => 'x',
            '车' | '撤' => 'c',
            '校' | '销' | '消' => 'q',
            '保' => 'b',
            '村' | '存' => 'n',
            '白' => 'a',
            '版' | '板' => 'd',
            other => other,
        })
        .collect()
}

/// Apply conservative command-context homophone corrections without ever
/// altering literal dictation payloads.
fn snap_asr_homophones(text: &str, screen_labels: &[String]) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || is_dictation_utterance(trimmed) {
        return trimmed.to_owned();
    }
    let mut s = trimmed.to_owned();
    for (bad, good) in [
        ("打开非书", "打开飞书"),
        ("打开飞叔", "打开飞书"),
        ("切换到非书", "切换到飞书"),
        ("切换到飞叔", "切换到飞书"),
        ("打开微心", "打开微信"),
        ("打开卫信", "打开微信"),
        ("切换到微心", "切换到微信"),
        ("切换到卫信", "切换到微信"),
        ("打开考德克斯", "打开Codex"),
        ("打开科德克斯", "打开Codex"),
        ("打开白版", "打开白板"),
        ("车校", "撤销"),
        ("撤消", "撤销"),
        ("重坐", "重做"),
        ("保村", "保存"),
        ("退个", "退格"),
    ] {
        if s.contains(bad) {
            s = s.replace(bad, good);
        }
    }
    let lower = s.to_ascii_lowercase();
    if lower == "打开code x" || lower == "打开 code x" {
        return "打开Codex".into();
    }
    if lower == "打开excalibur" || lower == "打开 excalibur" || lower == "open excalibur" {
        return "打开Excalidraw".into();
    }
    if !screen_labels.is_empty() {
        for prefix in ["点击", "点开", "点"] {
            if let Some(rest) = s.strip_prefix(prefix) {
                let raw_label = rest
                    .trim()
                    .trim_end_matches(['。', '！', '.', '!'])
                    .trim_end_matches("按钮")
                    .trim();
                if raw_label.is_empty() {
                    break;
                }
                if screen_labels.iter().any(|l| l.eq_ignore_ascii_case(raw_label)) {
                    break;
                }
                let target_key = homophone_skeleton(raw_label);
                let matches: Vec<&String> = screen_labels
                    .iter()
                    .filter(|l| homophone_skeleton(l) == target_key && !l.is_empty())
                    .collect();
                if let [unique] = matches.as_slice() {
                    let suffix = if rest.trim_end_matches(['。', '！', '.', '!']).ends_with("按钮") {
                        "按钮"
                    } else {
                        ""
                    };
                    return format!("{prefix}{unique}{suffix}");
                }
                break;
            }
        }
    }
    s
}

// Only tune default endpointing for the local BaiStudio recognizer. A
// hypothesis can adjust a pause, never issue an action or commit a segment.
#[cfg(test)]
fn pause_samples(text: &str) -> usize {
    pause_samples_for(text, 0)
}

fn pause_samples_for(text: &str, voiced_samples: usize) -> usize {
    if text.trim_end().ends_with(['，', ',']) {
        return RATE;
    }
    let unclosed = text.chars().filter(|&c| c == '（').count()
        > text.chars().filter(|&c| c == '）').count()
        || text.chars().filter(|&c| c == '《').count()
            > text.chars().filter(|&c| c == '》').count()
        || text.chars().filter(|&c| c == '(').count() > text.chars().filter(|&c| c == ')').count()
        || text.chars().filter(|&c| c == '“').count()
            > text.chars().filter(|&c| c == '”').count();
    if unclosed {
        return RATE;
    }
    let text = text.trim().trim_end_matches(['。', '！', '.', '!']);
    if text.is_empty() {
        return RATE * 3 / 5;
    }
    let lower = text.to_ascii_lowercase();
    let sequence = text.starts_with('先');
    if (sequence && !text.contains("然后"))
        || text.ends_with("然后")
        || text.ends_with("并且")
        || text.ends_with("接着")
        || text.ends_with("但是")
        || text.ends_with("不过")
        || text.ends_with("而且")
        || text.ends_with("如果")
        || text.ends_with("不对")
        || text.ends_with("改成")
        || text.ends_with("顺便")
        || text.ends_with("帮我把")
        || matches!(
            lower.as_str(),
            "帮我"
                | "请帮我"
                | "打开"
                | "切换到"
                | "切到"
                | "输入"
                | "听写"
                | "打字"
                | "点击"
                | "百度搜索"
                | "谷歌搜索"
                | "b站搜索"
                | "知乎搜索"
                | "github搜索"
                | "在浏览器搜"
                | "在浏览器搜索"
        )
    {
        return RATE;
    }
    let last = text.rsplit_once("然后").map_or(text, |(_, s)| s);
    let last_lower = last.to_ascii_lowercase();
    if (last.starts_with("点击") && last.ends_with("按钮"))
        || (last.starts_with('按') && last.ends_with('键'))
        || matches!(
            last_lower.as_str(),
            "stop"
                | "cancel"
                | "停"
                | "停止"
                | "停下"
                | "住手"
                | "别动"
                | "取消"
                | "取消操作"
                | "不要了"
                | "算了"
                | "撤销"
                | "撤回"
                | "重做"
                | "复制"
                | "粘贴"
                | "剪切"
                | "保存"
                | "保存文件"
                | "保存文档"
                | "退格"
                | "全选"
                | "回车"
                | "换行"
                | "向上滚"
                | "向下滚"
                | "往上滑"
                | "往下滑"
                | "上一页"
                | "下一页"
                | "回到顶部"
                | "滚到底部"
                | "再来一次"
                | "再滚一点"
                | "继续滚"
                | "刷新"
                | "刷新页面"
                | "后退"
                | "前进"
                | "新建标签页"
                | "关闭标签页"
                | "恢复标签页"
                | "上一个标签页"
                | "下一个标签页"
                | "切换窗口"
                | "显示桌面"
                | "放大"
                | "缩小"
                | "全屏"
                | "打开微信"
                | "打开飞书"
                | "打开钉钉"
                | "打开浏览器"
                | "打开白板"
                | "打开在线画图"
                | "打开百度"
                | "打开知乎"
                | "打开b站"
                | "打开github"
                | "打开codex"
                | "打开终端"
                | "打开计算器"
                | "切换到微信"
                | "切换到浏览器"
                | "切换到飞书"
                | "切换到chrome"
                | "切换到codex"
        )
    {
        RATE * 2 / 5
    } else if voiced_samples >= RATE * 7 / 2 {
        RATE * 11 / 10
    } else {
        RATE * 3 / 5
    }
}

enum Segment {
    Start,
    Early(Pcm, Option<Arc<AtomicUsize>>, usize),
    Retract,
    Upload { samples: Pcm, finish: bool },
}

fn segments(
    ctx: Ctx,
    mut pcm: Input<Pcm>,
    mut policy: Option<super::CapturePolicy>,
    local: bool,
    adaptive: bool,
) -> Output<(u64, Segment)> {
    output(ctx, move |events| async move {
        let mut gate = VoiceGate::new();
        gate.controlled = policy.is_some();
        let eot = policy.as_mut().and_then(|p| p.eot.take());
        let forwarding = policy.as_mut().and_then(|p| p.gate.take());
        let mut epoch = 0;
        let mut previous_tail = Vec::new();
        let mut extended = false;
        let (early, silence, minimum, check) = policy.map_or((SILENCE, SILENCE, 0, None), |cfg| {
            (cfg.early, cfg.silence, cfg.minimum, cfg.check)
        });
        let adaptive = adaptive
            && check.is_none()
            && eot.is_none()
            && early == RATE / 4
            && silence == RATE * 3 / 5;
        let early = if adaptive { RATE * 16 / 100 } else { early };
        let mut hint: Option<Arc<AtomicUsize>> = None;
        let mut block = Vec::with_capacity(BLOCK);
        let mut speculative = false;
        let mut rolled = false;
        let mut voiced = 0;
        let mut ptt_active = false;
        let mut frame = Vec::new().into_iter();
        let ptt = super::vad::PttController::global();
        loop {
            let mut eof = false;
            let mut ptt_released = false;
            while block.len() < BLOCK {
                if let Some(sample) = frame.next() {
                    if ptt.is_enabled() {
                        if ptt.is_held() {
                            ptt_active = true;
                            block.push(sample);
                            if gate.samples.len() + block.len() == MAX_SAMPLES {
                                break;
                            }
                        } else if ptt_active {
                            ptt_released = true;
                            break;
                        }
                        continue;
                    }
                    block.push(sample);
                    if gate.samples.len() + block.len() == MAX_SAMPLES {
                        break;
                    }
                    if gate.in_speech
                        && [
                            early,
                            if extended {
                                silence.saturating_mul(2)
                            } else {
                                silence
                            },
                        ]
                        .contains(&(gate.quiet + block.len()))
                        && block_level(&block).0 < 2.0 * gate.floor
                    {
                        break;
                    }
                } else if ptt.is_enabled() && ptt_active && !ptt.is_held() {
                    ptt_released = true;
                    break;
                } else if let Some(next) = tokio::select! {
                    biased;
                    _ = ptt.notified(), if ptt.is_enabled() && ptt_active => {
                        ptt_released = true;
                        break;
                    }
                    item = pcm.next() => item,
                } {
                    let Some(current) = open_epoch(forwarding.as_ref()) else {
                        continue;
                    };
                    if current != epoch {
                        // Never join pre-roll or an unfinished utterance across a closed gate.
                        epoch = current;
                        gate = VoiceGate::new();
                        gate.controlled = true;
                        block.clear();
                        previous_tail.clear();
                        extended = false;
                        speculative = false;
                        rolled = false;
                        voiced = 0;
                        ptt_active = false;
                    }
                    tokio::task::consume_budget().await;
                    frame = next.into_iter();
                } else {
                    eof = true;
                    break;
                }
            }
            let emit = |segment| events.emit((epoch, segment));
            if ptt.is_enabled() {
                if !block.is_empty() {
                    if !gate.in_speech {
                        gate.in_speech = true;
                        emit(Segment::Start).await?;
                    }
                    gate.samples.extend_from_slice(&block);
                    voiced += block.len();
                    block.clear();
                }
                if (ptt_released || eof || gate.samples.len() >= MAX_SAMPLES) && !gate.samples.is_empty() {
                    let raw = std::mem::take(&mut gate.samples);
                    gate.in_speech = false;
                    ptt_active = false;
                    voiced = 0;
                    emit(Segment::Upload {
                        samples: raw,
                        finish: true,
                    })
                    .await?;
                }
                if eof {
                    break;
                }
                continue;
            }
            let (level, padding) = block_level(&block);
            if !gate.in_speech {
                let pending = gate.pending_samples;
                if !gate.starts(&block, level) {
                    gate.quiet = padding;
                    block.clear();
                    if !eof {
                        continue;
                    }
                    if !gate.isolated_burst() || minimum > 0 {
                        break;
                    }
                }
                voiced = pending;
                gate.samples.extend(gate.pre_roll.drain(..));
                if voiced >= minimum {
                    emit(Segment::Start).await?;
                }
            }
            gate.samples.extend_from_slice(&block);
            let hold_threshold = if speculative {
                1.6 * gate.floor
            } else {
                2.0 * gate.floor
            };
            if level < hold_threshold {
                gate.quiet += block.len();
            } else {
                let previous = voiced;
                voiced += block.len() - padding;
                if previous < minimum && voiced >= minimum {
                    emit(Segment::Start).await?;
                }
                gate.quiet = padding;
                extended = false;
                if speculative {
                    emit(Segment::Retract).await?;
                    speculative = false;
                }
            }
            block.clear();
            let full = gate.samples.len() >= MAX_SAMPLES;
            let threshold = if speculative {
                hint.as_ref().map_or(silence, |h| h.load(Ordering::Relaxed))
            } else {
                silence
            };
            let mut pause = gate.quiet >= threshold && check.is_none_or(|test| test(&gate.samples));
            if pause
                && voiced >= minimum
                && let Some(sidecar) = &eot
                && open_epoch(forwarding.as_ref()) == Some(epoch)
            {
                // A low probability can extend this pause once, never shorten
                // the configured silence or defer an utterance indefinitely.
                if !extended {
                    extended = !sidecar.complete(&previous_tail, &gate.samples).await;
                }
                pause = !extended || gate.quiet >= silence.saturating_mul(2);
            }
            gate.in_speech = !pause;
            if gate.controlled && full && !pause {
                if eot.is_some() {
                    previous_tail =
                        gate.samples[MAX_SAMPLES - crate::models::wire::turn::WINDOW..].to_vec();
                }
                emit(Segment::Upload {
                    samples: std::mem::take(&mut gate.samples),
                    finish: false,
                })
                .await?;
                rolled = true;
                speculative = false;
            } else if eof || full || pause {
                if gate.controlled && pause {
                    let keep = gate.quiet.min(RATE / 10).min(gate.samples.len());
                    gate.pre_roll
                        .extend(&gate.samples[gate.samples.len() - keep..]);
                }
                // Only a real pause can commit a live utterance. A quiet tail
                // across the WAV boundary needs no additional transcription.
                let has_voice = gate.samples.len() > gate.quiet;
                if (!gate.controlled || pause) && (rolled || has_voice) && voiced >= minimum {
                    if !has_voice {
                        gate.samples.clear();
                    }
                    let samples = if adaptive && !gate.samples.is_empty() {
                        let raw = std::mem::take(&mut gate.samples);
                        trim_utterance_silence(&raw, gate.floor)
                    } else {
                        std::mem::take(&mut gate.samples)
                    };
                    emit(Segment::Upload {
                        samples,
                        finish: true,
                    })
                    .await?;
                } else if speculative || rolled {
                    emit(Segment::Retract).await?;
                }
                gate.samples.clear();
                speculative = false;
                rolled = false;
                extended = false;
                previous_tail.clear();
            } else if !speculative
                && local
                && early < silence
                && gate.quiet >= early.max(1)
                && voiced >= minimum
                && gate.samples.len() > gate.quiet
            {
                speculative = true;
                // A late reply for an earlier pause cannot shorten this one.
                hint = adaptive.then(|| Arc::new(AtomicUsize::new(silence)));
                emit(Segment::Early(gate.samples.clone(), hint.clone(), voiced)).await?;
            }
            if eof {
                break;
            }
        }
        Ok(())
    })
}

// Keep the microphone draining even while a committed upload or a Decider
// is pending. Bound the queue by utterance events, not by tiny PCM packets.
fn continuous(mut segments: Output<(u64, Segment)>) -> Output<(u64, Segment)> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                next = segments.next() => {
                    let Some(event) = next else { break };
                    if tx.send(event).await.is_err() { break; }
                }
            }
        }
    });
    futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed()
}

impl Speech for Transcriber {
    fn set_context_prompt(&self, prompt: String) {
        let parsed = sanitize_hotword_prompt(&prompt);
        *self.context_prompt.write().unwrap() = parsed;
    }

    fn retry_last_failed(&self) -> bool {
        let valid = {
            let mut slot = self.last_failed.lock().unwrap();
            match slot.as_ref() {
                Some((failed_at, _)) if failed_at.elapsed() <= FAILED_RETRY_TTL => true,
                Some(_) => {
                    *slot = None;
                    false
                }
                None => false,
            }
        };
        if valid {
            self.retry_notify.notify_one();
        }
        valid
    }

    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        super::capture(ctx, pcm, self.local, |ctx, pcm, policy| {
            self.recognize(ctx, pcm, policy)
        })
    }
}

fn is_transient_asr_error(error: &ModelError) -> bool {
    matches!(
        error,
        ModelError::DeadlineExceeded
            | ModelError::Transport(_)
            | ModelError::Io { .. }
            | ModelError::Http {
                status: 429 | 500..=599,
                ..
            }
    )
}

impl Transcriber {
    fn recognize(
        &self,
        ctx: Ctx,
        pcm: Input<Pcm>,
        policy: Option<super::CapturePolicy>,
    ) -> Output<SpeechEvent> {
        let controlled = policy.is_some();
        let forwarding = policy.as_ref().and_then(|p| p.gate.clone());
        let free = self.local
            && self
                .billing
                .route()
                .is_none_or(|r| matches!(r.tariff, None | Some(crate::models::Tariff::FreeLocal)));
        let model_lower = self.model.to_ascii_lowercase();
        let adaptive_model = model_lower.contains("qwen3-asr")
            || model_lower.contains("sensevoice")
            || model_lower.contains("paraformer")
            || model_lower.contains("whisper");
        let chunks = segments(ctx.clone(), pcm, policy, free, free && adaptive_model);
        let mut chunks = if controlled {
            continuous(chunks)
        } else {
            chunks
        };
        let client = self.clone();
        output(ctx.clone(), move |events| async move {
            let gate = forwarding.as_ref();
            let request = |samples, preview: bool, epoch| {
                client
                    .transcribe(
                        &ctx,
                        samples,
                        preview.then_some(&events),
                        controlled,
                        move || open_epoch(gate) == Some(epoch),
                    )
                    .boxed()
            };
            // Dropping this single speculative future cancels its HTTP request.
            let mut hint: Option<(Arc<AtomicUsize>, usize)> = None;
            let mut active: Option<BoxFuture<'_, Result<String, ModelError>>> = None;
            let mut text: Option<String> = None;
            let mut prefix = String::new();
            let mut discard = false;
            let mut epoch = 0;
            let retry_notify = client.retry_notify.clone();
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = retry_notify.notified(), if controlled => {
                        let pending = {
                            let mut slot = client.last_failed.lock().unwrap();
                            slot.take().filter(|(at, _)| at.elapsed() <= FAILED_RETRY_TTL)
                        };
                        if let Some((failed_at, saved_pcm)) = pending {
                            let (_, screen_labels) = client.current_prompt();
                            match client
                                .transcribe(&ctx, saved_pcm.clone(), None, controlled, || true)
                                .await
                            {
                                Ok(done) => {
                                    let done = snap_asr_homophones(&clean_transcript(&done), &screen_labels);
                                    if !done.is_empty() {
                                        events.emit(SpeechEvent::Final(done)).await?;
                                    }
                                    events.emit(SpeechEvent::SpeechEnded).await?;
                                }
                                Err(err) if is_transient_asr_error(&err) => {
                                    *client.last_failed.lock().unwrap() = Some((failed_at, saved_pcm));
                                    events.emit(SpeechEvent::RetryReady).await?;
                                }
                                Err(_) => {}
                            }
                        }
                        continue;
                    }
                    chunk = chunks.next() => chunk,
                    result = async { active.as_mut().unwrap().await }, if active.is_some() => {
                        active = None;
                        // Retry a failed speculative upload only at commit.
                        if let Ok(done) = result {
                            let (_, screen_labels) = client.current_prompt();
                            let done = snap_asr_homophones(&clean_transcript(&done), &screen_labels);
                            if !done.is_empty() {
                                let mut hypothesis = preview(&prefix);
                                append_segment(&mut hypothesis, &done);
                                if let Some((h, voiced_count)) = hint.take() {
                                    h.store(pause_samples_for(&hypothesis, voiced_count), Ordering::Relaxed);
                                }
                                events.emit(SpeechEvent::Partial(preview(&hypothesis))).await?;
                                text = Some(done);
                            }
                        }
                        continue;
                    }
                };
                let Some((current, segment)) = chunk.transpose()? else {
                    return Ok(());
                };
                // The continuous segmenter can run ahead of HTTP and the Owner.
                if open_epoch(gate) != Some(current) {
                    continue;
                }
                if current != epoch {
                    epoch = current;
                    active = None;
                    text = None;
                    prefix.clear();
                    discard = false;
                }
                match segment {
                    Segment::Start => events.emit(SpeechEvent::SpeechStarted).await?,
                    Segment::Early(samples, current_hint, voiced_count) => {
                        hint = current_hint.map(|h| (h, voiced_count));
                        if !discard {
                            active = Some(request(samples, prefix.is_empty(), epoch));
                        }
                    }
                    Segment::Retract => {
                        active = None;
                        text = None;
                        events.emit(SpeechEvent::Partial(String::new())).await?;
                    }
                    Segment::Upload { samples, finish } => {
                        let (_, screen_labels) = client.current_prompt();
                        if let Some(done) = text.take() {
                            append_segment(&mut prefix, &done);
                        } else if !discard && !samples.is_empty() {
                            let saved_for_retry = controlled.then(|| samples.clone());
                            let show_preview = finish && prefix.is_empty();
                            let upload = active
                                .take()
                                .unwrap_or_else(|| request(samples, show_preview, epoch));
                            match upload.await {
                                Ok(done) => {
                                    let done = snap_asr_homophones(&clean_transcript(&done), &screen_labels);
                                    if !done.is_empty() {
                                        append_segment(&mut prefix, &done);
                                    }
                                }
                                Err(ModelError::Cancelled) if open_epoch(gate) != Some(epoch) => {
                                    continue;
                                }
                                Err(ref err) if controlled && is_transient_asr_error(err) => {
                                    tracing::warn!(
                                        "Speech upload transiently failed, buffering utterance for 60s retry"
                                    );
                                    if let Some(saved_pcm) = saved_for_retry {
                                        *client.last_failed.lock().unwrap() =
                                            Some((Instant::now(), saved_pcm));
                                        events.emit(SpeechEvent::RetryReady).await?;
                                    }
                                    prefix.clear();
                                    discard = true;
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        if finish {
                            if !discard {
                                *client.last_failed.lock().unwrap() = None;
                                events
                                    .emit(SpeechEvent::Final(std::mem::take(&mut prefix)))
                                    .await?;
                            }
                            discard = false;
                            events.emit(SpeechEvent::SpeechEnded).await?;
                        }
                    }
                }
            }
        })
    }
}

// The frozen reqwest feature set omits multipart. Each upload has a fresh
// boundary, model, optional language and stream fields, and a little-endian PCM WAV.
fn multipart(
    boundary: &str,
    model: &str,
    language: Option<&str>,
    prompt: Option<&str>,
    pcm: &[i16],
    stream: bool,
) -> Vec<u8> {
    let field =
        |name: &str| format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"");
    let mut bytes = format!("{}\r\n\r\n{model}\r\n", field("model")).into_bytes();
    if let Some(language) = language {
        bytes.extend(format!("{}\r\n\r\n{language}\r\n", field("language")).bytes());
    }
    if let Some(prompt) = prompt.filter(|p| !p.is_empty()) {
        bytes.extend(format!("{}\r\n\r\n{prompt}\r\n", field("prompt")).bytes());
    }
    if stream {
        bytes.extend(format!("{}\r\n\r\ntrue\r\n", field("stream")).bytes());
    }
    bytes.extend(
        format!(
            "{}; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
            field("file")
        )
        .bytes(),
    );

    let size = (pcm.len() * 2) as u32;
    bytes.extend(b"RIFF");
    bytes.extend((36 + size).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes()); // PCM
    bytes.extend(1_u16.to_le_bytes()); // mono
    bytes.extend((RATE as u32).to_le_bytes());
    bytes.extend((RATE as u32 * 2).to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(size.to_le_bytes());
    bytes.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    bytes.extend(format!("\r\n--{boundary}--\r\n").bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::stream_rejected;

    #[test]
    fn retry_only_recognized_http_statuses_with_or_without_details() {
        for status in ["HTTP 400", "HTTP 422", "HTTP 501"] {
            assert!(stream_rejected(status));
            assert!(stream_rejected(&format!("{status} (unsupported stream)")));
        }
        for other in [
            "HTTP 4000",
            "HTTP 401",
            "HTTP 503 (HTTP 422)",
            "HTTP request failed",
        ] {
            assert!(!stream_rejected(other));
        }
    }
}

#[test]
fn prop_sequence_pause_outlasts_simple_command() {
    for suffix in ["", "。", "！", "."] {
        for lead in ["先点击查询按钮", "先点击查询按钮，然后", "点击打开按钮然后"]
        {
            assert!(pause_samples(&format!("{lead}{suffix}")) > RATE * 3 / 5);
        }
        for full in [
            "点击查询按钮",
            "先点击查询按钮，然后点击返回按钮",
            "按两次左方向键",
        ] {
            assert_eq!(pause_samples(&format!("{full}{suffix}")), RATE * 2 / 5);
        }
        assert_eq!(pause_samples(&format!("请打开文件{suffix}")), RATE * 3 / 5);
        for fast in ["撤销", "复制", "向下滚", "打开微信", "打开Codex", "停下", "取消"] {
            assert_eq!(pause_samples(&format!("{fast}{suffix}")), RATE * 2 / 5, "{fast}");
        }
        for incomplete in ["帮我", "打开", "百度搜索", "输入"] {
            assert_eq!(pause_samples(&format!("{incomplete}{suffix}")), RATE, "{incomplete}");
        }
    }
}

#[test]
fn prop_transcript_cleaner_strips_tags_and_hallucinations_without_corrupting_commands() {
    assert_eq!(clean_transcript("<|zh|><|NEUTRAL|><asr_text>打开微信</asr_text>"), "打开微信");
    assert_eq!(clean_transcript("  打开 Codex [BLANK_AUDIO] "), "打开 Codex");
    assert_eq!(clean_transcript("点击第[1]个标签页"), "点击第[1]个标签页");
    assert_eq!(clean_transcript("输入 arr[0] = 42"), "输入 arr[0] = 42");
    for hall in [
        "[BLANK_AUDIO]",
        "（音乐）",
        "谢谢观看。",
        "Thank you for watching!",
        "字幕由社区提供",
        "<|zh|><|NOSPEECH|>",
    ] {
        assert_eq!(clean_transcript(hall), "", "{hall}");
    }
}

#[test]
fn prop_silence_trimmer_preserves_speech_and_margins() {
    let mut pcm = vec![0i16; BLOCK * 20];
    pcm.extend(vec![3000i16; BLOCK * 10]);
    pcm.extend(vec![0i16; BLOCK * 30]);
    let trimmed = trim_utterance_silence(&pcm, MIN_FLOOR);
    // 8 leading margin + 10 speech + 8 trailing margin = 26 blocks
    assert_eq!(trimmed.len(), BLOCK * 26);
    assert!(trimmed.iter().any(|&s| s == 3000));
    // Short buffers pass through unchanged.
    let short = vec![1000i16; BLOCK * 4];
    assert_eq!(trim_utterance_silence(&short, MIN_FLOOR), short);
}

#[test]
fn prop_asr_text_language_prefix_is_stripped() {
    assert_eq!(clean_transcript("language Chinese<asr_text>打开微信"), "打开微信");
    assert_eq!(clean_transcript("language English<asr_text>click save"), "click save");
    assert_eq!(clean_transcript("language None<asr_text>"), "");
    assert_eq!(clean_transcript("  <asr_text>撤销"), "撤销");
}

#[test]
fn prop_hotword_prompt_is_comma_separated_and_never_corrupts_dictation() {
    let (prompt, labels) = sanitize_hotword_prompt("微信\nCodex，发送\r\n微信,  保存文档");
    assert!(!prompt.contains('\n') && !prompt.contains('\r'));
    assert_eq!(prompt, "微信, Codex, 发送, 保存文档");
    assert_eq!(labels.len(), 4);
    assert_eq!(snap_asr_homophones("输入车校保村非书", &labels), "输入车校保村非书");
    assert_eq!(snap_asr_homophones("帮我输入打开微心", &labels), "帮我输入打开微心");
    assert_eq!(snap_asr_homophones("打开非书", &labels), "打开飞书");
    assert_eq!(snap_asr_homophones("打开 code x", &labels), "打开Codex");
    assert_eq!(snap_asr_homophones("车校", &labels), "撤销");
    let screen = vec!["重置".to_owned(), "发送".to_owned()];
    assert_eq!(snap_asr_homophones("点击终止", &screen), "点击重置");
    assert_eq!(snap_asr_homophones("点击发松按钮", &screen), "点击发送按钮");
    // Chinese EOU closure & long-speech adaptation
    assert_eq!(pause_samples_for("帮我把", 0), RATE);
    assert_eq!(pause_samples_for("打开微信（备注", 0), RATE);
    assert_eq!(pause_samples_for("我想查一下今天北京的天气情况", RATE * 4), RATE * 11 / 10);
}

#[test]
fn prop_voice_gate_rejected_speech_never_poisons_noise_floor() {
    let mut gate = VoiceGate::new();
    gate.spectral = super::vad::SpectralVad::enabled();
    let initial_floor = gate.floor;
    // High-energy broadband/hiss frame (rejected by SpectralVad) repeated 20 times.
    let mut seed = 0x9e37_79b9_u32;
    let hiss: Vec<i16> = (0..BLOCK)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            ((seed >> 16) as i16) / 6
        })
        .collect();
    let hiss_level = block_level(&hiss).0;
    assert!(hiss_level > MAX_FLOOR, "hiss must exceed MAX_FLOOR, got {hiss_level}");
    for _ in 0..20 {
        assert!(!gate.starts(&hiss, hiss_level));
    }
    assert_eq!(
        gate.floor, initial_floor,
        "rejected high-energy blocks must never raise VoiceGate.floor"
    );
    // Subsequent voiced speech must start immediately within two blocks.
    let vowel: Vec<i16> = (0..BLOCK)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let s = 0.6 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                + 0.4 * (2.0 * std::f32::consts::PI * 580.0 * t).sin();
            (s * 1_500.0) as i16
        })
        .collect();
    let vowel_level = block_level(&vowel).0;
    assert!(!gate.starts(&vowel, vowel_level));
    assert!(gate.starts(&vowel, vowel_level), "speech after rejected noise must trigger immediately");
}
