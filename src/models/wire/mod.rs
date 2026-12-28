//! Protocol-specific framing for realtime and decision exchanges.
pub(super) mod decisions;
pub(super) mod gemini_decisions;
pub(super) mod realtime;
pub(super) mod sglang_omni;
pub(super) mod systemone;
pub(super) mod turn;
pub(super) mod vllm_omni;

use super::{
    InteractiveCapabilities, ModelError, NegotiatedSession, PlaybackKey, PlaybackPrecision,
};
use crate::audio::PlaybackPosition;

/// A successful handshake with no declarations grants no optional features.
pub(super) type Setup<'a> = futures::future::BoxFuture<'a, Result<NegotiatedSession, ModelError>>;

/// Internal only. Codecs emit just the fields supported by their dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackReport {
    Playback(PlaybackPosition),
    Truncate(PlaybackPosition),
}

impl PlaybackReport {
    /// Device position before sentence rounding. Reject stale keys, unknown
    /// sentinels and samples beyond this response's submitted audio.
    pub fn from_raw_position(
        caps: InteractiveCapabilities,
        key: PlaybackKey,
        position: PlaybackPosition,
        submitted: usize,
        interrupted: bool,
    ) -> Option<Self> {
        let samples = if position.key == key && position.precision == PlaybackPrecision::Estimated {
            position.samples
        } else {
            position.confirmed_samples(key)?
        };
        if !caps.audio_output || samples > submitted {
            return None;
        }
        if interrupted && caps.truncate {
            Some(Self::Truncate(position))
        } else if caps.cumulative_ack {
            Some(Self::Playback(position))
        } else {
            None
        }
    }

    pub fn from_position(
        caps: InteractiveCapabilities,
        key: PlaybackKey,
        position: Option<PlaybackPosition>,
        interrupted: bool,
    ) -> Option<Self> {
        Self::from_raw_position(caps, key, position?, usize::MAX, interrupted)
    }
}
