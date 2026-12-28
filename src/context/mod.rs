//! Owner-managed committed context, independent of the optional session event stream.
use crate::{desktop::ObservationRef, models::brain::UsageScope, surface::AdmissionStamp};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub mod projection;
pub(crate) mod replay;
pub mod session;

pub use projection::{ContextHandover, HttpProjection, LiveContext, TaskOutcome};
pub use session::{
    Objective, PinnedAnchor, SessionContext, TaskRecord, TaskRevision, WorkingState,
};

/// All observation-derived data in one fold shares one admission. Revocation
/// reaches old handovers immediately, even if a watch skips the protected state.
#[derive(Clone, Default)]
pub(crate) struct Privacy {
    pub(crate) stamp: Option<AdmissionStamp>,
    revision: u64,
    tainted_through: Option<u64>,
    turn_id: u64,
    // BrainInput carries only an observation ID. Keep the admitted IDs for
    // this stamp within the same bound as the Owner's observation index.
    frames: Arc<Mutex<VecDeque<ObservationRef>>>,
    pub(crate) revoked: CancellationToken,
}

impl Privacy {
    pub(crate) fn current(&self) -> bool {
        !self.revoked.is_cancelled() && self.tainted_through.is_none_or(|last| self.turn_id > last)
    }

    pub(crate) fn permits(&self, turn_id: u64) -> bool {
        self.current() && self.tainted_through.is_none_or(|last| turn_id > last)
    }

    pub(crate) fn admits_frame(&self, id: u64) -> bool {
        self.current()
            && self.stamp.is_none_or(|_| {
                self.frames
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|frame| frame.observation_id.get() == id)
            })
    }

    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.current()
            && other.current()
            && self.revision == other.revision
            && self.stamp == other.stamp
    }
}

#[cfg(test)]
pub(crate) fn test_stamp(surface_id: u64) -> AdmissionStamp {
    AdmissionStamp {
        binding: crate::surface::SurfaceBindingRef {
            surface_id,
            binding_generation: 1,
        },
        visibility_revision: 1,
        protection_revision: 1,
        focus_generation: 1,
    }
}

/// Only a live occupancy limit or connection end can request a socket drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetAction {
    Keep,
    LocalEviction,
    RebuildPrompt,
    DrainConnection,
}

impl BudgetAction {
    pub fn local(evicted: bool) -> Self {
        if evicted {
            Self::LocalEviction
        } else {
            Self::Keep
        }
    }

    pub fn per_request(replay_bytes: usize, high_water: usize) -> Self {
        if replay_bytes >= high_water {
            Self::RebuildPrompt
        } else {
            Self::Keep
        }
    }

    pub fn live(scope: UsageScope, used: u64, limit: Option<u64>) -> Self {
        if scope == UsageScope::Live && limit.is_some_and(|max| used >= max) {
            Self::DrainConnection
        } else {
            Self::Keep
        }
    }

    pub fn connection_lifetime(age: Duration, limit: Option<Duration>, go_away: bool) -> Self {
        if go_away || limit.is_some_and(|max| age >= max) {
            Self::DrainConnection
        } else {
            Self::Keep
        }
    }

    pub fn requires_socket_rotation(self) -> bool {
        self == Self::DrainConnection
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_live_occupancy_or_connection_end_requests_a_socket_drain() {
        use BudgetAction::*;
        assert_eq!(BudgetAction::local(true), LocalEviction);
        assert_eq!(BudgetAction::per_request(99, 100), Keep);
        assert_eq!(BudgetAction::per_request(100, 100), RebuildPrompt);
        assert!(!RebuildPrompt.requires_socket_rotation());
        for scope in [
            UsageScope::PerRequest,
            UsageScope::Cumulative,
            UsageScope::Unknown,
        ] {
            assert_eq!(BudgetAction::live(scope, 999, Some(100)), Keep);
        }
        assert_eq!(BudgetAction::live(UsageScope::Live, 999, None), Keep);
        assert_eq!(
            BudgetAction::live(UsageScope::Live, 100, Some(100)),
            DrainConnection
        );
        let limit = Duration::from_secs(30);
        assert_eq!(BudgetAction::connection_lifetime(limit, None, false), Keep);
        assert_eq!(
            BudgetAction::connection_lifetime(limit, Some(limit), false),
            DrainConnection
        );
        assert_eq!(
            BudgetAction::connection_lifetime(Duration::ZERO, None, true),
            DrainConnection
        );
    }
}
