//! Local acoustic stop cue: three short, loud claps separated by quiet.
//! Verbal commands still use the recognizer. This detector can only signal stop.

use super::{
    Input, ModelError, Output, Pcm, SpeechEvent, VoiceGateHint, VoiceGateState, openai::MAX_SAMPLES,
};
use crate::{
    audio::AudioDrops,
    config::AudioTopologyConfig,
    models::{AudioDropStage, LocalDecider, brain::echo::EchoGate},
};
use futures::{StreamExt, stream};
use std::{
    cell::OnceCell,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

fn separator(c: char) -> bool {
    c.is_whitespace() || ",.!?:;-，。！？、：；…—–".contains(c)
}

/// Return the longest valid prefix and the command as slices of the original transcript.
pub fn strip_wake_word<'a>(
    transcript: &'a str,
    wake_words: &[String],
) -> Option<(&'a str, &'a str)> {
    let text = transcript.trim_start_matches(separator);
    wake_words
        .iter()
        .filter_map(|word| {
            let mut word = word.trim_matches(separator);
            if word.is_empty() {
                return None;
            }
            let mut ascii = true;
            let mut rest = text;
            while let Some(c) = word.chars().next() {
                if separator(c) {
                    if !rest.starts_with(separator) {
                        return None;
                    }
                    word = word.trim_start_matches(separator);
                    rest = rest.trim_start_matches(separator);
                } else {
                    let actual = rest.chars().next()?;
                    if !actual.to_lowercase().eq(c.to_lowercase()) {
                        return None;
                    }
                    ascii &= c.is_ascii();
                    word = &word[c.len_utf8()..];
                    rest = &rest[actual.len_utf8()..];
                }
            }
            if ascii && !rest.is_empty() && !rest.starts_with(separator) {
                return None;
            }
            Some((
                &text[..text.len() - rest.len()],
                rest.trim_start_matches(separator),
            ))
        })
        .max_by_key(|(prefix, _)| prefix.len())
}

impl LocalDecider {
    /// Share the speech prefix rule with callers that need the original command.
    pub fn strip_wake_word<'a>(
        transcript: &'a str,
        wake_words: &[String],
    ) -> Option<(&'a str, &'a str)> {
        strip_wake_word(transcript, wake_words)
    }
}

/// The playback device supplies levels and timing, never recorded samples.
#[derive(Clone, Default)]
pub(crate) struct PlaybackEcho {
    gate: Arc<Mutex<EchoGate>>,
    pub(crate) drops: Arc<AudioDrops>,
}

tokio::task_local! {
    static CAPTURE_ECHO: OnceCell<PlaybackEcho>;
}

impl PlaybackEcho {
    pub(crate) fn set_topology(
        &self,
        config: &AudioTopologyConfig,
        active_input: Option<&str>,
        active_output: Option<&str>,
    ) {
        self.gate
            .lock()
            .unwrap()
            .set_topology(config, active_input, active_output);
    }

    pub(crate) fn verified_isolation(&self) -> bool {
        self.gate.lock().unwrap().verified_isolation()
    }

    pub(crate) fn suppressed_count(&self) -> u64 {
        self.gate.lock().unwrap().suppressed_count()
    }

    /// Bind the reference when this microphone stream is first polled by
    /// its monitor. Diagnostic capture and other sessions remain independent.
    pub(crate) fn capture<T: Send + 'static>(&self, input: Input<T>) -> Input<T> {
        let echo = self.clone();
        stream::once(async move {
            let _ = CAPTURE_ECHO.try_with(|slot| slot.set(echo));
            input
        })
        .flatten()
        .boxed()
    }

    pub(in crate::models) fn microphone(&self, pcm: &[i16]) -> bool {
        self.gate.lock().unwrap().microphone(pcm)
    }

    pub(in crate::models) fn allows_activity(&self) -> bool {
        self.gate.lock().unwrap().allows_activity()
    }

    pub(crate) fn speaker(&self, pcm: &[i16]) {
        self.gate.lock().unwrap().speaker(pcm);
    }

    pub(crate) fn interrupted(&self) {
        self.gate.lock().unwrap().interrupted();
    }
}

#[derive(Default)]
pub(in crate::models) struct Gate {
    hint: VoiceGateHint,
    epoch: u64,
}

impl Gate {
    pub(super) fn update(&mut self, hint: VoiceGateHint) {
        let now = Instant::now();
        if hint.state(now) != VoiceGateState::Open {
            self.hint = VoiceGateHint::default();
            return;
        }
        // A renewal may keep queued samples only across uninterrupted opens.
        if self.hint.state(now) != VoiceGateState::Open {
            self.epoch += 1;
        }
        self.hint = hint;
    }
}

pub(super) fn open_epoch(gate: Option<&watch::Receiver<Gate>>) -> Option<u64> {
    let Some(rx) = gate else { return Some(0) };
    rx.has_changed().ok()?; // A replaced or dropped sender revokes the stream.
    let gate = rx.borrow();
    (gate.hint.state(Instant::now()) == VoiceGateState::Open).then_some(gate.epoch)
}

#[derive(Default)]
pub(in crate::models) struct Detector {
    samples: usize,
    energy: u64,
    loud: usize,
    quiet: usize,
    claps: u8,
}

impl Detector {
    pub(in crate::models) fn push(&mut self, pcm: &[i16]) -> bool {
        let mut stop = false;
        for &sample in pcm {
            self.energy += i64::from(sample).pow(2) as u64;
            self.samples += 1;
            if self.samples == 160 {
                // 10 ms windows independent of microphone packet boundaries.
                let power = self.energy / 160;
                self.samples = 0;
                self.energy = 0;
                if power >= 6000 * 6000 {
                    if self.loud == 0 && !(8..=45).contains(&self.quiet) {
                        self.claps = 0;
                    }
                    self.quiet = 0;
                    self.loud += 1;
                } else if power <= 500 * 500 {
                    self.quiet += 1;
                    if self.quiet == 1 {
                        if (1..=6).contains(&self.loud) {
                            self.claps += 1;
                            if self.claps == 3 {
                                stop = true;
                                self.claps = 0;
                            }
                        } else {
                            self.claps = 0;
                        }
                        self.loud = 0;
                    }
                } else {
                    self.loud = 0;
                    self.claps = 0;
                    self.quiet = 0;
                }
            }
        }
        stop
    }
}

/// Keep reading raw capture while the recognizer waits for a response.
/// A full audio queue must never splice unrelated speech into a command.
pub(in crate::models) fn monitor(
    mut pcm: Input<Pcm>,
    gate: Option<watch::Receiver<Gate>>,
    open: impl FnOnce(Input<Pcm>) -> Output<SpeechEvent>,
) -> Output<SpeechEvent> {
    let (audio, mut frames) = mpsc::channel::<(u64, Pcm)>(1);
    let (urgent, mut cues) = mpsc::channel(1);
    let (overflow, mut failures) = mpsc::channel(1);
    let stop = crate::models::SPEECH_STOP
        .try_with(Clone::clone)
        .unwrap_or(urgent);
    // The recognizer can be stalled through an entire close and reopen.
    let forwarding = gate.clone();
    let mut events = open(
        stream::poll_fn(move |cx| frames.poll_recv(cx))
            .filter_map(move |(epoch, pcm)| {
                std::future::ready((open_epoch(forwarding.as_ref()) == Some(epoch)).then_some(pcm))
            })
            .boxed(),
    );
    tokio::spawn(CAPTURE_ECHO.scope(OnceCell::new(), async move {
        let mut detector = Detector::default();
        let mut pending = Vec::new();
        let mut lost = false;
        let mut epoch = 0;
        loop {
            tokio::select! {
                biased;
                _ = audio.closed() => return,
                Ok(permit) = audio.reserve(), if !pending.is_empty() => {
                    permit.send((epoch, std::mem::take(&mut pending)));
                }
                next = pcm.next() => {
                    let Some(frame) = next else {
                        if !pending.is_empty() { let _ = audio.send((epoch, pending)).await; }
                        return;
                    };
                    if detector.push(&frame) {
                        let _ = stop.try_send(Ok(SpeechEvent::EmergencyStop));
                        tokio::task::consume_budget().await;
                        continue;
                    }
                    if CAPTURE_ECHO.with(|slot| {
                        slot.get().is_some_and(|echo| !echo.microphone(&frame))
                    }) {
                        tokio::task::consume_budget().await;
                        continue;
                    }
                    // Never buffer closed audio, even while the consumer is blocked.
                    let Some(current) = open_epoch(gate.as_ref()) else {
                        pending.clear();
                        tokio::task::consume_budget().await;
                        continue;
                    };
                    if epoch != current {
                        pending.clear();
                        epoch = current;
                    }
                    // Coalesce bursts by sample count. Packet sizes vary by device.
                    if lost || pending.len() + frame.len() > MAX_SAMPLES {
                        // Never resume a partial recognition across a gap. Keep
                        // detecting Stop until the consumer handles the error.
                        CAPTURE_ECHO.with(|slot| {
                            if let Some(echo) = slot.get() {
                                echo.drops.record(AudioDropStage::Forward);
                            }
                        });
                        if !lost {
                            lost = true;
                            let _ = overflow.try_send(());
                        }
                    } else if pending.is_empty() {
                        pending = frame;
                    } else {
                        pending.extend(frame);
                    }
                    tokio::task::consume_budget().await;
                }
            }
        }
    }));
    stream::poll_fn(move |cx| {
        if let std::task::Poll::Ready(Some(cue)) = cues.poll_recv(cx) {
            return std::task::Poll::Ready(Some(cue));
        }
        if let std::task::Poll::Ready(Some(())) = failures.poll_recv(cx) {
            return std::task::Poll::Ready(Some(Err(ModelError::Unavailable(
                "Microphone queue full".into(),
            ))));
        }
        events.poll_next_unpin(cx)
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AudioDropCounters, SPEECH_STOP};
    use std::time::Duration;

    #[test]
    fn longest_wake_prefix_keeps_the_original_command_and_matches_either_order() {
        let mut words = vec!["".into(), "Hey".into(), "Hey Dive".into(), "！ ".into()];
        for _ in 0..2 {
            assert_eq!(
                strip_wake_word("  HEY   Dive，click Save!", &words),
                Some(("HEY   Dive", "click Save!"))
            );
            words.reverse();
        }
        assert_eq!(
            strip_wake_word("…HEY—Dive: Click, SAVE!  ", &["  hey，  DIVE！".into()]),
            Some(("HEY—Dive", "Click, SAVE!  "))
        );
        assert_eq!(
            strip_wake_word("click Save", &["  ".into(), "，".into()]),
            None
        );
    }

    #[test]
    fn ascii_requires_a_boundary_and_non_ascii_can_touch_the_command() {
        let words = ["Desk".into()];
        for text in ["Desktop click Save", "say Desk, click Save", "Desk点击保存"] {
            assert_eq!(strip_wake_word(text, &words), None);
        }
        assert_eq!(
            strip_wake_word("Desk: click Save", &words),
            Some(("Desk", "click Save"))
        );
        assert_eq!(strip_wake_word("Desk", &words), Some(("Desk", "")));
        assert_eq!(
            strip_wake_word("Desk: /help", &words),
            Some(("Desk", "/help"))
        );
        let words = ["小助手".into(), "привет".into()];
        assert_eq!(
            strip_wake_word("小助手点击保存", &words),
            Some(("小助手", "点击保存"))
        );
        assert_eq!(strip_wake_word("小助手！", &words), Some(("小助手", "")));
        assert_eq!(
            strip_wake_word("ПРИВЕТ, Открой", &words),
            Some(("ПРИВЕТ", "Открой"))
        );
    }

    fn stop_cue() -> Pcm {
        [vec![12000; 320], vec![0; 1920]].concat().repeat(3)
    }

    fn forward(pcm: Input<Pcm>) -> Output<SpeechEvent> {
        pcm.map(|frame| Ok(SpeechEvent::Audio(frame))).boxed()
    }

    #[tokio::test(start_paused = true)]
    async fn isolation_follows_the_active_pair_without_opening_the_forwarding_gate() {
        use crate::{
            audio::{AudioBackend, MockAudio},
            config::AudioTopologyProfile,
        };

        let audio = MockAudio::new();
        let session = audio.session().unwrap();
        let config = AudioTopologyConfig {
            profile: AudioTopologyProfile::Isolated,
            verified_input_id: Some("mic".into()),
            verified_output_id: Some("phones".into()),
        };
        session.set_topology(&config, Some("mic"), Some("phones"));
        audio.play_24k(vec![4000; 24000]).await.unwrap();
        let input = audio.capture_16k().map(Result::unwrap).boxed();
        let (gate, rx) = watch::channel(Gate::default());
        let mut events = monitor(input, Some(rx), forward);
        audio.push_capture(vec![111; 320]).unwrap();
        audio.push_capture(stop_cue()).unwrap();
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::EmergencyStop
        );
        gate.send_modify(|g| g.update(VoiceGateHint::received(true, Instant::now())));
        audio.push_capture(vec![222; 320]).unwrap();
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::Audio(vec![222; 320])
        );
        session.set_topology(&config, Some("mic"), Some("other"));
        assert!(!session.verified_isolation());
        audio.push_capture(vec![333; 320]).unwrap();
        audio.push_capture(vec![7000; 320]).unwrap();
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::Audio(vec![7000; 320])
        );
        assert_eq!(session.suppressed_count(), 1);
        assert_eq!(session.drops().counters(), AudioDropCounters::default());
    }

    #[tokio::test(start_paused = true)]
    async fn stop_precedes_suppression_and_forwarding() {
        let echo = PlaybackEcho::default();
        echo.speaker(&[12000; 24000]);
        let frames = echo.capture(stream::iter([vec![100; 320], stop_cue()]).boxed());
        let mut events = monitor(frames, None, forward);
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::EmergencyStop
        );
        assert!(events.next().await.is_none());
        assert_eq!(echo.suppressed_count(), 1);
        assert_eq!(echo.drops.counters(), AudioDropCounters::default());
    }

    #[tokio::test]
    async fn a_stalled_consumer_cannot_mask_stop_or_mix_up_drop_stages() {
        let echo = PlaybackEcho::default();
        let frames = echo.capture(
            stream::iter([
                vec![100; 320],
                vec![100; MAX_SAMPLES],
                vec![1; 320],
                vec![2; 320],
                vec![3; 320],
                stop_cue(),
            ])
            .boxed(),
        );
        let (signal, mut stops) = mpsc::channel(1);
        let mut events = SPEECH_STOP.sync_scope(signal, || monitor(frames, None, forward));
        let stop = tokio::time::timeout(Duration::from_secs(1), stops.recv())
            .await
            .unwrap();
        assert_eq!(stop.unwrap().unwrap(), SpeechEvent::EmergencyStop);
        assert_eq!(
            echo.drops.counters(),
            AudioDropCounters {
                capture: 0,
                forward: 3
            }
        );
        assert!(matches!(
            events.next().await,
            Some(Err(ModelError::Unavailable(_)))
        ));
    }
}
