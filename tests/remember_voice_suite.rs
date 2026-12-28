#![cfg(unix)]
#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    config::MemoryStore,
    control::{CommandOrigin, CommandOutcome, SessionState},
    models::{
        BrainEvent, BrainInput, ConnectionId,
        brain::history::{EpochId, EpochRotationReason},
    },
};
use std::{sync::Arc, time::Duration};
use support::{Harness, config};

mod playback {
    use super::*;
    use deskdive::{
        audio::{AudioBackend, MockAudio, PlaybackPosition},
        models::{
            ModelError, OutputId, Pcm, PlaybackKey, PlaybackPrecision, VoiceOutput,
            voice_output::stream_sentences,
        },
    };
    use futures::future::BoxFuture;

    const KEY: PlaybackKey = PlaybackKey {
        epoch: EpochId(2),
        output_id: OutputId(5),
    };

    struct Sentences;

    impl VoiceOutput for Sentences {
        fn stream_sentences(&self) -> bool {
            true
        }

        fn synthesize<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Pcm, ModelError>> {
            Box::pin(async move {
                Ok(match text {
                    "First." => vec![1; 480],
                    "第二句！" => vec![2; 960],
                    "Last" => vec![3; 240],
                    other => panic!("unexpected synthesis: {other}"),
                })
            })
        }
    }

    #[tokio::test]
    async fn incomplete_markup_waits_for_visible_text_in_a_new_response() {
        let audio = Arc::new(MockAudio::new());
        let voice: Arc<dyn VoiceOutput> = Arc::new(Sentences);
        let mut tool = stream_sentences(Some(voice.clone()), false, audio.clone(), KEY, false)
            .unwrap()
            .unwrap();
        tool.on_late_tool_delta().await.unwrap();
        tool.on_visible_text("First.");
        tool.finish("First.").await.unwrap();
        assert!(audio.playback().is_empty());

        let next = PlaybackKey {
            output_id: OutputId(6),
            ..KEY
        };
        let mut speech = stream_sentences(Some(voice), false, audio.clone(), next, false)
            .unwrap()
            .unwrap();
        speech.on_visible_text("**First.");
        tokio::task::yield_now().await;
        assert!(audio.playback().is_empty());
        speech.on_visible_text("**First.** [第二句！](https://example.");
        let final_text = "**First.** [第二句！](https://example.test/private)";
        speech.finish(final_text).await.unwrap();
        assert_eq!(audio.playback_key(), Some(next));
        assert_eq!(audio.playback(), [vec![1; 480], vec![2; 480], vec![2; 480]]);
    }

    #[tokio::test]
    async fn only_whole_confirmed_sentences_survive_an_interruption() {
        let audio = Arc::new(MockAudio::new());
        let mut speech =
            stream_sentences(Some(Arc::new(Sentences)), false, audio.clone(), KEY, false)
                .unwrap()
                .unwrap();
        let text = "First. 第二句！ Last";
        speech.on_visible_text(text);
        speech.finish(text).await.unwrap();
        assert_eq!(
            audio.playback(),
            [vec![1; 480], vec![2; 480], vec![2; 480], vec![3; 240]]
        );
        assert_eq!(audio.playback_key(), Some(KEY));
        for (key, precision, samples, expected, end) in [
            (KEY, PlaybackPrecision::Unknown, 1680, "", 0),
            (KEY, PlaybackPrecision::Estimated, 1680, "", 0),
            (
                PlaybackKey {
                    epoch: EpochId(1),
                    ..KEY
                },
                PlaybackPrecision::Confirmed,
                1680,
                "",
                0,
            ),
            (KEY, PlaybackPrecision::Confirmed, 479, "", 0),
            (KEY, PlaybackPrecision::Confirmed, 480, "First.", 480),
            (KEY, PlaybackPrecision::Confirmed, 1439, "First.", 480),
            (
                KEY,
                PlaybackPrecision::Confirmed,
                1440,
                "First. 第二句！",
                1440,
            ),
        ] {
            audio.set_playback_position(Some(PlaybackPosition {
                key,
                precision,
                samples,
            }));
            let heard = speech.confirmed_prefix();
            assert_eq!(heard.text, expected);
            assert_eq!(heard.position.samples, end);
        }
        let heard = speech.interrupt().await.unwrap();
        assert!(!audio.is_playing());
        assert_eq!(audio.heard_prefix(), Some(heard.position));
        assert_eq!(speech.confirmed_prefix().text, "First. 第二句！");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn aplay_is_interruptible_without_a_confirmed_cursor() {
        use deskdive::audio::LinuxAudio;
        use std::{fs, os::unix::fs::symlink, path::Path};

        let dir = tempfile::tempdir().unwrap();
        let player = dir.path().join("play");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/audio/test_tool.sh");
        symlink(fixture, &player).unwrap();
        fs::write(player.with_extension("sh"), "exec sleep 30").unwrap();
        let audio = Arc::new(LinuxAudio::with_programs("/unused", player));
        assert!(matches!(
            stream_sentences(Some(Arc::new(Sentences)), false, audio.clone(), KEY, true),
            Err(ModelError::Config(_))
        ));
        let mut speech =
            stream_sentences(Some(Arc::new(Sentences)), false, audio.clone(), KEY, false)
                .unwrap()
                .unwrap();
        speech.finish("First.").await.unwrap();
        assert!(audio.is_playing());
        let heard = tokio::time::timeout(Duration::from_secs(2), speech.interrupt())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(heard.position.precision, PlaybackPrecision::Unknown);
        assert_eq!(heard.position.samples, 0);
        assert!(heard.text.is_empty());
        assert!(!audio.is_playing());
        assert_eq!(audio.playback_position(), None);
    }
}

#[tokio::test]
async fn only_committed_local_memory_rotates_an_existing_epoch() {
    // Isolate the process-wide home directory without mutating the test runner.
    if std::env::var_os("DESKDIVE_MEMORY_TEST_HOME").is_none() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .env("HOME", root.path())
                .env("DESKDIVE_MEMORY_TEST_HOME", root.path())
                .arg("--exact")
                .arg("only_committed_local_memory_rotates_an_existing_epoch")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    assert_eq!(
        std::env::home_dir().unwrap().as_os_str(),
        std::env::var_os("DESKDIVE_MEMORY_TEST_HOME").unwrap()
    );
    let mut cfg = config();
    cfg.memory.enabled = true;
    let store = MemoryStore::new(
        std::env::home_dir().unwrap().join(".config/deskdive"),
        &cfg.memory.profile,
    )
    .unwrap();
    let io = Arc::new(Harness::default());
    let control = io.start_with_config(cfg.clone()).await;
    for origin in [
        CommandOrigin::ProvisionalSpeech,
        CommandOrigin::Model,
        CommandOrigin::Mcp,
    ] {
        assert!(
            control
                .command_with_origin(origin, "remember untrusted".into())
                .await
                .is_err()
        );
    }
    assert!(!store.path().exists());
    control.command("first turn".into()).await.unwrap();
    let events = io.brains.lock().unwrap()[0].1.clone();
    events
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: ConnectionId(4),
            prompt_epoch: EpochId(7),
        })
        .unwrap();
    events
        .unbounded_send(BrainEvent::TextDelta("ready".into()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while io.brain_inputs.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control
        .command("remember Keep  THIS.".into())
        .await
        .unwrap();
    assert_eq!(store.load().unwrap().text.trim(), "Keep  THIS.");
    let rotation = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(BrainInput::FlushEpoch {
                rotation,
                replacement,
            }) = io.brain_inputs.lock().unwrap().last()
            {
                assert_eq!(
                    replacement.memory.as_ref().unwrap().text.trim(),
                    "Keep  THIS."
                );
                break *rotation;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rotation.reason, EpochRotationReason::MemoryReloaded);
    assert_eq!(rotation.prompt_epoch, EpochId(7));
    events
        .unbounded_send(BrainEvent::UtteranceComplete)
        .unwrap();
    events
        .unbounded_send(BrainEvent::BarrierReady(rotation))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !io
            .brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|input| matches!(input,BrainInput::RotateEpoch(r) if *r==rotation))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        control
            .command_with_origin(CommandOrigin::CommittedSpeech, "remember next".into())
            .await
            .unwrap(),
        CommandOutcome::Completed
    );
    assert_eq!(store.load().unwrap().text.trim(), "Keep  THIS.\nnext");
    control.stop().await.unwrap();

    use deskdive::models::{ModelBundle, NoopDecider, SpeechEvent};
    cfg.voice_transcript = true;
    let recorder = support::Recorder::listening(false);
    let io = &recorder.io;
    let control = deskdive::control::start_control(
        cfg,
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder
        .recognition
        .push(Ok(SpeechEvent::Partial("remember stale".into())));
    tokio::time::timeout(Duration::from_secs(2), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(store.load().unwrap().text.trim(), "Keep  THIS.\nnext");
    recorder
        .recognition
        .push(Ok(SpeechEvent::Final("remember actual".into())));
    // Wait for the final transcript to clear the partial, then synchronize
    // with the Owner after the durable write. Disk sync has no ASR deadline.
    tokio::time::timeout(Duration::from_secs(2), async {
        while recorder.partials().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Listening);
    assert_eq!(status.grant_owner, None);
    assert_eq!(
        store.load().unwrap().text.trim(),
        "Keep  THIS.\nnext\nactual"
    );
    assert!(io.brains.lock().unwrap().is_empty());
    recorder
        .recognition
        .push(Ok(SpeechEvent::Final("dictate: Hello".into())));
    tokio::time::timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty()
            || control.status().await.unwrap().state != SessionState::Listening
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    assert_eq!(
        io.applied.lock().unwrap().last().unwrap().1,
        deskdive::desktop::Primitive::Text("Hello".into())
    );
    control.stop().await.unwrap();
}
