use std::{
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Mutex,
    time::Duration,
};

use futures::{FutureExt, future::Shared};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    task::AbortHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::*;

pub struct LinuxAudio {
    arecord: PathBuf,
    aplay: PathBuf,
    pub(super) microphone: Option<String>,
    voice_state: Arc<Mutex<VoiceDeviceState>>,
    output: Mutex<Output>,
    session: Arc<AudioSession>,
}

#[derive(Default)]
struct Output {
    generation: u64,
    current: Option<Arc<Session>>,
}

type PlaybackPacket = (Option<PlaybackKey>, Pcm);

/// A contiguous burst of audio shares a single aplay process. Cancellation
/// never waits behind the data channel, even when the child's pipe is full.
struct Session {
    tx: mpsc::Sender<PlaybackPacket>,
    stop: CancellationToken,
    worker: AbortHandle,
    completion: Shared<BoxFuture<'static, Result<(), String>>>,
}

impl Default for LinuxAudio {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxAudio {
    pub fn new() -> Self {
        Self::with_programs("arecord", "aplay")
    }

    pub fn with_tap(tap: Option<Arc<AudioTap>>) -> Self {
        let mut audio = Self::new();
        audio.session = Arc::new(AudioSession {
            tap,
            ..Default::default()
        });
        audio
    }

    /// Supply executable paths without changing PATH or invoking a shell.
    pub fn with_programs(arecord: impl Into<PathBuf>, aplay: impl Into<PathBuf>) -> Self {
        Self {
            arecord: arecord.into(),
            aplay: aplay.into(),
            microphone: None,
            voice_state: Arc::default(),
            output: Mutex::default(),
            session: Arc::default(),
        }
    }

    fn enqueue(
        &self,
        key: Option<PlaybackKey>,
        mut pcm: Pcm,
    ) -> BoxFuture<'_, Result<(), AudioError>> {
        let generation = self.output.lock().unwrap().generation;
        Box::pin(async move {
            while !pcm.is_empty() {
                let session = {
                    let mut output = self.output.lock().unwrap();
                    if generation != output.generation {
                        return Ok(());
                    }
                    let Some(active) = &output.current else {
                        output.current = Some(Arc::new(Session::start(
                            &self.aplay,
                            (key, pcm),
                            self.session.clone(),
                        )?));
                        return Ok(());
                    };
                    active.clone()
                };
                if !session.stop.is_cancelled() {
                    match session.tx.send((key, pcm)).await {
                        Ok(()) => return Ok(()),
                        Err(error) => (_, pcm) = error.0,
                    }
                }
                // EOF was already sent. Wait for the device to drain before
                // opening a new process, unless a flush invalidated this frame.
                self.finish(session).await?;
            }
            Ok(())
        })
    }

    async fn finish(&self, session: Arc<Session>) -> Result<(), AudioError> {
        let result = session.completion.clone().await;
        let mut output = self.output.lock().unwrap();
        if output
            .current
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, &session))
        {
            // The last pipe write may have raced the cancellation request.
            if session.stop.is_cancelled() {
                self.session.echo.interrupted();
            }
            output.current = None;
        }
        result.map_err(AudioError::Playback)
    }
}

impl Drop for LinuxAudio {
    fn drop(&mut self) {
        if let Some(session) = &self.output.get_mut().unwrap().current {
            session.stop.cancel();
        }
    }
}

impl AudioBackend for LinuxAudio {
    fn playback_precision(&self) -> PlaybackPrecision {
        // aplay exposes pipe writes and process lifetime, but no keyed cursor.
        PlaybackPrecision::Unknown
    }

    fn session(&self) -> Option<&AudioSession> {
        Some(&self.session)
    }

    fn active_devices(&self) -> (Option<String>, Option<String>) {
        let output = std::env::var("PULSE_SINK")
            .ok()
            .filter(|sink| !sink.trim().is_empty());
        (self.microphone.clone(), output)
    }

    fn capture_timed_16k(&self) -> CaptureStream {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        tokio::spawn(capture(
            self.arecord.clone(),
            self.microphone.clone(),
            tx,
            self.session.clone(),
            self.voice_state.clone(),
        ));
        self.session.capture_stream(rx)
    }

    fn voice_device_state(&self) -> VoiceDeviceState {
        self.voice_state.lock().unwrap().clone()
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(None, pcm)
    }

    fn play_keyed_24k(&self, key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(Some(key), pcm)
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            let session = {
                let mut output = self.output.lock().unwrap();
                output.generation += 1;
                let Some(active) = &output.current else {
                    self.session.echo.interrupted();
                    return Ok(());
                };
                active.stop.cancel();
                active.clone()
            };
            self.finish(session).await
        })
    }

    fn is_playing(&self) -> bool {
        self.output
            .lock()
            .unwrap()
            .current
            .as_ref()
            .is_some_and(|s| !s.worker.is_finished())
    }
}

fn command(program: &Path, rate: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(["-f", "S16_LE", "-r", rate, "-c", "1", "-t", "raw"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn unavailable(program: &Path, error: io::Error) -> AudioError {
    AudioError::Unavailable(format!("{}: {error}", program.display()))
}

fn check_exit(status: ExitStatus) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(status.to_string()))
    }
}

pub(super) async fn list_microphones() -> Result<Vec<Microphone>, AudioError> {
    let program = Path::new("arecord");
    let output = Command::new(program)
        .arg("-L")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|err| unavailable(program, err))?;
    check_exit(output.status).map_err(|err| unavailable(program, err))?;
    let listing = std::str::from_utf8(&output.stdout)
        .map_err(|err| AudioError::Unavailable(format!("arecord -L: {err}")))?;
    // ALSA prints each PCM ID on its own line, followed by indented descriptions.
    let mut lines = listing.lines().peekable();
    let mut devices = Vec::new();
    while let Some(id) = lines.next() {
        if id.is_empty() || id.starts_with(char::is_whitespace) {
            continue;
        }
        let name = lines
            .peek()
            .filter(|line| line.starts_with(char::is_whitespace))
            .map_or(id, |line| line.trim());
        devices.push(Microphone {
            id: id.into(),
            name: name.into(),
        });
    }
    Ok(devices)
}

pub(super) async fn capture(
    program: PathBuf,
    device: Option<String>,
    tx: CaptureTx,
    session: Arc<AudioSession>,
    state: Arc<Mutex<VoiceDeviceState>>,
) {
    let mut cmd = command(&program, "16000");
    if let Some(id) = device.as_deref() {
        cmd.args(["-D", id]);
    }
    let error = match cmd.stdout(Stdio::piped()).spawn() {
        Err(err) => unavailable(&program, err),
        Ok(mut child) => {
            // Dropping a capture stream must also interrupt a read from a silent device.
            let result = tokio::select! {
                biased;
                _ = tx.closed() => Ok(()),
                result = read_frames(&mut child, &tx, &session, &state) => result,
            };
            if child.id().is_some() {
                let _ = child.kill().await;
            }
            let Err(err) = result else { return };
            AudioError::Capture(err.to_string())
        }
    };
    if !tx.is_closed() {
        *state.lock().unwrap() = VoiceDeviceState::Degraded {
            reason: error.to_string(),
        };
        let _ = tx.send(Err(error)).await;
    }
}

async fn read_frames(
    child: &mut Child,
    tx: &CaptureTx,
    session: &AudioSession,
    state: &Mutex<VoiceDeviceState>,
) -> io::Result<()> {
    let mut stdout = child.stdout.take().unwrap();
    let mut frame = [0; CAPTURE_SAMPLES * 2];
    let mut filled = 0;
    let mut cursor = MicCursor::default();
    let mut conditioner = MicConditioner::from_env();
    let mut first = true;
    let mut deadline = Instant::now() + PACKET_TIMEOUT;
    loop {
        // Only a complete packet proves liveness, including a packet of zeros.
        let expired = |_| io::Error::new(io::ErrorKind::TimedOut, packet_timeout(first));
        let read = timeout_at(deadline, stdout.read(&mut frame[filled..]))
            .await
            .map_err(expired)??;
        filled += read;
        if filled == frame.len() || read == 0 {
            if first && filled == frame.len() {
                *state.lock().unwrap() = VoiceDeviceState::Healthy;
            }
            if filled >= 2 {
                let mut samples: Pcm = frame[..filled]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|bytes| i16::from_le_bytes(*bytes))
                    .collect();
                if let Some(cond) = &mut conditioner {
                    cond.process(&mut samples);
                }
                let interval = cursor.ending_at(session.clock.now_ns(), samples.len());
                // Let an active consumer drain kernel pipe bursts before dropping.
                for _ in 0..4 {
                    if tx.capacity() > 0 || tx.is_closed() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                if let Err(mpsc::error::TrySendError::Closed(_)) =
                    session.try_capture(tx, interval, samples)
                {
                    return Ok(());
                }
            }
            if read == 0 {
                if !filled.is_multiple_of(2) {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return check_exit(
                    timeout_at(deadline, child.wait())
                        .await
                        .map_err(expired)??,
                );
            }
            filled = 0;
            first = false;
            deadline = Instant::now() + PACKET_TIMEOUT;
        }
    }
}

impl Session {
    fn start(
        program: &Path,
        first: PlaybackPacket,
        session: Arc<AudioSession>,
    ) -> Result<Self, AudioError> {
        let mut child = command(program, "24000")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| unavailable(program, err))?;
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => child.kill().await,
                result = write_frames(&mut child, first, rx, &session) => {
                    if result.is_err() && child.id().is_some() {
                        let _ = child.kill().await;
                    }
                    result
                }
            }
        });
        let worker = task.abort_handle();
        let completion = async move {
            task.await
                .map_err(|err| err.to_string())?
                .map_err(|err| err.to_string())
        }
        .boxed()
        .shared();
        Ok(Self {
            tx,
            stop,
            worker,
            completion,
        })
    }
}

async fn write_frames(
    child: &mut Child,
    mut frame: PlaybackPacket,
    mut rx: mpsc::Receiver<PlaybackPacket>,
    session: &AudioSession,
) -> io::Result<()> {
    // Allow two 20 ms packet intervals before signalling EOF to aplay.
    const IDLE: Duration = Duration::from_millis(40);
    // Keep the pipe in Child until a normal EOF. Cancelling this future must
    // signal the player before closing its pipe can trigger a device drain.
    let stdin = child.stdin.as_mut().unwrap();
    let mut buffer = [0; 4096];
    let mut cursor = PlaybackCursor::default();
    loop {
        let (key, mut pcm) = frame;
        for samples in pcm.chunks_mut(buffer.len() / 2) {
            if session.ducked() {
                samples.iter_mut().for_each(|s| *s /= 4);
            }
            for (sample, bytes) in samples.iter().zip(buffer.as_chunks_mut::<2>().0.iter_mut()) {
                *bytes = sample.to_le_bytes();
            }
            stdin.write_all(&buffer[..samples.len() * 2]).await?;
            let interval = cursor.stamp(session.clock.now_ns(), samples.len());
            session.echo.speaker(samples);
            // Pipe acceptance provides no device cursor.
            session.playback(key, interval, PlaybackPrecision::Unknown, samples);
        }
        frame = match timeout(IDLE, rx.recv()).await {
            Ok(Some(next)) => next,
            Ok(None) => break,
            Err(_) => {
                // A sender may have committed a packet between timeout and close.
                rx.close();
                let Some(next) = rx.recv().await else { break };
                next
            }
        };
    }
    drop(child.stdin.take());
    check_exit(child.wait().await?)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use futures::StreamExt;

    use super::*;

    #[tokio::test]
    async fn capture_health_tracks_failures_stalls_and_complete_packet_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = dir.path().join("record");
        let script = recorder.with_extension("sh");
        let audio = LinuxAudio::with_programs(&recorder, "/unused");
        let missing = audio.capture_16k().next().await.unwrap().unwrap_err();
        assert!(matches!(missing, AudioError::Unavailable(_)));
        let degraded = VoiceDeviceState::Degraded {
            reason: missing.to_string(),
        };
        assert_eq!(audio.voice_device_state(), degraded);

        let fixture = Path::new(file!()).with_file_name("test_tool.sh");
        symlink(fixture.canonicalize().unwrap(), &recorder).unwrap();
        fs::write(&script, "head -c 638 /dev/zero").unwrap();
        let mut partial = audio.capture_16k();
        assert_eq!(partial.next().await.unwrap().unwrap().len(), 319);
        assert!(partial.next().await.is_none());
        assert_eq!(audio.voice_device_state(), degraded);

        fs::write(&script, "head -c 640 /dev/zero\nexec sleep 30").unwrap();
        let mut capture = audio.capture_16k();
        assert_eq!(capture.next().await.unwrap().unwrap(), [0; CAPTURE_SAMPLES]);
        assert_eq!(audio.voice_device_state(), VoiceDeviceState::Healthy);
        tokio::time::pause();
        tokio::time::advance(PACKET_TIMEOUT).await;
        tokio::time::resume();
        let stalled = capture.next().await.unwrap().unwrap_err();
        assert!(matches!(&stalled, AudioError::Capture(reason) if reason.contains("stalled")));
        assert_eq!(
            audio.voice_device_state(),
            VoiceDeviceState::Degraded {
                reason: stalled.to_string(),
            }
        );
        fs::write(script, "head -c 640 /dev/zero").unwrap();
        assert_eq!(
            audio.capture_16k().next().await.unwrap().unwrap(),
            [0; CAPTURE_SAMPLES]
        );
        assert_eq!(audio.voice_device_state(), VoiceDeviceState::Healthy);
    }

    #[tokio::test]
    async fn failed_pipe_writes_do_not_reach_the_recorder() {
        let tap = AudioTap::new();
        let frames = tap.subscribe(1);
        let mut child = Command::new("true").stdin(Stdio::piped()).spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        child.wait().await.unwrap();
        // A sibling test between fork() and exec() can briefly keep the
        // O_CLOEXEC read end alive; wait until the kernel reports EPIPE before
        // calling write_frames().
        let mut broken = false;
        for _ in 0..50 {
            match pipe.write_all(&[0]).await {
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                    broken = true;
                    break;
                }
                Ok(()) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(err) => panic!("unexpected probe error: {err}"),
            }
        }
        assert!(broken, "pipe read end did not close after child exit");
        child.stdin = Some(pipe);
        let (_, rx) = mpsc::channel(1);
        let session = AudioSession {
            tap: Some(tap),
            ..Default::default()
        };
        let mut timing = session.subscribe_playback();
        let error = write_frames(&mut child, (None, vec![123; 480]), rx, &session)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(frames.try_recv().is_err());
        assert!(timing.try_recv().is_err());
    }

    #[tokio::test]
    async fn recording_observes_normalized_input_and_accepted_playback_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let program = |name: &str, script: &str| {
            let path = dir.path().join(name);
            fs::write(path.with_extension("sh"), script).unwrap();
            let fixture = Path::new(file!()).with_file_name("test_tool.sh");
            symlink(fixture.canonicalize().unwrap(), &path).unwrap();
            path
        };
        let tap = AudioTap::new();
        let frames = tap.subscribe(4);
        let mut audio = LinuxAudio::with_tap(Some(tap));
        assert_eq!(audio.playback_precision(), PlaybackPrecision::Unknown);
        audio.arecord = program(
            "record",
            r"head -c 640 /dev/zero; printf '\064\022\000\200'",
        );
        audio.aplay = program("play", "cat > accepted");

        let mut input = audio.capture_timed_16k();
        let packet = input.next().await.unwrap().unwrap();
        let partial = input.next().await.unwrap().unwrap();
        assert_eq!(packet.samples, [0; 320]);
        assert_eq!(partial.samples, [0x1234, i16::MIN]);
        assert_eq!(partial.interval.end_ns - partial.interval.start_ns, 125_000);
        assert!(input.next().await.is_none());
        let mic = frames.try_recv().unwrap();
        let tail = frames.try_recv().unwrap();
        let clock = audio.session.clock;
        assert_eq!(
            mic.timestamp_ns,
            clock.recording_ns(packet.interval.start_ns)
        );
        assert_eq!(
            tail.timestamp_ns,
            clock.recording_ns(partial.interval.start_ns)
        );
        assert_eq!(mic.source, TapSource::Mic16k);
        assert_eq!(mic.samples, [0; 320]);
        assert_eq!(tail.samples, [0x1234, i16::MIN]);
        assert!(tail.timestamp_ns >= mic.timestamp_ns + 20_000_000);

        let mut timing = audio.session.subscribe_playback();
        audio.play_24k(vec![123; 480]).await.unwrap();
        audio.play_24k(vec![-234; 480]).await.unwrap();
        assert_eq!(audio.playback_precision(), PlaybackPrecision::Unknown);
        assert!(audio.playback_position().is_none());
        timeout(Duration::from_secs(2), async {
            while audio.is_playing() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        audio.flush_playback().await.unwrap();
        assert!(audio.playback_position().is_none());
        let first = frames.try_recv().unwrap();
        let second = frames.try_recv().unwrap();
        assert_eq!(
            first.timestamp_ns,
            clock.recording_ns(timing.try_recv().unwrap().interval.start_ns)
        );
        assert_eq!(first.source, TapSource::Playback24k);
        assert_eq!(first.samples, [123; 480]);
        assert_eq!(second.samples, [-234; 480]);
        assert!(second.timestamp_ns >= first.timestamp_ns + 20_000_000);
        assert_eq!(
            fs::metadata(dir.path().join("accepted")).unwrap().len(),
            1_920
        );
    }
}
