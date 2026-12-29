//! Capture priority in descending order. Each recipient has independent pacing.
use std::time::Duration;

use tokio::time::Instant;

use super::frame::{DEFAULT_FPS, FrameAck, MAX_FPS, PacingFeedback};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CapturePriority {
    ReviewOrRecheck,
    VerificationOrContinuation,
    Inference,
    FrameTap,
    Passive,
}

/// One per recipient. Repeated requests coalesce without buffering captures.
pub struct FramePacer {
    limit: u8,
    fps: u8,
    last: Option<Instant>,
    pending: Option<CapturePriority>,
    review: bool,
    coalesced: u64,
    congestion_drops: u64,
}

impl Default for FramePacer {
    fn default() -> Self {
        Self::new(DEFAULT_FPS)
    }
}

impl FramePacer {
    pub fn new(max_fps: u8) -> Self {
        let limit = max_fps.clamp(1, MAX_FPS);
        Self {
            limit,
            fps: limit,
            last: None,
            pending: None,
            review: false,
            coalesced: 0,
            congestion_drops: 0,
        }
    }

    pub fn request(&mut self, priority: CapturePriority) {
        if priority == CapturePriority::ReviewOrRecheck {
            // Private review pixels cannot satisfy a waiting clean capture.
            self.review = true;
            return;
        }
        self.pending = Some(self.pending.map_or(priority, |p| p.min(priority)));
    }

    /// Slots are consumed at capture start. A kick during capture therefore
    /// requests the next eligible slot, without resetting the rate limit.
    pub fn kick(&mut self, priority: CapturePriority) {
        self.request(priority);
    }

    pub fn cancel(&mut self) {
        self.pending = None;
        self.review = false;
    }

    pub fn fps(&self) -> u8 {
        self.fps
    }

    pub fn coalesced(&self) -> u64 {
        self.coalesced
    }

    pub fn congestion_drops(&self) -> u64 {
        self.congestion_drops
    }

    /// Only accepted transport ACKs belong here. A local replacement has
    /// its own disposition even when the wire would call it skipped.
    pub fn feedback(&mut self, ack: FrameAck) {
        self.feedback_pacing(PacingFeedback::from(ack));
    }

    pub fn feedback_pacing(&mut self, feedback: PacingFeedback) {
        match feedback {
            PacingFeedback::Coalesced(_) => self.coalesced += 1,
            PacingFeedback::CongestionDrop(_) => {
                self.congestion_drops += 1;
                self.fps = (self.fps / 2).max(1);
            }
            PacingFeedback::Delivered(_) => self.fps = (self.fps + 1).min(self.limit),
        }
    }

    fn priority(&self) -> Option<CapturePriority> {
        self.review
            .then_some(CapturePriority::ReviewOrRecheck)
            .or(self.pending)
    }

    /// Idle recipients need no timer. Round up to respect the negotiated cap.
    pub fn due_at(&self, now: Instant) -> Option<Instant> {
        self.priority()?;
        Some(self.next_slot(now))
    }

    pub(crate) fn next_slot(&self, now: Instant) -> Instant {
        let period = Duration::from_nanos(1_000_000_000u64.div_ceil(self.fps.into()));
        self.last.map_or(now, |last| last + period)
    }

    pub(crate) fn started(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// Select one due request without waiting for any delivery. At equal
    /// priority, serve the least recently sampled recipient first.
    pub fn next_capture(recipients: &mut [Self], now: Instant) -> Option<(usize, CapturePriority)> {
        Self::next_recipient(recipients.iter_mut().enumerate(), now)
    }

    /// Preserve the caller's recipient identity across scheduling. Each
    /// recipient owns its pacer, independently of other deliveries and ACKs.
    pub fn next_recipient<'a, R>(
        recipients: impl IntoIterator<Item = (R, &'a mut Self)>,
        now: Instant,
    ) -> Option<(R, CapturePriority)> {
        let (index, recipient) = recipients
            .into_iter()
            .filter(|(_, r)| r.due_at(now).is_some_and(|due| due <= now))
            .min_by_key(|(_, r)| (r.priority(), r.last))?;
        recipient.started(now);
        if std::mem::take(&mut recipient.review) {
            return Some((index, CapturePriority::ReviewOrRecheck));
        }
        Some((index, recipient.pending.take()?))
    }
}

#[cfg(test)]
mod tests {
    use super::{CapturePriority::*, *};
    use crate::surface::frame::FrameSequence;

    #[test]
    fn replacements_are_benign_and_only_the_congested_route_backs_off() {
        let frame = FrameSequence {
            stream_generation: 1,
            sequence: 1,
        };
        let mut capture = FramePacer::new(15);
        let mut upload = FramePacer::new(1);
        let mut other = FramePacer::new(15);
        let start = Instant::now();
        for i in 0..15 {
            let now = start + Duration::from_nanos(66_666_667 * i);
            capture.request(Inference);
            upload.request(Inference);
            assert!(FramePacer::next_recipient([((), &mut capture)], now).is_some());
            assert_eq!(
                FramePacer::next_recipient([((), &mut upload)], now).is_some(),
                i == 0
            );
            if i > 1 {
                upload.feedback_pacing(PacingFeedback::Coalesced(frame));
                other.feedback_pacing(PacingFeedback::Coalesced(frame));
            }
        }
        assert_eq!((capture.fps(), other.fps()), (15, 15));
        assert_eq!((upload.coalesced(), upload.congestion_drops()), (13, 0));
        assert_eq!(upload.due_at(start), Some(start + Duration::from_secs(1)));
        other.feedback_pacing(PacingFeedback::CongestionDrop(frame));
        assert_eq!(
            (other.fps(), other.congestion_drops(), capture.fps()),
            (7, 1, 15)
        );
        for _ in 0..10 {
            other.feedback(FrameAck::Delivered(frame));
        }
        assert_eq!(other.fps(), 15);
    }

    #[test]
    fn kick_survives_an_in_flight_capture_and_private_review_until_cancelled() {
        let now = Instant::now();
        let mut recipients = [FramePacer::new(1)];
        recipients[0].request(Inference);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, now),
            Some((0, Inference))
        );
        for _ in 0..4 {
            recipients[0].kick(VerificationOrContinuation);
        }
        recipients[0].request(ReviewOrRecheck);
        let next = now + Duration::from_secs(1);
        assert_eq!(FramePacer::next_capture(&mut recipients, now), None);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, next),
            Some((0, ReviewOrRecheck))
        );
        let clean = next + Duration::from_secs(1);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, clean),
            Some((0, VerificationOrContinuation))
        );
        assert!(recipients[0].due_at(clean).is_none());
        recipients[0].kick(VerificationOrContinuation);
        recipients[0].cancel();
        assert!(recipients[0].due_at(clean).is_none());
    }

    #[test]
    fn passive_work_yields_and_cancelled_requests_do_not_wake() {
        let now = Instant::now();
        let mut recipients = [
            Passive,
            FrameTap,
            Inference,
            VerificationOrContinuation,
            ReviewOrRecheck,
        ]
        .map(|priority| {
            let mut pacer = FramePacer::default();
            pacer.request(priority);
            pacer
        });
        for index in (1..5).rev() {
            assert_eq!(
                FramePacer::next_capture(&mut recipients, now).unwrap().0,
                index
            );
        }
        recipients[0].cancel();
        assert_eq!(recipients[0].due_at(now), None);
        assert_eq!(FramePacer::next_capture(&mut recipients, now), None);
    }

    #[test]
    fn stalled_tap_backs_off_without_delaying_inference_or_review() {
        let now = Instant::now();
        let mut recipients = [FramePacer::default(), FramePacer::new(u8::MAX)];
        recipients[0].request(FrameTap);
        recipients[1].request(Inference);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, now),
            Some((1, Inference))
        );
        assert_eq!(
            FramePacer::next_capture(&mut recipients, now),
            Some((0, FrameTap))
        );
        recipients[0].request(FrameTap);
        recipients[1].request(Inference);
        let tap_due = recipients[0].due_at(now).unwrap();
        let inference_due = recipients[1].due_at(now).unwrap();
        assert_eq!(tap_due - now, Duration::from_nanos(66_666_667));
        assert_eq!(inference_due - now, Duration::from_nanos(33_333_334));
        let frame = FrameSequence {
            stream_generation: 1,
            sequence: 4,
        };
        recipients[0].feedback(FrameAck::Skipped(frame));
        let delayed = recipients[0].due_at(now).unwrap();
        assert!(delayed > tap_due);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, inference_due),
            Some((1, Inference))
        );
        assert_eq!(FramePacer::next_capture(&mut recipients, tap_due), None);
        recipients[1].request(ReviewOrRecheck);
        recipients[1].request(Inference);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, delayed),
            Some((1, ReviewOrRecheck))
        );
        recipients[0].feedback(FrameAck::Delivered(frame));
        assert!(recipients[0].due_at(now).unwrap() < delayed);
    }
}
