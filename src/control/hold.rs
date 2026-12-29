use crate::desktop::{MouseButton, NormPoint, ObservationRef};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldSpec {
    pub inputs: HeldGroup,
    pub duration_ms: NonZeroU16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HeldGroup {
    Keys {
        keys: HeldKeys,
        modifier: Option<Modifier>,
    },
    Button {
        button: MouseButton,
        anchor: NormPoint,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HeldKeys {
    One([String; 1]),
    Two([String; 2]),
}

impl std::fmt::Debug for HeldKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldKeys")
            .field(
                "count",
                &match self {
                    Self::One(_) => 1,
                    Self::Two(_) => 2,
                },
            )
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modifier {
    Shift,
    Control,
    Alt,
    Meta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldState {
    Free,
    Reserved,
    Pressing,
    Held,
    Releasing,
    Released,
    ReleasePending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldInputState {
    Known,
    ReleasePending,
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldInput {
    Key(String),
    Button(MouseButton),
    Modifier(Modifier),
}

impl std::fmt::Debug for HeldInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Key { .. } => "HeldInput::Key",
            Self::Button { .. } => "HeldInput::Button",
            Self::Modifier { .. } => "HeldInput::Modifier",
        })
    }
}

impl Default for HeldInputs {
    fn default() -> Self {
        Self {
            state: HeldInputState::Known,
            keys: Vec::new(),
            buttons: Vec::new(),
            modifiers: Vec::new(),
            unresolved: Vec::new(),
        }
    }
}

impl HeldInputs {
    /// Unknown edges must not become a report of zero held inputs.
    pub(super) fn known_count(&self) -> Option<usize> {
        (self.state == HeldInputState::Known && self.unresolved.is_empty())
            .then_some(self.keys.len() + self.buttons.len() + self.modifiers.len())
    }

    pub fn clear(&self) -> bool {
        self.state == HeldInputState::Known
            && self.keys.is_empty()
            && self.buttons.is_empty()
            && self.modifiers.is_empty()
            && self.unresolved.is_empty()
    }
}

/// Owner and actuator receipt. Only counts and uncertainty may reach the event stream.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldInputs {
    pub state: HeldInputState,
    pub keys: Vec<String>,
    pub buttons: Vec<MouseButton>,
    pub modifiers: Vec<Modifier>,
    pub unresolved: Vec<HeldInput>,
}

impl std::fmt::Debug for HeldInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldInputs")
            .field("state", &self.state)
            .field("keys", &self.keys.len())
            .field("buttons", &self.buttons.len())
            .field("modifiers", &self.modifiers.len())
            .field("unresolved", &self.unresolved.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
use super::StepRef;
use super::{
    Action, ControlError, DesktopBackend, DesktopError, DispatchDisposition, HOLD_LEASE_TTL,
    HOLD_RENEW_INTERVAL, Instant, LateProtected, MAX_RENEWABLE_HOLD_MS, Observation,
    RELEASE_IO_LIMIT, Receipt, RefusalCode, ResultMsg, SurfaceKind, Target, Update,
    execution::{Attempt, EXTERNAL_EVIDENCE_MAX_AGE},
    work::{self, Work},
};
use crate::surface::{
    ApplicationDisposition,
    external::{AdapterMessage, Dispatch},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

impl Modifier {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Shift => "shift",
            Self::Control => "ctrl",
            Self::Alt => "alt",
            Self::Meta => "meta",
        }
    }
}

impl HeldGroup {
    pub(super) fn edge_count(&self) -> usize {
        match self {
            Self::Button { .. } => 1,
            Self::Keys { keys, modifier } => {
                let n = match keys {
                    HeldKeys::One(_) => 1,
                    HeldKeys::Two(_) => 2,
                };
                n + usize::from(modifier.is_some())
            }
        }
    }

    pub(crate) fn edges(&self) -> Vec<HeldInput> {
        match self {
            Self::Button { button, .. } => vec![HeldInput::Button(*button)],
            Self::Keys { keys, modifier } => {
                let names: &[String] = match keys {
                    HeldKeys::One(names) => names,
                    HeldKeys::Two(names) => names,
                };
                modifier
                    .iter()
                    .copied()
                    .map(HeldInput::Modifier)
                    .chain(names.iter().cloned().map(HeldInput::Key))
                    .collect()
            }
        }
    }
}

impl HoldSpec {
    pub(super) fn authorized(&self, adapter_limit_ms: u16) -> bool {
        self.duration_ms.get() <= adapter_limit_ms.min(MAX_RENEWABLE_HOLD_MS)
    }

    // The Owner fixes the task and grant deadlines at admission. Renewal
    // can only move the shorter liveness deadline inside this interval.
    fn hard_end(
        &self,
        start: Instant,
        attempt_deadline: Instant,
        work_deadline: Instant,
        adapter_limit_ms: u16,
    ) -> Instant {
        let duration = self
            .duration_ms
            .get()
            .min(adapter_limit_ms)
            .min(MAX_RENEWABLE_HOLD_MS);
        attempt_deadline
            .min(work_deadline)
            .min(start + Duration::from_millis(duration.into()))
    }

    // Check the ordinary entry and pointer targets. Dispatch the original Hold.
    pub(super) fn safety_update(&self) -> Update {
        Update::Ready(match &self.inputs {
            HeldGroup::Button { button, anchor } => Action::Click {
                target: Target::Point(*anchor),
                button: *button,
                count: 1,
            },
            HeldGroup::Keys { .. } => Action::Key {
                chord: self
                    .inputs
                    .edges()
                    .into_iter()
                    .map(|e| match e {
                        HeldInput::Key(k) => k,
                        HeldInput::Modifier(m) => m.name().into(),
                        _ => unreachable!(),
                    })
                    .collect(),
            },
        })
    }
}

pub(super) async fn release(desktop: &Arc<dyn DesktopBackend>) -> Result<(), DesktopError> {
    if let Some((surface, actuator)) = desktop.external() {
        if desktop.binding().kind == SurfaceKind::ExternalCapture {
            return Ok(());
        }
        match actuator.release_all(surface.binding()).await {
            Ok(held) if held.clear() => Ok(()),
            Err(RefusalCode::SurfaceRevoked) => {
                Err(DesktopError::Preflight(RefusalCode::SurfaceRevoked))
            }
            _ => Err(DesktopError::Unavailable("release_pending".into())),
        }
    } else {
        desktop.release_all_inputs().await?;
        if desktop.held_inputs().is_some_and(|held| !held.clear()) {
            return Err(DesktopError::Unavailable("release_pending".into()));
        }
        Ok(())
    }
}

fn transport_lost(error: &DesktopError) -> bool {
    matches!(error, DesktopError::Preflight(RefusalCode::SurfaceRevoked))
}

async fn retry_release(desktop: &Arc<dyn DesktopBackend>) -> Result<(), DesktopError> {
    if desktop.external().is_some() {
        return release(desktop).await;
    }
    // Native drivers can block synchronously. If the retry task is dropped,
    // also wake a worker waiting on an asynchronous backend during teardown.
    let desktop = desktop.clone();
    let runtime = tokio::runtime::Handle::current();
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(cancel.run_until_cancelled(release(&desktop)))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(Err(DesktopError::Cancelled))
}

// Only the Owner holds the sender. A dropped job withdraws the lease, even
// if the input driver is still waiting for DOWN to complete.
async fn lease_expired(mut lease: watch::Receiver<Instant>, hard_end: Instant) -> bool {
    loop {
        let until = *lease.borrow_and_update();
        match tokio::time::timeout_at(until, lease.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => return until.min(Instant::now()) < hard_end,
            Err(_) => return until < hard_end,
        }
    }
}

// A cancelled press can report protection after its caller received a receipt.
// Keep this notification independent of the compensating UP and its retries.
async fn late_press(
    down: tokio::task::JoinHandle<Result<(), DesktopError>>,
    event: LateProtected,
    notify: impl FnOnce(LateProtected),
) {
    if matches!(
        down.await,
        Ok(Err(DesktopError::Preflight(RefusalCode::ProtectedEntry)))
    ) {
        notify(event);
    }
}

impl Attempt {
    // Consume the reservation exactly once. Until a release settles, even
    // a failed or still-pending down can account for every authorized edge.
    fn begin_press(&self, hard_end: Instant) -> Result<(), DesktopError> {
        let mut progress = self.progress.lock().unwrap();
        let mut phase = self.phase.lock().unwrap();
        if *phase != HoldState::Reserved
            || self.release.is_cancelled()
            || Instant::now() >= hard_end
        {
            return Err(DesktopError::Cancelled);
        }
        let spec = self.hold.as_ref().ok_or(DesktopError::Cancelled)?;
        progress.held = Some(HeldInputs {
            state: HeldInputState::ReleasePending,
            unresolved: spec.inputs.edges(),
            ..Default::default()
        });
        *phase = HoldState::Pressing;
        Ok(())
    }

    // Publish the phase and the receipt together, in settle_attempt's lock order.
    fn finish_release(&self, held: HeldInputs) {
        let mut progress = self.progress.lock().unwrap();
        *self.phase.lock().unwrap() = if held.clear() {
            HoldState::Released
        } else {
            HoldState::ReleasePending
        };
        progress.held = Some(held);
    }

    // The writer and interruption path decide under one lock. The helper
    // starts I/O only after this callback has returned.
    fn begin_external_write(
        &self,
        observation: ObservationRef,
        captured_at: Instant,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> bool {
        let mut p = self.progress.lock().unwrap();
        let now = Instant::now();
        if p.refusal.is_some()
            || self.release.is_cancelled()
            || cancel.is_cancelled()
            || now >= deadline
        {
            return false;
        }
        if now.duration_since(captured_at) > EXTERNAL_EVIDENCE_MAX_AGE {
            p.refusal = Some(RefusalCode::ObservationExpired);
            return false;
        }
        p.dispatch = DispatchDisposition::Uncertain;
        p.evidence.dispatched_against = Some(observation);
        true
    }

    fn interrupt_external_write(&self, code: RefusalCode) -> DispatchDisposition {
        let mut p = self.progress.lock().unwrap();
        if p.dispatch == DispatchDisposition::NotDispatched {
            // A queued callback can still run after the receiver is gone.
            p.refusal.get_or_insert(code);
        } else {
            p.application = Some(ApplicationDisposition::Unknown);
            p.held = Some(HeldInputs {
                state: HeldInputState::Unknown,
                ..Default::default()
            });
        }
        p.dispatch
    }
}

impl Work {
    // Polled by the Owner, independently of the worker driving DOWN and UP.
    // Retiring a grant or generation cancels the child work token.
    async fn renew(
        &self,
        frame: &Observation,
        a: &Attempt,
        visibility: u64,
        started_at: Instant,
        hard_end: Instant,
        lease: watch::Sender<Instant>,
    ) {
        let request = a.bound.get().unwrap().request();
        let pin = &request.target;
        let tick_loop = async {
            let mut ticks =
                tokio::time::interval_at(started_at + HOLD_RENEW_INTERVAL, HOLD_RENEW_INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                if a.release.is_cancelled()
                    || self.ctx.cancellation_token.is_cancelled()
                    || Instant::now() >= *lease.borrow()
                {
                    return;
                }
                let origin = &a.step.origin;
                if origin.session_id != self.ctx.session_id
                    || origin.generation_id != self.ctx.generation_id
                    || request.step != a.step
                    || self.desktop.binding() != self.binding
                    || self.desktop.visibility_revision() != visibility
                {
                    a.refuse(RefusalCode::StaleContext);
                    return;
                }
                if let Some((surface, _)) = self.desktop.external() {
                    // The observation age limit applies to the first write. Continuing
                    // the same press still requires its exact target and live adapter.
                    if a.dispatch
                        .get()
                        .is_none_or(|d| surface.validate_dispatch(d).is_err())
                        || self.target(frame, pin.anchor).await.as_ref().ok() != Some(pin)
                    {
                        a.refuse(RefusalCode::StaleTarget);
                        return;
                    }
                } else if self.preflight_live(frame, pin.anchor).await.is_err() {
                    return;
                }
                // Never revive an expired lease after a slow probe.
                if !lease.send_if_modified(|until| {
                    let now = Instant::now();
                    if now >= *until
                        || a.release.is_cancelled()
                        || self.ctx.cancellation_token.is_cancelled()
                    {
                        return false;
                    }
                    *until = hard_end.min(now + HOLD_LEASE_TTL);
                    true
                }) {
                    return;
                }
            }
        };
        let watch_entry = async {
            if self.desktop.external().is_some() {
                std::future::pending::<()>().await;
                return;
            }
            loop {
                tokio::time::sleep(HOLD_RENEW_INTERVAL).await;
                if a.release.is_cancelled()
                    || self.ctx.cancellation_token.is_cancelled()
                    || Instant::now() >= *lease.borrow()
                {
                    return;
                }
                if let Ok(Ok(current)) = tokio::time::timeout(
                    crate::subprocess::STATELESS_TIMEOUT,
                    self.desktop.text_entry_evidence(),
                )
                .await
                {
                    let entry = self.policy.entry(&current, pin.evidence.foreground.clone());
                    if entry.sample.state == crate::desktop::EntryState::Protected {
                        if let Some(window) =
                            entry.window.or_else(|| pin.evidence.foreground.clone())
                        {
                            self.policy
                                .remember_protected(self.binding.reference, window);
                        }
                        a.refuse(RefusalCode::ProtectedEntry);
                        a.release.cancel();
                        return;
                    }
                }
            }
        };
        tokio::select! {
            biased;
            () = tick_loop => {}
            () = watch_entry => {}
        }
    }

    pub(super) async fn fixed_gesture(
        &self,
        frame: &Observation,
        a: &Arc<Attempt>,
        late_protected: impl FnOnce(LateProtected) + Send + 'static,
    ) -> Result<ResultMsg, ControlError> {
        use DispatchDisposition::*;
        let bound = a
            .bound
            .get()
            .ok_or_else(|| a.refuse(RefusalCode::StaleContext))?;
        if a.release.is_cancelled() {
            return Err(DesktopError::Cancelled.into());
        }
        let adapter_limit = self
            .desktop
            .external()
            .map_or(MAX_RENEWABLE_HOLD_MS, |(surface, _)| {
                surface.capabilities().max_hold_ms
            });
        if a.hold
            .as_ref()
            .is_some_and(|spec| !spec.authorized(adapter_limit))
        {
            return Err(a.refuse(RefusalCode::InputUnavailable));
        }
        let visibility = self.desktop.visibility_revision();
        let pin = self.preflight(frame, bound.request().target.anchor).await?;
        let started_at = Instant::now();
        let hard_end = match &a.hold {
            Some(spec) => spec.hard_end(started_at, a.deadline, self.ctx.deadline, adapter_limit),
            None => a.deadline.min(self.ctx.deadline),
        };
        let id = frame.observation_id;
        let captured_at = frame.captured_at;
        if hard_end <= Instant::now()
            || self.desktop.visibility_revision() != visibility
            || a.release.is_cancelled()
            || self.ctx.cancellation_token.is_cancelled()
        {
            return Err(DesktopError::Cancelled.into());
        }
        // The timer and compensating up must keep running even when Owner
        // is servicing a backlog of status, Stop or Release requests.
        let desktop = self.desktop.clone();
        let binding = self.binding;
        let cancel = self.ctx.cancellation_token.clone();
        let attempt = a.clone();
        let policy = self.policy.clone();
        #[cfg(target_os = "macos")]
        let entry = self.entry.clone();
        let first = if a.hold.is_some() {
            hard_end.min(started_at + HOLD_LEASE_TTL)
        } else {
            hard_end
        };
        let (renewals, lease) = watch::channel(first);
        let mut worker = tokio::spawn(async move {
            let a = &attempt;
            let bound = a.bound.get().unwrap();
            if cancel.is_cancelled()
                || a.release.is_cancelled()
                || lease.has_changed().is_err()
                || Instant::now() >= *lease.borrow()
            {
                return Err(DesktopError::Cancelled.into());
            }
            let mut late: Option<futures::future::BoxFuture<'static, ()>> = None;
            let mut failed;
            let mut cleanup = a.hold.is_some();
            let mut end = std::pin::pin!(async {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => false,
                    _ = a.release.cancelled() => a.progress.lock().unwrap().refusal.is_some(),
                    _ = async {
                        if let Some((surface, _)) = desktop.external() {
                            surface.disconnected().await;
                        } else {
                            std::future::pending().await
                        }
                    } => {
                        a.refuse(RefusalCode::SurfaceRevoked);
                        true
                    }
                    expired = lease_expired(lease.clone(), hard_end) => {
                        if expired {
                            a.refuse(RefusalCode::StreamStalled);
                        }
                        expired
                    }
                }
            });
            if let Some((surface, actuator)) = desktop.external() {
                let super::policy::PolicyAction::External(gesture) = &bound.request().action else {
                    return Err(a.refuse(RefusalCode::InputUnavailable));
                };
                let dispatch = Dispatch {
                    binding: binding.reference,
                    step: a.step.clone(),
                    observation: pin.observation,
                    gesture: gesture.clone(),
                };
                surface
                    .validate_dispatch(&dispatch)
                    .map_err(|code| a.refuse(code))?;
                let _ = a.dispatch.set(dispatch.clone());
                if cleanup {
                    a.begin_press(*lease.borrow())?;
                }
                let adapter = desktop.clone();
                let request = dispatch.clone();
                let writer = a.clone();
                let cancelled = cancel.clone();
                let clock = lease.clone();
                let mut delivery = Box::pin(async move {
                    let (_, actuator) = adapter.external().ok_or(RefusalCode::SurfaceRevoked)?;
                    let eligible = move || {
                        clock.has_changed().is_ok()
                            && writer.begin_external_write(
                                request.observation,
                                captured_at,
                                *clock.borrow(),
                                &cancelled,
                            )
                    };
                    actuator.dispatch_if(request, Box::new(eligible)).await
                });
                let result = tokio::select! {
                    biased;
                    _ = &mut end => None,
                    reply = &mut delivery => Some(reply),
                };
                if let Some(Ok(reply)) = &result
                    && surface
                        .validate_step_reply(&dispatch, &AdapterMessage::Settled(reply.clone()))
                        .is_ok()
                {
                    let disposition = match reply.application {
                        ApplicationDisposition::Applied => Dispatched,
                        ApplicationDisposition::Partial => Partial,
                        ApplicationDisposition::Rejected => NotDispatched,
                        ApplicationDisposition::Unknown => Uncertain,
                    };
                    {
                        let mut p = a.progress.lock().unwrap();
                        p.dispatch = disposition;
                        p.application = Some(reply.application);
                        p.held = Some(reply.held_inputs.clone());
                    }
                    failed = disposition != Dispatched;
                    cleanup |= failed || !reply.held_inputs.clear();
                    if !failed && a.hold.is_some() && !reply.held_inputs.clear() {
                        *a.phase.lock().unwrap() = HoldState::Held;
                        failed = end.await;
                    }
                } else {
                    failed = true;
                    cleanup = true;
                    let interrupted = result.is_none();
                    let code = result
                        .and_then(Result::err)
                        .unwrap_or(RefusalCode::StaleContext);
                    if a.interrupt_external_write(code) == Uncertain {
                        actuator.cancel(&a.step);
                        if interrupted && a.hold.is_some() {
                            // An early up cannot settle a down already being written.
                            late = Some(Box::pin(async move {
                                let _ = delivery.await;
                            }));
                        }
                    }
                }
            } else {
                let spec = a
                    .hold
                    .as_ref()
                    .ok_or_else(|| a.refuse(RefusalCode::InputUnavailable))?;
                if binding.kind != SurfaceKind::Native || !desktop.supports_hold() {
                    return Err(a.refuse(RefusalCode::InputUnavailable));
                }
                let driver = desktop.clone();
                let press_binding = desktop.binding();
                let group = spec.inputs.clone();
                let token = a.release.clone();
                a.begin_press(*lease.borrow())?;
                let clock = lease.clone();
                let press = async move {
                    if token.is_cancelled()
                        || clock.has_changed().is_err()
                        || Instant::now() >= *clock.borrow()
                    {
                        return Err(DesktopError::Cancelled);
                    }
                    policy
                        .track_entry(
                            binding.reference,
                            pin.evidence.foreground.clone(),
                            <dyn DesktopBackend>::with_regions(
                                &policy.regions,
                                driver.press_group(group, pin, token),
                            ),
                        )
                        .await
                };
                #[cfg(target_os = "macos")]
                let mut down = crate::desktop::macos::protected::spawn_press(entry, press);
                #[cfg(not(target_os = "macos"))]
                let mut down = tokio::spawn(press);
                let result = tokio::select! {
                    biased;
                    _ = &mut end => None,
                    reply = &mut down => Some(reply),
                };
                match result {
                    Some(Ok(Ok(()))) => {
                        *a.phase.lock().unwrap() = HoldState::Held;
                        a.mark(id, Dispatched);
                        failed = end.await;
                    }
                    Some(Ok(Err(DesktopError::Preflight(code)))) => {
                        failed = true;
                        a.refuse(code);
                        if desktop.held_inputs().is_some_and(|h| !h.clear()) {
                            a.mark(id, Partial);
                        }
                    }
                    other => {
                        failed = true;
                        if other.is_none() {
                            // The Owner callback binds the numbered request, if any.
                            let event = LateProtected {
                                step: a.step.clone(),
                                binding: press_binding,
                                external: None,
                            };
                            let settled = tokio::spawn(late_press(down, event, late_protected));
                            late = Some(Box::pin(async move {
                                let _ = settled.await;
                            }));
                        }
                        a.mark(id, Uncertain);
                    }
                }
            }
            if cleanup {
                *a.phase.lock().unwrap() = HoldState::Releasing;
                a.release.cancel();
                let released = tokio::time::timeout(RELEASE_IO_LIMIT, release(&desktop))
                    .await
                    .unwrap_or(Err(DesktopError::Cancelled));
                if released.is_err() || late.is_some() {
                    failed = true;
                    let mut pending = desktop
                        .held_inputs()
                        .or_else(|| a.progress.lock().unwrap().held.clone())
                        .unwrap_or_default();
                    pending.state = HeldInputState::ReleasePending;
                    if let Some(spec) = &a.hold {
                        pending.unresolved = spec.inputs.edges();
                    }
                    a.finish_release(pending);
                    if released.as_ref().is_err_and(transport_lost) {
                        a.reconciled.notify_one();
                    } else {
                        let desktop = desktop.clone();
                        let attempt = a.clone();
                        tokio::spawn(async move {
                            if let Some(down) = late {
                                down.await;
                            }
                            loop {
                                match retry_release(&desktop).await {
                                    Ok(()) => {
                                        attempt.finish_release(HeldInputs::default());
                                        break;
                                    }
                                    Err(error) if transport_lost(&error) => break,
                                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                                }
                            }
                            attempt.reconciled.notify_one();
                        });
                    }
                } else {
                    a.finish_release(HeldInputs::default());
                }
            }
            let receipt = Receipt {
                observation_id: id,
                started_at,
                completed_at: Instant::now(),
            };
            if failed {
                let (dispatch, code) = {
                    let p = a.progress.lock().unwrap();
                    (p.dispatch, p.refusal)
                };
                if dispatch == NotDispatched {
                    return Err(a.refuse(code.unwrap_or(RefusalCode::InputUnavailable)));
                }
                return Ok(ResultMsg::AppliedUnverified {
                    receipt,
                    reason: "Gesture outcome or input release unverified".into(),
                });
            }
            Ok(work::executed(receipt, None))
        });
        let result = if a.hold.is_some() {
            tokio::select! {
                biased;
                result = &mut worker => result,
                () = self.renew(frame, a, visibility, started_at, hard_end, renewals) => worker.await,
            }
        } else {
            worker.await
        };
        result.map_err(|_| ControlError::Unavailable)?
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn stale_context_and_the_queued_writer_cannot_both_win() {
    use super::{Effect, ProposalOrigin, StepRef};
    use DispatchDisposition::{NotDispatched, Uncertain};

    let observation = ObservationRef {
        surface_id: 1,
        observation_id: 1.try_into().unwrap(),
    };
    let step = StepRef {
        origin: ProposalOrigin {
            session_id: "session".into(),
            epoch: Default::default(),
            turn_id: 1,
            generation_id: 1,
        },
        proposal_id: 1,
        step_index: 0,
    };
    let now = Instant::now();
    let deadline = now + Duration::from_millis(100);
    let attempt = || {
        Attempt::new(
            step.clone(),
            Effect::ExternalInput,
            Default::default(),
            deadline,
        )
    };
    let cancel = CancellationToken::new();
    let write = |a: &Attempt| a.begin_external_write(observation, now, deadline, &cancel);
    // A failed receiver can race the blocking writer without cancelling either token.
    let queued = attempt();
    assert_eq!(
        queued.interrupt_external_write(RefusalCode::StaleContext),
        NotDispatched
    );
    assert!(!write(&queued));
    let started = attempt();
    assert!(write(&started));
    assert_eq!(
        started.interrupt_external_write(RefusalCode::StaleContext),
        Uncertain
    );
    assert_eq!(started.progress.lock().unwrap().refusal, None);
}

#[cfg(test)]
#[tokio::test]
async fn late_protected_keeps_the_brain_step_or_numbered_mcp_request() {
    let binding = crate::desktop::FakeDesktop::new().binding();
    for external in [
        None,
        Some((
            crate::host::ClientId(uuid::Uuid::new_v4()),
            crate::host::RequestId(7),
        )),
    ] {
        let event = LateProtected {
            step: StepRef {
                origin: super::ProposalOrigin {
                    session_id: "old".into(),
                    epoch: super::ExecutionEpoch(2),
                    turn_id: 4,
                    generation_id: 8,
                },
                proposal_id: 3,
                step_index: 0,
            },
            binding,
            external,
        };
        let down = tokio::spawn(async {
            tokio::task::yield_now().await;
            Err(DesktopError::Preflight(RefusalCode::ProtectedEntry))
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        late_press(down, event.clone(), move |report| tx.send(report).unwrap()).await;
        assert_eq!(rx.recv().await, Some(event));
        assert_eq!(rx.recv().await, None);
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn hold_reservation_is_consumed_once_and_cannot_extend_the_grant() {
    let start = Instant::now();
    let grant = start + Duration::from_millis(300);
    let turn = start + Duration::from_secs(2);
    let spec = HoldSpec {
        inputs: HeldGroup::Keys {
            keys: HeldKeys::One(["a".into()]),
            modifier: Some(Modifier::Shift),
        },
        duration_ms: NonZeroU16::new(800).unwrap(),
    };
    assert!(!spec.authorized(250));
    assert!(spec.authorized(1000));
    for ms in [1, 999, 1000, 1001, 3000, 10_000] {
        let mut request = spec.clone();
        request.duration_ms = NonZeroU16::new(ms).unwrap();
        assert!(request.authorized(10_000));
        assert!(!request.authorized(ms - 1));
    }
    assert_eq!(
        spec.hard_end(start, turn, turn, 250),
        start + Duration::from_millis(250)
    );
    let mut over = spec.clone();
    over.duration_ms = NonZeroU16::new(10_001).unwrap();
    assert!(!over.authorized(u16::MAX));
    let task = start + Duration::from_secs(20);
    assert_eq!(
        over.hard_end(start, task, task, u16::MAX),
        start + Duration::from_secs(10)
    );
    assert_eq!(over.hard_end(start, task, turn, u16::MAX), turn);
    let end = spec.hard_end(start, turn.min(grant), turn, 1000);
    assert_eq!(end, grant);
    assert_eq!(
        spec.hard_end(start, turn, turn, 1000),
        start + Duration::from_millis(800)
    );
    let mut attempt = Attempt::new(
        StepRef {
            origin: super::ProposalOrigin {
                session_id: "test".into(),
                epoch: Default::default(),
                turn_id: 1,
                generation_id: 1,
            },
            proposal_id: 1,
            step_index: 0,
        },
        super::Effect::DesktopInput,
        Default::default(),
        grant,
    );
    attempt.hold = Some(spec);
    assert!(attempt.begin_press(end).is_err());
    *attempt.phase.lock().unwrap() = HoldState::Reserved;
    attempt.begin_press(end).unwrap();
    assert_eq!(
        attempt
            .progress
            .lock()
            .unwrap()
            .held
            .as_ref()
            .unwrap()
            .unresolved
            .len(),
        2
    );
    tokio::time::advance(Duration::from_millis(200)).await;
    assert!(
        attempt
            .begin_press(Instant::now() + Duration::from_millis(500))
            .is_err()
    );
    assert_eq!(attempt.deadline, end);
    attempt.release.cancel();
    assert!(attempt.begin_press(end).is_err());
    assert!(
        serde_json::from_str::<crate::host::ExternalAction>(
            r#"{"renew_hold":{"duration_ms":500}}"#
        )
        .is_err()
    );
}

#[cfg(test)]
#[tokio::test]
async fn slow_entry_probe_never_starves_hold_lease_and_cancels_when_protected() {
    use crate::desktop::{
        Capabilities, CaptureRequest, DesktopError, InputEvent, Primitive, Receipt, TargetBinding,
        TextEntryEvidence, WindowGeometry, WindowIdentity,
    };
    use crate::models::{Ctx, routing::build_models};
    use futures::stream::BoxStream;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct SlowEntryDesktop {
        inner: Arc<crate::desktop::FakeDesktop>,
        protect_after: usize,
        probes: AtomicUsize,
    }

    impl DesktopBackend for SlowEntryDesktop {
        fn binding(&self) -> crate::surface::SurfaceBinding {
            self.inner.binding()
        }
        fn supports_hold(&self) -> bool {
            true
        }
        fn press_group(
            &self,
            inputs: HeldGroup,
            target: TargetBinding,
            token: CancellationToken,
        ) -> futures::future::BoxFuture<'_, Result<(), DesktopError>> {
            self.inner.press_group(inputs, target, token)
        }
        fn held_inputs(&self) -> Option<HeldInputs> {
            self.inner.held_inputs()
        }
        fn window_identity(&self, frame: &Observation) -> Option<WindowIdentity> {
            self.inner.window_identity(frame)
        }
        fn window_geometry(&self, observation_id: u64) -> Option<WindowGeometry> {
            self.inner.window_geometry(observation_id)
        }
        fn preflight<'a>(
            &'a self,
            target: &'a TargetBinding,
        ) -> futures::future::BoxFuture<'a, crate::desktop::CheckResult> {
            self.inner.preflight(target)
        }
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> futures::future::BoxFuture<'_, Result<Observation, DesktopError>> {
            self.inner.observe(request)
        }
        fn apply(
            &self,
            observation_id: u64,
            primitive: Primitive,
            cancellation_token: CancellationToken,
        ) -> futures::future::BoxFuture<'_, Result<Receipt, DesktopError>> {
            self.inner
                .apply(observation_id, primitive, cancellation_token)
        }
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.inner.events()
        }
        fn text_entry_evidence(
            &self,
        ) -> futures::future::BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
            let n = self.probes.fetch_add(1, Ordering::Relaxed) + 1;
            let protect = n >= self.protect_after;
            Box::pin(async move {
                // Exceeds HOLD_LEASE_TTL (60 ms) to mimic slow AT-SPI/UIA/AX walks.
                tokio::time::sleep(Duration::from_millis(120)).await;
                let state = if protect {
                    TextEntryEvidence::Protected
                } else {
                    TextEntryEvidence::Clear
                };
                Ok(state)
            })
        }
        fn release_all_inputs(&self) -> futures::future::BoxFuture<'_, Result<(), DesktopError>> {
            self.inner.release_all_inputs()
        }
        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }
    }

    for (protect_after, expect_protected) in [(usize::MAX, false), (2, true)] {
        let fake = Arc::new(crate::desktop::FakeDesktop::new());
        fake.set_active_window(Some(crate::desktop::WindowInfo {
            id: "1".into(),
            title: "HoldWin".into(),
            app: Some("Demo".into()),
            editable: None,
            bounds: Some(crate::desktop::Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            }),
        }));
        let desktop = Arc::new(SlowEntryDesktop {
            inner: fake.clone(),
            protect_after,
            probes: AtomicUsize::new(0),
        });
        let frame = desktop.observe(CaptureRequest::default()).await.unwrap();
        let models = build_models(&Default::default()).unwrap();
        let config = super::ControlConfig::default();
        let policy = Arc::new(super::execution::Policy::new(&config, desktop.as_ref()));
        let spec = HoldSpec {
            inputs: HeldGroup::Keys {
                keys: HeldKeys::One(["space".into()]),
                modifier: None,
            },
            duration_ms: NonZeroU16::new(300).unwrap(),
        };
        let origin = super::ProposalOrigin {
            session_id: "hold-slow-probe".into(),
            epoch: super::ExecutionEpoch(1),
            turn_id: 1,
            generation_id: 1,
        };
        let step = StepRef {
            origin: origin.clone(),
            proposal_id: 1,
            step_index: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut attempt = Attempt::new(
            step.clone(),
            super::Effect::DesktopInput,
            Default::default(),
            deadline,
        );
        attempt.hold = Some(spec.clone());
        let attempt = Arc::new(attempt);
        let work = Work {
            ctx: Ctx {
                budget: None,
                memory: Default::default(),
                task_kind: super::TaskKind::Run,
                command_origin: None,
                session_id: origin.session_id.clone(),
                generation_id: origin.generation_id,
                deadline,
                cancellation_token: CancellationToken::new(),
            },
            attempt: Some(attempt.clone()),
            binding: desktop.binding(),
            topology: 0,
            semantic: None,
            policy,
            pacing: super::ActionPacing::Fast,
            options: super::SubmitOptions::default(),
            entry: Some(TextEntryEvidence::Clear),
            desktop: desktop.clone(),
            verify: models.verify,
            motor: models.motor,
            decider: models.decider,
            decider_calls_saved: 0,
            continuous: false,
            marker: None,
            location: None,
            overlay: Arc::new(crate::overlay::FakeOverlay::new()),
            capture_request: CaptureRequest::default(),
            office_target: None,
            capture_failed: AtomicBool::new(false),
            client_frame: false,
            last: Some(frame.clone()),
        };
        let decision = work
            .evaluate_action(&frame, super::policy::PolicyAction::Hold(spec), None)
            .await
            .unwrap();
        assert_eq!(decision, super::policy::BoundaryDecision::Allow);
        *attempt.phase.lock().unwrap() = HoldState::Reserved;
        let start = Instant::now();
        let result = work.fixed_gesture(&frame, &attempt, |_| {}).await.unwrap();
        let elapsed = start.elapsed();
        assert!(fake.held_inputs().unwrap().clear());
        if expect_protected {
            assert_eq!(
                attempt.progress.lock().unwrap().refusal,
                Some(RefusalCode::ProtectedEntry)
            );
            assert!(
                matches!(result, ResultMsg::AppliedUnverified { .. })
                    || matches!(result, ResultMsg::Failed(_))
            );
            let follow_attempt = Arc::new(Attempt::new(
                StepRef {
                    proposal_id: 2,
                    ..step
                },
                super::Effect::DesktopInput,
                Default::default(),
                deadline,
            ));
            let follow_work = Work {
                attempt: Some(follow_attempt),
                entry: Some(TextEntryEvidence::Unavailable),
                ctx: work.ctx.clone(),
                binding: work.binding,
                topology: work.topology,
                semantic: None,
                policy: work.policy.clone(),
                pacing: work.pacing,
                options: work.options,
                desktop: work.desktop.clone(),
                verify: work.verify.clone(),
                motor: work.motor.clone(),
                decider: work.decider.clone(),
                decider_calls_saved: 0,
                continuous: false,
                marker: None,
                location: None,
                overlay: work.overlay.clone(),
                capture_request: CaptureRequest::default(),
                office_target: None,
                capture_failed: AtomicBool::new(false),
                client_frame: false,
                last: Some(frame.clone()),
            };
            let follow = follow_work
                .evaluate_action(
                    &frame,
                    super::policy::PolicyAction::Native(super::ResolvedStep::Text("secret".into())),
                    None,
                )
                .await;
            assert!(
                matches!(follow, Err(ControlError::InvalidRequest(ref code)) if code == "protected_entry"),
                "expected protected_entry refusal, got {follow:?}"
            );
        } else {
            assert!(
                elapsed >= Duration::from_millis(280),
                "hold ended early: {elapsed:?}, result={result:?}"
            );
            assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
        }
    }
}
