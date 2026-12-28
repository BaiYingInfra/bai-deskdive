use std::{collections::VecDeque, io};

use super::*;
use crate::control::{Action, ActionBlockStep};
use crate::host::HostObservation;

pub const MAX_REQUEST_RECORDS: usize = 128;
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Unnumbered MCP submissions need Owner correlation but never own a public ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RequestKey {
    Explicit(RequestId),
    Legacy(u64),
}

impl From<RequestId> for RequestKey {
    fn from(id: RequestId) -> Self {
        Self::Explicit(id)
    }
}

impl std::fmt::Display for RequestKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Explicit(id) => write!(f, "{}", id.0),
            Self::Legacy(n) => write!(f, "legacy-{n}"),
        }
    }
}

struct Entry {
    client: ClientId,
    turn: Option<u64>,
    record: RequestRecord,
    image: Option<Box<CachedImage>>,
    bytes: usize,
}

struct CachedImage {
    frame: HostObservation,
    bytes: usize,
}

impl Entry {
    fn state(&self) -> RequestState {
        let mut state = self.record.state.clone();
        if let RequestState::Submitted(reply) = &mut state
            && let Some(image) = &self.image
        {
            reply.observation = Some(image.frame.clone());
        }
        state
    }

    fn total_bytes(&self) -> usize {
        self.bytes + self.image.as_ref().map_or(0, |image| image.bytes)
    }
}

impl CachedImage {
    fn new(mut frame: HostObservation) -> Option<Box<Self>> {
        // Charge the retained JPEG allocation directly. Encoding each pixel byte
        // as a MessagePack array element would also stall the Owner for large frames.
        let image = std::mem::take(&mut frame.image);
        let slots = size_of::<Self>() + size_of_val(frame.monitors.as_slice()) + image.capacity();
        let bytes = size(&frame, slots)?;
        frame.image = image;
        Some(Box::new(Self { frame, bytes }))
    }
}

// Compact wire encodings can undercount arrays of short strings. Charge the
// backing slots too, especially for chords and annotation batches.
fn step_slots(steps: &[ActionBlockStep]) -> usize {
    size_of_val(steps)
        + steps
            .iter()
            .map(|step| match step {
                ActionBlockStep::PressKey { chord } => size_of_val(chord.as_slice()),
                _ => 0,
            })
            .sum::<usize>()
}

fn workflow_slots(workflow: &crate::control::Workflow) -> usize {
    size_of_val(workflow) + step_slots(&workflow.steps) + workflow.checkpoints.len()
}

pub(super) fn check_workflow_size(request: &ActRequest) -> Result<(), HostError> {
    let ExternalAction::Workflow(workflow) = &request.action else {
        unreachable!()
    };
    if size(request, workflow_slots(workflow))
        .is_none_or(|n| n > crate::control::block::MAX_WORKFLOW_BYTES)
    {
        return Err(HostError::Invalid(
            "Workflow request exceeds 16384 bytes".into(),
        ));
    }
    Ok(())
}

fn metadata_bytes(canonical: Option<&CanonicalMutation>, state: &RequestState) -> Option<usize> {
    let action = match canonical {
        Some(
            CanonicalMutation::Act(ActRequest {
                action: ExternalAction::Update(update),
                ..
            })
            | CanonicalMutation::LegacySubmit { update, .. },
        ) => match update {
            Update::Ready(Action::Key { chord }) => size_of_val(chord.as_slice()),
            Update::Block(block) => {
                step_slots(block.steps()) + block.timing().map_or(0, size_of_val)
            }
            Update::SceneDelta { changes, .. } => size_of_val(changes.as_slice()),
            _ => 0,
        },
        Some(CanonicalMutation::Act(ActRequest {
            action: ExternalAction::Workflow(workflow),
            ..
        })) => workflow_slots(workflow),
        Some(CanonicalMutation::Annotate(a)) => size_of_val(a.changes.as_slice()),
        _ => 0,
    };
    // SubmitReply includes the inline ReviewProgress slot. The named encoding
    // below also charges its fields when a reviewed prefix is pending.
    let reply = match state {
        RequestState::Submitted(_) => size_of::<SubmitReply>(),
        _ => 0,
    };
    size(&(canonical, state), size_of::<Entry>() + action + reply)
}

/// Count named MessagePack bytes for budgeting only, never for identity.
fn size(value: &impl Serialize, slots: usize) -> Option<usize> {
    struct Count(usize);
    impl io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            if self.0 > MAX_REQUEST_BYTES {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(slots);
    rmp_serde::encode::write_named(&mut count, value).ok()?;
    Some(count.0)
}

#[derive(Default)]
pub(super) struct Requests(VecDeque<Entry>);

impl Requests {
    pub(super) fn discard_images(&mut self) {
        for entry in &mut self.0 {
            entry.image = None;
        }
    }

    fn index(&self, client: ClientId, id: RequestKey) -> Option<usize> {
        self.0
            .iter()
            .position(|e| e.client == client && e.record.request_id == id)
    }

    pub fn find(&self, client: ClientId, id: RequestKey) -> Option<&RequestRecord> {
        self.index(client, id).map(|i| &self.0[i].record)
    }

    pub fn get_result(&self, client: ClientId, id: RequestId) -> Option<RequestState> {
        let entry = &self.0[self.index(client, id.into())?];
        // A retired controller may read a landed receipt, never a stale review.
        if entry.record.canonical.is_none() && entry.record.state.is_pending() {
            return None;
        }
        Some(entry.state())
    }

    pub fn retire_client(&mut self, client: ClientId, shell: bool) {
        self.0.retain_mut(|entry| {
            if entry.client != client {
                return true;
            }
            // Keep only shell action receipts and slots for their late outcomes.
            if !shell
                || !matches!(
                    entry.record.canonical,
                    Some(CanonicalMutation::Act(_) | CanonicalMutation::Annotate(_))
                )
            {
                return false;
            }
            entry.image = None;
            entry.record.canonical = None;
            entry.bytes = metadata_bytes(None, &entry.record.state).unwrap();
            true
        });
    }

    pub fn forget(&mut self, client: ClientId, id: RequestKey) {
        if let Some(i) = self.index(client, id) {
            self.0.remove(i);
        }
    }

    fn retain(&mut self, mut entry: Entry) {
        if self.0.len() == MAX_REQUEST_RECORDS {
            self.0.pop_front();
        }
        let mut bytes = self.0.iter().map(Entry::total_bytes).sum::<usize>() + entry.total_bytes();
        // Images are optional, including the newest one. A count limit can
        // retire a record, but byte pressure must first exhaust these images.
        for candidate in self.0.iter_mut().chain(std::iter::once(&mut entry)) {
            if bytes <= MAX_REQUEST_BYTES {
                break;
            }
            if let Some(image) = candidate.image.take() {
                bytes -= image.bytes;
            }
        }
        while bytes > MAX_REQUEST_BYTES {
            bytes -= self.0.pop_front().unwrap().bytes;
        }
        self.0.push_back(entry);
    }

    /// A missing ID at or below the high watermark is permanently retired,
    /// including skipped IDs and entries erased on a protection decision.
    pub fn reserve(
        &mut self,
        client: ClientId,
        watermark: &mut Option<RequestId>,
        turn: Option<u64>,
        id: RequestKey,
        canonical: &CanonicalMutation,
    ) -> Result<Option<RequestState>, HostError> {
        if let Some(i) = self.index(client, id) {
            let entry = &self.0[i];
            let state = if entry.turn == turn && entry.record.canonical.as_ref() == Some(canonical)
            {
                entry.state()
            } else {
                RequestState::Refused(RefusalCode::IdempotencyConflict)
            };
            return Ok(Some(state));
        }
        if let RequestKey::Explicit(id) = id
            && watermark.is_some_and(|last| id.0 <= last.0)
        {
            return Ok(Some(RequestState::Refused(RefusalCode::ResultUnavailable)));
        }
        let bytes = metadata_bytes(Some(canonical), &RequestState::Pending)
            .ok_or_else(|| HostError::Invalid("mutation exceeds request budget".into()))?;
        let record = RequestRecord {
            request_id: id,
            canonical: Some(canonical.clone()),
            state: RequestState::Pending,
        };
        if let RequestKey::Explicit(id) = id {
            *watermark = Some(id);
        }
        self.retain(Entry {
            client,
            turn,
            record,
            image: None,
            bytes,
        });
        Ok(None)
    }

    pub fn settle(&mut self, client: ClientId, id: RequestKey, state: RequestState) {
        let Some(i) = self.index(client, id) else {
            // A late settlement must never resurrect an evicted key.
            return;
        };
        let current = &self.0[i].record.state;
        // Once the caller has seen a review, only its final receipt can replace it.
        if !current.is_pending()
            || (matches!(current, RequestState::Submitted(_)) && state.is_pending())
        {
            return;
        }
        let mut entry = self.0.remove(i).unwrap();
        entry.record.state = state;
        let block = matches!(&entry.record.canonical, Some(CanonicalMutation::Act(act))
            if matches!(act.action, ExternalAction::Workflow(_) | ExternalAction::Update(Update::Block(_))));
        entry.image = match &mut entry.record.state {
            RequestState::Submitted(reply) => reply
                .observation
                .take()
                .filter(|_| {
                    !block
                        && entry.record.canonical.is_some()
                        && matches!(id, RequestKey::Explicit(_))
                })
                .and_then(CachedImage::new),
            _ => None,
        };
        if let Some(bytes) = metadata_bytes(entry.record.canonical.as_ref(), &entry.record.state) {
            entry.bytes = bytes;
            self.retain(entry);
        }
    }
}

#[test]
fn canonical_workflow_limit_includes_backing_slots() {
    use crate::{
        control::{Workflow, block::MAX_WORKFLOW_BYTES},
        models::Target,
    };
    let make = |n| ActRequest {
        observation: ObservationRef {
            surface_id: 1,
            observation_id: 1.try_into().unwrap(),
        },
        coordinates: CoordinateSpace::SourceNormalized,
        action: ExternalAction::Workflow(Box::new(Workflow {
            steps: vec![
                ActionBlockStep::PressKey {
                    chord: vec!["a".into(); 8],
                },
                ActionBlockStep::Move {
                    target: Target::Query("x".repeat(n)),
                },
            ],
            checkpoints: vec![1],
        })),
        options: Default::default(),
    };
    let trial = make(1024);
    let ExternalAction::Workflow(w) = &trial.action else {
        unreachable!()
    };
    let limit = MAX_WORKFLOW_BYTES + 1024 - size(&trial, workflow_slots(w)).unwrap();
    for n in [limit - 1, limit, limit + 1] {
        assert_eq!(
            CanonicalMutation::Act(make(n)).normalized().is_ok(),
            n <= limit
        );
    }
}
