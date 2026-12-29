use std::sync::Mutex;

use super::*;

/// Deterministic, device-free audio. One capture stream is active at a time.
#[derive(Default)]
pub struct MockAudio {
    session: AudioSession,
    capture: Mutex<Option<(CaptureTx, MicCursor)>>,
    output: Mutex<Output>,
}

#[derive(Default)]
struct Output {
    cursor: PlaybackCursor,
    pending: Vec<Pcm>,
    key: Option<PlaybackKey>,
    position: Option<PlaybackPosition>,
    interrupted: Option<PlaybackPosition>,
    flushes: usize,
}

impl MockAudio {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inject a microphone frame into the open capture stream.
    pub fn push_capture(&self, pcm: Pcm) -> Result<(), AudioError> {
        let mut capture = self.capture.lock().unwrap();
        let (tx, cursor) = capture
            .as_mut()
            .ok_or_else(|| AudioError::Capture(std::io::ErrorKind::NotConnected.to_string()))?;
        let interval = cursor.ending_at(self.session.clock.now_ns(), pcm.len());
        self.session
            .try_capture(tx, interval, pcm)
            .map_err(|error| AudioError::Capture(error.to_string()))
    }

    pub fn set_playback_position(&self, position: Option<PlaybackPosition>) {
        self.output.lock().unwrap().position = position;
    }
    pub fn playback_key(&self) -> Option<PlaybackKey> {
        self.output.lock().unwrap().key
    }
    pub fn heard_prefix(&self) -> Option<PlaybackPosition> {
        self.output.lock().unwrap().interrupted
    }

    pub fn playback(&self) -> Vec<Pcm> {
        self.output.lock().unwrap().pending.clone()
    }

    /// Simulate the device finishing every pending frame.
    pub fn take_playback(&self) -> Vec<Pcm> {
        let mut output = self.output.lock().unwrap();
        output.cursor = PlaybackCursor::default();
        self.session.echo.interrupted();
        std::mem::take(&mut output.pending)
    }

    fn enqueue(
        &self,
        key: Option<PlaybackKey>,
        mut pcm: Pcm,
    ) -> BoxFuture<'_, Result<(), AudioError>> {
        let generation = self.flush_count();
        Box::pin(async move {
            let mut output = self.output.lock().unwrap();
            if !pcm.is_empty() && generation == output.flushes {
                let interval = output.cursor.stamp(self.session.clock.now_ns(), pcm.len());
                let precision = output
                    .position
                    .filter(|p| Some(p.key) == key)
                    .map_or(PlaybackPrecision::Unknown, |p| p.precision);
                if self.session.ducked() {
                    pcm.iter_mut().for_each(|s| *s /= 4);
                }
                self.session.echo.speaker(&pcm);
                self.session.playback(key, interval, precision, &pcm);
                output.key = key;
                output.pending.push(pcm);
            }
            Ok(())
        })
    }

    pub fn flush_count(&self) -> usize {
        self.output.lock().unwrap().flushes
    }
}

impl AudioBackend for MockAudio {
    fn session(&self) -> Option<&AudioSession> {
        Some(&self.session)
    }

    fn capture_timed_16k(&self) -> CaptureStream {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        *self.capture.lock().unwrap() = Some((tx, MicCursor::default()));
        self.session.capture_stream(rx)
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(None, pcm)
    }

    fn play_keyed_24k(&self, key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(Some(key), pcm)
    }

    fn playback_position(&self) -> Option<PlaybackPosition> {
        self.output.lock().unwrap().position
    }
    fn playback_precision(&self) -> PlaybackPrecision {
        self.playback_position()
            .map_or(PlaybackPrecision::Unknown, |p| p.precision)
    }
    fn interrupted(&self, prefix: PlaybackPosition) {
        self.output.lock().unwrap().interrupted = Some(prefix);
    }
    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            let mut output = self.output.lock().unwrap();
            self.session.echo.interrupted();
            output.pending.clear();
            output.cursor = PlaybackCursor::default();
            output.position = None;
            output.key = None;
            output.flushes += 1;
            Ok(())
        })
    }

    fn is_playing(&self) -> bool {
        !self.output.lock().unwrap().pending.is_empty()
    }
}
