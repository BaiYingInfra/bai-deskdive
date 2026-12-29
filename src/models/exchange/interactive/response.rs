//! Only committed input or a continuation can put the model on the clock.
use super::*;

const WAIT_CUE: Duration = Duration::from_secs(2);
const LOCAL_STALL: Duration = Duration::from_secs(8);

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Requested,
    Started {
        requested: bool,
    },
    // A client request can be interrupted before the server assigns an id.
    Superseded {
        deadline: Instant,
    },
}

#[derive(Default)]
pub(super) struct Response {
    phase: Phase,
    local: bool,
    last_model_progress: Option<Instant>,
    waiting_for_response: bool,
    stall_reported: bool,
}

impl Response {
    pub(super) fn new(local: bool) -> Self {
        Self {
            local,
            ..Default::default()
        }
    }

    pub(super) fn open(&self) -> bool {
        matches!(self.phase, Phase::Requested | Phase::Started { .. })
    }

    pub(super) fn blocks_create(&self) -> bool {
        self.open() || self.superseded()
    }

    pub(super) fn busy(&self) -> bool {
        self.blocks_create() || self.waiting_for_response
    }

    pub(super) fn superseded(&self) -> bool {
        matches!(self.phase, Phase::Superseded { .. })
    }

    pub(super) fn requested(&mut self) {
        self.phase = Phase::Requested;
        self.wait();
    }

    pub(super) fn started(&mut self, call_advanced: bool) {
        if !matches!(self.phase, Phase::Started { .. }) || call_advanced {
            self.advance();
        }
        if !matches!(self.phase, Phase::Started { .. }) {
            self.phase = Phase::Started {
                requested: self.phase == Phase::Requested,
            };
        }
    }

    pub(super) fn retire(&mut self, interrupted: bool) {
        if interrupted && self.superseded() {
            return;
        }
        self.phase = if interrupted
            && matches!(
                self.phase,
                Phase::Requested | Phase::Started { requested: true }
            ) {
            Phase::Superseded {
                deadline: Instant::now() + LOCAL_STALL,
            }
        } else {
            Phase::Idle
        };
        self.disarm();
    }

    pub(super) fn wait(&mut self) {
        if !self.waiting_for_response {
            self.waiting_for_response = true;
            self.advance();
        }
    }

    pub(super) fn advance(&mut self) {
        if self.waiting_for_response {
            self.last_model_progress = Some(Instant::now());
            self.stall_reported = false;
        }
    }

    pub(super) fn disarm(&mut self) {
        self.waiting_for_response = false;
        self.last_model_progress = None;
        self.stall_reported = false;
    }

    pub(super) fn wakeup(&self) -> Option<Instant> {
        if let Phase::Superseded { deadline } = self.phase {
            return Some(deadline);
        }
        let since = self.last_model_progress?;
        if !self.stall_reported {
            Some(since + WAIT_CUE)
        } else {
            self.local.then_some(since + LOCAL_STALL)
        }
    }

    pub(super) async fn check<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        destination: &Destination,
        socket: &mut WebSocketStream<S>,
    ) -> Result<(), ModelError> {
        if let Phase::Superseded { deadline } = self.phase {
            if Instant::now() >= deadline {
                let _ = socket.close(None).await;
                return Err(ModelError::DeadlineExceeded);
            }
            return Ok(());
        }
        let Some(start) = self.last_model_progress else {
            return Ok(());
        };
        let elapsed = start.elapsed();
        if elapsed >= WAIT_CUE && !self.stall_reported {
            self.stall_reported = true;
            let elapsed_ms = elapsed.as_millis() as u64;
            tracing::warn!(elapsed_ms, "waiting_on_model");
            if let Destination::Brain(events) = destination {
                events
                    .emit(BrainEvent::WaitingOnModel { elapsed_ms })
                    .await?;
            }
        }
        if self.local && elapsed >= LOCAL_STALL {
            // Returning drops the transport and input stream. Owner handles
            // release through its ordinary NoProgress failure path.
            self.retire(false);
            return Err(ModelError::NoProgress("model_stalled".into()));
        }
        Ok(())
    }
}
