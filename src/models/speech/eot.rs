//! One advisory prediction per pause. Failures leave the silence gate unchanged.
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

use super::{Ctx, Input, ModelError, Output, POLICY, Pcm, Speech, SpeechEvent};
use crate::{
    config::SpeechEotConfig,
    models::{
        EotFallbackStatus,
        brain::transport::{Transport, parse_endpoint},
        wire::turn,
    },
};

#[derive(Clone)]
pub(super) struct Sidecar {
    http: Transport,
    loopback: bool,
    timeout: Duration,
    threshold: f32,
    status: watch::Sender<EotFallbackStatus>,
}

impl Sidecar {
    fn new(
        config: &SpeechEotConfig,
        status: watch::Sender<EotFallbackStatus>,
    ) -> Result<Self, ModelError> {
        let endpoint = config
            .endpoint
            .as_deref()
            .ok_or_else(|| ModelError::Config("Speech EOT requires an endpoint".into()))?;
        let url = parse_endpoint(endpoint)?;
        let threshold = config.threshold.unwrap_or(0.5);
        if !matches!(url.scheme(), "http" | "https")
            || !(0.0..=1.0).contains(&threshold)
            || config.timeout_ms == Some(0)
        {
            return Err(ModelError::Config("Invalid speech EOT settings".into()));
        }
        Ok(Self {
            http: Transport::new(endpoint, None, "authorization")?,
            loopback: super::loopback(&url),
            timeout: Duration::from_millis(config.timeout_ms.unwrap_or(200)),
            threshold,
            status,
        })
    }

    pub(super) async fn complete(&self, previous: &[i16], current: &[i16]) -> bool {
        let audio = turn::payload(previous, current);
        let reason =
            match tokio::time::timeout(self.timeout, turn::probability(&self.http, audio)).await {
                Ok(Some(p)) => {
                    self.status.send_if_modified(|status| {
                        let recovered = status.active;
                        status.active = false;
                        status.reason = None;
                        recovered
                    });
                    return p >= self.threshold;
                }
                // The wire decoder returns None for both transport and validation failures.
                Ok(None) => "request_failed_or_invalid_prediction",
                Err(_) => "timeout",
            };
        self.status.send_modify(|status| {
            status.fallback_count += 1;
            if !status.active {
                tracing::warn!(
                    reason,
                    "Speech end-of-turn prediction unavailable, using silence"
                );
            }
            status.active = true;
            status.reason = Some(reason.into());
        });
        // The configured silence threshold has already been met.
        true
    }
}

struct WithEot {
    speech: Arc<dyn Speech>,
    sidecar: Sidecar,
}

impl Speech for WithEot {
    fn voice_gate_hint(&self, hint: super::VoiceGateHint) -> bool {
        self.speech.voice_gate_hint(hint)
    }

    fn set_context_prompt(&self, prompt: String) {
        self.speech.set_context_prompt(prompt);
    }

    fn retry_last_failed(&self) -> bool {
        self.speech.retry_last_failed()
    }

    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        let _ = POLICY.try_with(|slot| {
            if let Some(policy) = slot.borrow_mut().as_mut()
                && (!policy.local_only || self.sidecar.loopback)
            {
                policy.eot = Some(self.sidecar.clone());
            }
        });
        self.speech.open(ctx, pcm)
    }
}

/// Attach the optional control setting at binding time. Only a controlled
/// HTTP transcriber consumes it, never a file upload or a duplex session.
pub fn with_eot(
    speech: Arc<dyn Speech>,
    config: Option<&SpeechEotConfig>,
) -> Result<Arc<dyn Speech>, ModelError> {
    speech.with_eot_status(config).map(|(speech, _)| speech)
}

impl dyn Speech {
    /// Bind an independent status receiver for this recognizer. A successful
    /// prediction clears the current reason and preserves the cumulative count.
    pub fn with_eot_status(
        self: Arc<Self>,
        config: Option<&SpeechEotConfig>,
    ) -> Result<(Arc<dyn Speech>, watch::Receiver<EotFallbackStatus>), ModelError> {
        let (status, receiver) = watch::channel(EotFallbackStatus::default());
        let Some(config) = config.filter(|c| c.enabled) else {
            return Ok((self, receiver));
        };
        let sidecar = Sidecar::new(config, status)?;
        Ok((
            Arc::new(WithEot {
                speech: self,
                sidecar,
            }),
            receiver,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[tokio::test]
    async fn failures_use_silence_until_a_valid_prediction_recovers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = SpeechEotConfig {
            enabled: true,
            endpoint: Some(format!("http://{}/turn", listener.local_addr().unwrap())),
            timeout_ms: Some(1000),
            ..Default::default()
        };
        let (tx, status) = watch::channel(EotFallbackStatus::default());
        let mut sidecar = Sidecar::new(&config, tx).unwrap();
        assert_eq!(*status.borrow(), EotFallbackStatus::default());
        let serve = |code, body: &'static str| {
            let listener = &listener;
            async move {
                let mut socket = BufReader::new(listener.accept().await.unwrap().0);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
                }
                socket
                    .read_exact(&mut vec![0; 2 * turn::WINDOW])
                    .await
                    .unwrap();
                let response = format!(
                    "HTTP/1.1 {code}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        };
        for (code, body, expected, active, count) in [
            ("503 Unavailable", "", true, true, 1),
            ("200 OK", r#"{"probability":2}"#, true, true, 2),
            ("200 OK", "{}", true, true, 3),
            ("200 OK", r#"{"probability":0.2}"#, false, false, 3),
            ("200 OK", r#"{"probability":0.5}"#, true, false, 3),
        ] {
            let (complete, ()) = tokio::join!(sidecar.complete(&[], &[1]), serve(code, body));
            assert_eq!(complete, expected);
            let snapshot = status.borrow().clone();
            assert_eq!(snapshot.fallback_count, count);
            assert_eq!(snapshot.active, active);
            assert_eq!(
                snapshot.reason.as_deref(),
                snapshot
                    .active
                    .then_some("request_failed_or_invalid_prediction")
            );
        }
        sidecar.timeout = Duration::from_millis(10);
        assert!(sidecar.complete(&[], &[1]).await);
        assert_eq!(
            *status.borrow(),
            EotFallbackStatus {
                active: true,
                reason: Some("timeout".into()),
                fallback_count: 4
            }
        );
    }
}
