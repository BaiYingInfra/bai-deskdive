use super::*;
use futures::StreamExt;

#[tokio::test]
async fn delayed_capture_uses_sample_time_on_the_same_clock_as_playback_and_actions() {
    let audio = MockAudio::new();
    let session = audio.session().unwrap();
    let mut playback = session.subscribe_playback();
    let mut mic = audio.capture_timed_16k();
    tokio::time::sleep(Duration::from_millis(21)).await;
    let before = session.clock.now_ns();
    audio.push_capture(vec![42; 320]).unwrap();
    let after = session.clock.now_ns();
    audio.play_24k(vec![123; 480]).await.unwrap();
    let played = playback.try_recv().unwrap();
    let dispatch = Instant::now();
    let completed = Instant::now();
    let captured = mic.next().await.unwrap().unwrap();
    assert_eq!(captured.samples, [42; 320]);
    assert_eq!(captured.interval.sample_rate_hz, 16_000);
    assert_eq!(
        captured.interval.end_ns - captured.interval.start_ns,
        20_000_000
    );
    assert!((before..=after).contains(&captured.interval.end_ns));
    assert!(captured.interval.end_ns <= played.interval.start_ns);
    assert_eq!(played.interval.sample_rate_hz, 24_000);
    assert_eq!(
        played.interval.end_ns - played.interval.start_ns,
        20_000_000
    );
    assert!(played.interval.start_ns <= session.clock.at_ns(dispatch).unwrap());
    assert!(session.clock.at_ns(dispatch) <= session.clock.at_ns(completed));
    assert_eq!(played.precision, PlaybackPrecision::Unknown);
    assert_eq!(played.confirmed_interval(), None);
}

#[test]
fn only_confirmed_playback_is_exact_and_unknown_has_no_heard_prefix() {
    use crate::models::{OutputId, brain::history::EpochId};
    let key = PlaybackKey {
        epoch: EpochId(1),
        output_id: OutputId(2),
    };
    let mut cursor = PlaybackCursor::default();
    for precision in [
        PlaybackPrecision::Unknown,
        PlaybackPrecision::Estimated,
        PlaybackPrecision::Confirmed,
    ] {
        let interval = cursor.stamp(0, 1);
        let timing = PlaybackTiming {
            key: Some(key),
            precision,
            interval,
        };
        assert_eq!(
            timing.confirmed_interval(),
            (precision == PlaybackPrecision::Confirmed).then_some(interval)
        );
        let pos = PlaybackPosition {
            key,
            samples: 30,
            precision,
        };
        let heard = heard_prefix(key, 20, Some(pos));
        assert_eq!(heard.precision, precision);
        assert_eq!(
            heard.confirmed_samples(key),
            (precision == PlaybackPrecision::Confirmed).then_some(20)
        );
        assert_eq!(
            pos.confirmed_samples(PlaybackKey {
                output_id: OutputId(3),
                ..key
            }),
            None
        );
        assert_eq!(
            heard.samples,
            if precision == PlaybackPrecision::Unknown {
                0
            } else {
                20
            }
        );
    }
    assert_eq!(cursor.next_ns, 125_000);
    assert_eq!(heard_prefix(key, 0, None).confirmed_samples(key), None);
    let audio = MockAudio::new();
    for precision in [PlaybackPrecision::Confirmed, PlaybackPrecision::Unknown] {
        audio.set_playback_position(Some(PlaybackPosition {
            key,
            samples: 0,
            precision,
        }));
        assert_eq!(
            audio
                .snapshot_playback(key)
                .and_then(|pos| pos.confirmed_samples(key)),
            (precision == PlaybackPrecision::Confirmed).then_some(0)
        );
    }
    assert_eq!(audio.raw_playback_position(), None);
}

#[tokio::test]
async fn ducking_expires_without_dropping_samples() {
    let audio = MockAudio::new();
    audio.duck_playback();
    audio.play_24k(vec![400; 4]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(310)).await;
    audio.play_24k(vec![400; 4]).await.unwrap();
    assert_eq!(audio.playback(), [vec![100; 4], vec![400; 4]]);
    assert_eq!(audio.flush_count(), 0);
}

#[tokio::test]
async fn queue_loss_is_scoped_to_the_session_and_does_not_compress_sample_time() {
    let audio = MockAudio::new();
    let mut mic = audio.capture_timed_16k();
    for _ in 0..QUEUE_DEPTH {
        audio.push_capture(vec![0; 320]).unwrap();
    }
    for _ in 0..2 {
        assert!(audio.push_capture(vec![1; 320]).is_err());
    }
    let drops = audio.session().unwrap().drops();
    assert_eq!(
        drops.counters(),
        AudioDropCounters {
            capture: 2,
            forward: 0
        }
    );
    let mut end_ns = 0;
    for _ in 0..QUEUE_DEPTH {
        end_ns = mic.next().await.unwrap().unwrap().interval.end_ns;
    }
    audio.push_capture(vec![7; 320]).unwrap();
    let next = mic.next().await.unwrap().unwrap();
    assert!(next.interval.start_ns >= end_ns + 40_000_000);
    drop(mic);
    assert!(audio.push_capture(vec![1]).is_err());
    for _ in 0..3 {
        drops.record(AudioDropStage::Forward);
    }
    assert_eq!(
        drops.counters(),
        AudioDropCounters {
            capture: 2,
            forward: 3
        }
    );
    assert_eq!(
        MockAudio::new().session().unwrap().drops().counters(),
        AudioDropCounters::default()
    );
}

#[tokio::test]
async fn mock_precision_requires_an_explicit_device_position() {
    use crate::models::{OutputId, brain::history::EpochId};

    let audio = MockAudio::new();
    let key = PlaybackKey {
        epoch: EpochId(1),
        output_id: OutputId(2),
    };
    assert_eq!(audio.playback_precision(), PlaybackPrecision::Unknown);
    audio.play_keyed_24k(key, vec![0; 480]).await.unwrap();
    assert_eq!(audio.playback_precision(), PlaybackPrecision::Unknown);
    for precision in [PlaybackPrecision::Estimated, PlaybackPrecision::Confirmed] {
        audio.set_playback_position(Some(PlaybackPosition {
            key,
            samples: 160,
            precision,
        }));
        assert_eq!(audio.playback_precision(), precision);
    }
    audio.flush_playback().await.unwrap();
    assert_eq!(audio.playback_precision(), PlaybackPrecision::Unknown);
}

#[tokio::test]
async fn mock_retains_capture_during_barge_in_and_allows_replay() {
    let audio = MockAudio::new();
    let mut capture = audio.capture_16k();
    audio.push_capture(vec![123, -123]).unwrap();
    audio.play_24k(vec![]).await.unwrap();
    assert!(!audio.is_playing());
    audio.play_24k(vec![100, -100]).await.unwrap();
    audio.play_24k(vec![0]).await.unwrap();
    assert_eq!(audio.playback(), [vec![100, -100], vec![0]]);
    assert!(audio.is_playing());
    let stale = audio.play_24k(vec![10]);
    audio.flush_playback().await.unwrap();
    stale.await.unwrap();
    assert_eq!(audio.flush_count(), 1);
    assert!(!audio.is_playing());
    assert!(audio.playback().is_empty());
    assert_eq!(capture.next().await.unwrap().unwrap(), [123, -123]);
    audio.play_24k(vec![2]).await.unwrap();
    assert_eq!(audio.take_playback(), [vec![2]]);
    assert!(!audio.is_playing());
    drop(capture);
    assert!(audio.push_capture(vec![1]).is_err());
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{fs, os::unix::fs::symlink, path::PathBuf, time::Duration};

    use tempfile::TempDir;
    use tokio::time::timeout;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(2);

    fn program(dir: &TempDir, name: &str, script: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(path.with_extension("sh"), script).unwrap();
        // Concurrent forks can inherit a just-written executable's open file
        // descriptor, causing ETXTBSY. Only exec the immutable test fixture.
        let fixture = PathBuf::from(file!()).with_file_name("test_tool.sh");
        symlink(fixture.canonicalize().unwrap(), &path).unwrap();
        path
    }

    #[tokio::test]
    async fn capture_reassembles_split_s16le_samples_and_returns_partial_last_frame() {
        let dir = tempfile::tempdir().unwrap();
        let record = program(
            &dir,
            "recorder",
            r#"
            printf '%s' "$*" > arguments
            printf '\064'
            sleep 0.02
            printf '\022\000\200\377\177'
            head -c 634 /dev/zero
            printf '\377\377\001\000'
        "#,
        );
        let audio = LinuxAudio::with_programs(record, "/unused");
        let frames = timeout(LIMIT, audio.capture_16k().collect::<Vec<_>>())
            .await
            .unwrap();
        let frames: Vec<Pcm> = frames.into_iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("arguments")).unwrap(),
            "-f S16_LE -r 16000 -c 1 -t raw"
        );
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].len(), 320);
        assert_eq!(&frames[0][..3], &[0x1234, i16::MIN, i16::MAX]);
        assert!(frames[0][3..].iter().all(|&sample| sample == 0));
        assert_eq!(frames[1], [-1, 1]);
    }

    async fn wait_until(mut ready: impl FnMut() -> bool) {
        timeout(LIMIT, async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unpolled_capture_drops_two_packets_and_playback_reports_only_pipe_acceptance() {
        use crate::models::{OutputId, brain::history::EpochId};
        let dir = tempfile::tempdir().unwrap();
        let bytes = (QUEUE_DEPTH + 2) * 2 * CAPTURE_SAMPLES;
        let recorder = program(&dir, "recorder", &format!("head -c {bytes} /dev/zero"));
        let player = program(&dir, "player", "cat > /dev/null");
        let audio = LinuxAudio::with_programs(recorder, player);
        let session = audio.session().unwrap();
        let mic = audio.capture_timed_16k();
        wait_until(|| session.drops().counters().capture == 2).await;
        let mut events = session.subscribe_playback();
        let key = PlaybackKey {
            epoch: EpochId(3),
            output_id: OutputId(1),
        };
        audio.play_keyed_24k(key, vec![123; 480]).await.unwrap();
        let timing = timeout(LIMIT, events.recv()).await.unwrap().unwrap();
        assert_eq!(timing.key, Some(key));
        assert_eq!(timing.precision, PlaybackPrecision::Unknown);
        assert!(timing.confirmed_interval().is_none());
        assert!(audio.playback_position().is_none());
        let packets: Vec<_> = mic
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(packets.len(), QUEUE_DEPTH);
        assert!(
            packets
                .windows(2)
                .all(|pair| pair[0].interval.end_ns <= pair[1].interval.start_ns)
        );
        assert_eq!(
            session.drops().counters(),
            AudioDropCounters {
                capture: 2,
                forward: 0
            }
        );
        audio.flush_playback().await.unwrap();
    }

    #[tokio::test]
    async fn output_serializes_raw_frames_and_stays_active_until_device_drains() {
        let dir = tempfile::tempdir().unwrap();
        let player = program(
            &dir,
            "player",
            r#"
            printf '%s' "$*" > arguments
            cat > audio
            touch draining
            while ! test -e release; do sleep 0.01; done
        "#,
        );
        let audio = LinuxAudio::with_programs("/unused", player);
        assert!(!audio.is_playing());
        audio.play_24k(vec![0x1234, i16::MIN]).await.unwrap();
        assert!(audio.is_playing());
        audio.play_24k(vec![-1, i16::MAX]).await.unwrap();
        wait_until(|| dir.path().join("draining").exists()).await;
        assert!(audio.is_playing());
        fs::write(dir.path().join("release"), "").unwrap();
        wait_until(|| !audio.is_playing()).await;
        assert_eq!(
            fs::read_to_string(dir.path().join("arguments")).unwrap(),
            "-f S16_LE -r 24000 -c 1 -t raw"
        );
        assert_eq!(
            fs::read(dir.path().join("audio")).unwrap(),
            [0x34, 0x12, 0, 0x80, 0xff, 0xff, 0xff, 0x7f]
        );
    }

    async fn child_in_proc(dir: &TempDir) -> PathBuf {
        let path = dir.path().join("pid");
        wait_until(|| fs::read_to_string(&path).is_ok_and(|s| s.trim().parse::<u32>().is_ok()))
            .await;
        let pid = fs::read_to_string(path).unwrap();
        let process = PathBuf::from("/proc").join(pid.trim());
        assert!(process.exists());
        process
    }

    #[tokio::test]
    async fn flush_preempts_a_blocked_pipe_and_discards_even_backpressured_writers() {
        let dir = tempfile::tempdir().unwrap();
        let player = program(
            &dir,
            "player",
            r#"
            if ! test -e pid; then
                echo "$$" > pid
                exec sleep 30
            fi
            cat > after
        "#,
        );
        let audio = LinuxAudio::with_programs("/unused", player);
        audio.play_24k(vec![42; 1024 * 1024]).await.unwrap();
        let process = child_in_proc(&dir).await;
        let mut blocked = None;
        for _ in 0..128 {
            let mut send = audio.play_24k(vec![2, 3]);
            if futures::poll!(&mut send).is_pending() {
                blocked = Some(send);
                break;
            }
        }
        let blocked = blocked.expect("a non-consuming device must backpressure the producer");
        let unpolled = audio.play_24k(vec![4, 5]);
        timeout(LIMIT, audio.flush_playback())
            .await
            .unwrap()
            .unwrap();
        assert!(!audio.is_playing());
        assert!(!process.exists());
        timeout(LIMIT, blocked).await.unwrap().unwrap();
        unpolled.await.unwrap();
        assert!(!audio.is_playing());
        audio.play_24k(vec![0x1234]).await.unwrap();
        wait_until(|| !audio.is_playing()).await;
        assert_eq!(fs::read(dir.path().join("after")).unwrap(), [0x34, 0x12]);
    }

    #[tokio::test]
    async fn flush_preempts_device_drain_and_invalidates_a_waiting_new_burst() {
        let dir = tempfile::tempdir().unwrap();
        let player = program(
            &dir,
            "player",
            r#"
            cat > /dev/null
            echo "$$" > pid
            exec sleep 30
            "#,
        );
        let audio = LinuxAudio::with_programs("/unused", player);
        audio.play_24k(vec![1]).await.unwrap();
        let process = child_in_proc(&dir).await;
        let mut pending = audio.play_24k(vec![2]);
        assert!(futures::poll!(&mut pending).is_pending());
        timeout(LIMIT, async {
            tokio::try_join!(audio.flush_playback(), audio.flush_playback(), pending).unwrap();
        })
        .await
        .unwrap();
        assert!(!process.exists());
        assert!(!audio.is_playing());
    }

    #[tokio::test]
    async fn failed_playback_is_reported_after_the_child_exits() {
        let dir = tempfile::tempdir().unwrap();
        let player = program(&dir, "player", "cat > /dev/null\nexit 17");
        let audio = LinuxAudio::with_programs("/unused", player);
        audio.play_24k(vec![1]).await.unwrap();
        wait_until(|| !audio.is_playing()).await;
        assert!(matches!(
            audio.flush_playback().await,
            Err(AudioError::Playback(_))
        ));
        audio.flush_playback().await.unwrap();
    }

    #[tokio::test]
    async fn dropping_stream_or_backend_reaps_a_silent_child() {
        let dir = tempfile::tempdir().unwrap();
        let silent = program(
            &dir,
            "silent",
            r#"echo "$$" > pid
            exec sleep 30"#,
        );
        let audio = LinuxAudio::with_programs(&silent, &silent);
        let input = audio.capture_16k();
        let recorder = child_in_proc(&dir).await;
        drop(input);
        wait_until(|| !recorder.exists()).await;
        fs::remove_file(dir.path().join("pid")).unwrap();
        audio.play_24k(vec![123]).await.unwrap();
        let player = child_in_proc(&dir).await;
        drop(audio);
        wait_until(|| !player.exists()).await;
    }

    #[tokio::test]
    async fn dropping_a_full_capture_stream_reaps_the_recorder() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = program(&dir, "recorder", "echo $$ > pid\nexec cat /dev/zero");
        let audio = LinuxAudio::with_programs(recorder, "/unused");
        let input = audio.capture_16k();
        let recorder = child_in_proc(&dir).await;
        drop(input);
        wait_until(|| !recorder.exists()).await;
    }

    #[tokio::test]
    async fn stream_reports_truncation_or_child_failure_and_then_ends() {
        for script in [r#"printf '\001'"#, "exit 42"] {
            let dir = tempfile::tempdir().unwrap();
            let bad = program(&dir, "bad", script);
            let audio = LinuxAudio::with_programs(bad, "/unused");
            let frames = timeout(LIMIT, audio.capture_16k().collect::<Vec<_>>())
                .await
                .unwrap();
            assert!(matches!(frames.as_slice(), [Err(AudioError::Capture(_))]));
        }
    }

    #[tokio::test]
    async fn missing_programs_report_unavailable_and_no_pending_audio() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let audio = LinuxAudio::with_programs(&missing, &missing);
        assert!(matches!(
            audio.play_24k(vec![1]).await,
            Err(AudioError::Unavailable(_))
        ));
        assert!(!audio.is_playing());
        assert!(matches!(
            audio.capture_16k().next().await,
            Some(Err(AudioError::Unavailable(_)))
        ));
    }
}

#[test]
fn native_capture_averages_48k_and_preserves_fractional_phase_across_44100hz_buffers() {
    let mut rate = super::rate::Converter::new(48_000, 16_000);
    let mut samples = vec![];
    for value in [0.0, 0.75, 0.75, -1.0, -0.5, 0.0] {
        rate.push(value, |s| samples.push(s));
    }
    assert_eq!(samples, [0.5, -0.5]);
    let mut rate = super::rate::Converter::new(44_100, 16_000);
    samples.clear();
    for _ in 0..100 {
        for _ in 0..441 {
            rate.push(0.25, |s| samples.push(s));
        }
    }
    assert_eq!(samples, vec![0.25; 16_000]);
}

#[test]
fn native_playback_maps_each_24k_sample_to_two_48k_frames() {
    let mut rate = super::rate::Converter::new(24_000, 48_000);
    let mut samples = vec![];
    for value in [-1.0, 0.0, 0.75] {
        rate.push(value, |s| samples.push(s));
    }
    assert_eq!(samples, [-1.0, -1.0, 0.0, 0.0, 0.75, 0.75]);
}
