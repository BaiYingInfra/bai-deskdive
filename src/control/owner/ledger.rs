//! Commit facts at the Owner boundary. Context eviction and subscriber loss never own receipts.
use super::*;
use crate::context::TaskRecord;
use crate::desktop::{
    EntryEvidence, EntryPlatform, EntrySource, EntryState, InterventionSource, ObservationRef,
    ObservationStamp, WindowIdentity,
    index::{ObservationScope, Publication},
};

use crate::host::{ObservationAccess, observation::ProtectionLedger};

fn same_window_compatible(a: &WindowIdentity, b: &WindowIdentity) -> bool {
    a.id == b.id
        && a.app == b.app
        && (a.process_id.is_none() || b.process_id.is_none() || a.process_id == b.process_id)
        && (a.lifetime.is_none() || b.lifetime.is_none() || a.lifetime == b.lifetime)
}

impl ProtectionLedger {
    pub(crate) fn trusted_source(desktop: Option<&dyn DesktopBackend>) -> EntrySource {
        match desktop
            .and_then(|d| d.capabilities().intervention)
            .map(|c| c.source)
        {
            Some(InterventionSource::Win32LowLevelHook) => EntrySource::Uia,
            Some(InterventionSource::QuartzEventTap) => EntrySource::Ax,
            _ => match EntryPlatform::default() {
                EntryPlatform::Windows => EntrySource::Uia,
                EntryPlatform::MacOs => EntrySource::Ax,
                EntryPlatform::Linux => EntrySource::AtSpi,
            },
        }
    }

    fn focus(&mut self, binding: SurfaceBindingRef, window: &WindowIdentity) {
        if let Some((b, prev)) = &mut self.foreground {
            if *b == binding && same_window_compatible(prev, window) {
                prev.process_id = prev.process_id.or(window.process_id);
                if prev.lifetime.is_none() {
                    prev.lifetime.clone_from(&window.lifetime);
                }
                return;
            }
            self.focus_generation += 1;
            // Only a verified focus change ends anonymous isolation. Resume
            // and execution-generation changes do not establish new focus.
            self.targets
                .retain(|(b, window, _)| *b != binding || window.is_some());
        }
        self.foreground = Some((binding, window.clone()));
    }

    fn protected(&self, binding: SurfaceBindingRef, window: Option<&WindowIdentity>) -> bool {
        self.targets.iter().any(|(b, target, _)| {
            *b == binding
                && target
                    .as_ref()
                    .zip(window)
                    .is_none_or(|(t, w)| same_window_compatible(t, w))
        })
    }

    pub(crate) fn admit(
        &mut self,
        binding: SurfaceBindingRef,
        visibility_revision: u64,
        foreground: Option<&WindowIdentity>,
        evidence: Option<&EntryEvidence>,
        trusted: EntrySource,
    ) -> Option<AdmissionStamp> {
        let foreground = foreground.filter(|w| !w.id.trim().is_empty());
        if let Some(window) = foreground {
            self.focus(binding, window);
        }
        if let Some(entry) = evidence {
            let window = entry.window.as_ref().filter(|w| !w.id.trim().is_empty());
            let index = self
                .targets
                .iter()
                .position(|(b, w, _)| *b == binding && w.as_ref() == window);
            let sample = entry.sample;
            if sample.state == EntryState::Protected {
                let mut sampled_mono_us = sample.sampled_mono_us;
                if let Some(i) = index {
                    if let ProtectionState::Protected {
                        sampled_mono_us: old,
                    } = self.targets[i].2
                    {
                        sampled_mono_us = sampled_mono_us.max(old);
                    }
                    self.targets[i].2 = ProtectionState::Protected { sampled_mono_us };
                } else {
                    self.targets.push((
                        binding,
                        window.cloned(),
                        ProtectionState::Protected { sampled_mono_us },
                    ));
                }
                self.revision += 1;
                return None;
            }
            if sample.state == EntryState::Clear
                && sample.reason.is_none()
                && sample.source == trusted
                && window.is_some()
                && window == foreground
                && let Some(i) = index
                && let ProtectionState::Protected { sampled_mono_us } = self.targets[i].2
                && sample.sampled_mono_us > sampled_mono_us
            {
                self.targets.swap_remove(i);
                self.revision += 1;
            }
        }
        (!self.protected(binding, foreground)).then_some(AdmissionStamp {
            binding,
            visibility_revision,
            protection_revision: self.revision,
            focus_generation: self.focus_generation,
        })
    }
}

// Owner and its LocalHost clones share exactly one image delivery gate.
// Use its weak identity so native bindings with identical IDs in separate
// Owners never share evidence, and a host reconnect cannot reset a latch.
type DeliveryGate = tokio::sync::RwLock<()>;
static PROTECTION: Mutex<Vec<(std::sync::Weak<DeliveryGate>, ProtectionLedger)>> =
    Mutex::new(Vec::new());

fn with_protection<T>(gate: &Arc<DeliveryGate>, f: impl FnOnce(&mut ProtectionLedger) -> T) -> T {
    let mut live = PROTECTION.lock().unwrap();
    live.retain(|(key, _)| key.strong_count() != 0);
    let key = Arc::downgrade(gate);
    if let Some((_, ledger)) = live.iter_mut().find(|(k, _)| k.ptr_eq(&key)) {
        return f(ledger);
    }
    let mut ledger = ProtectionLedger::default();
    let result = f(&mut ledger);
    live.push((key, ledger));
    result
}

impl ControlHandle {
    pub(crate) fn image_admission_current(&self, stamp: AdmissionStamp) -> bool {
        with_protection(&self.image_responses, |ledger| {
            ledger.revision == stamp.protection_revision
                && ledger.focus_generation == stamp.focus_generation
        })
    }

    pub(crate) fn image_admission(
        &self,
        access: &ObservationAccess,
        foreground: Option<&WindowIdentity>,
        evidence: Option<&EntryEvidence>,
        trusted: EntrySource,
    ) -> Option<AdmissionStamp> {
        with_protection(&self.image_responses, |ledger| {
            ledger.admit(
                access.binding.reference,
                access.visibility_revision,
                foreground,
                evidence,
                trusted,
            )
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingReceipt {
    actuation: ActuationSettled,
    verification: VerificationDisposition,
}

impl PendingReceipt {
    fn needs_observation(&self) -> bool {
        use DispatchDisposition::*;
        use VerificationDisposition as V;
        matches!(
            (self.actuation.dispatch, self.verification),
            (Partial | Uncertain, _) | (Dispatched, V::Uncertain | V::Unavailable)
        )
    }
}

impl Owner {
    pub(super) fn emit(&mut self, fact: SessionFact) {
        self.stream.emit(self.authority.epoch(), fact);
    }

    pub(super) fn reference(&self, id: u64) -> Option<ObservationRef> {
        Some(ObservationRef {
            surface_id: self.binding.reference.surface_id,
            observation_id: id.try_into().ok()?,
        })
    }

    pub(super) fn scope(&self) -> ObservationScope<'_> {
        ObservationScope {
            instance_id: self.index.instance_id,
            session_id: &self.status.session_id,
            binding: self.binding.reference,
        }
    }

    pub(super) fn publish_observation(&mut self, frame: &Observation, client_frame: bool) {
        let Some(observation) = self.reference(frame.observation_id) else {
            return;
        };
        if self.index.lookup(self.scope(), observation).is_ok() {
            return;
        }
        let identity = self.desktop.window_identity(frame);
        let protected = with_protection(&self.image_responses, |ledger| {
            if let Some(window) = identity.as_ref().filter(|w| !w.id.trim().is_empty()) {
                ledger.focus(self.binding.reference, window);
            }
            ledger.protected(self.binding.reference, identity.as_ref())
                || (self.protected_input && ledger.revision == 0)
        });
        if protected || self.protected_input && self.resume_gate != ResumeGate::Ordinary {
            self.protected_input = true;
            self.stream.set_protected_input(true);
            self.context.clear_screen();
            self.revoke_visual_history();
            return;
        }
        if self.protected_input {
            if identity.is_none() {
                return;
            }
            self.protected_input = false;
            self.stream.set_protected_input(false);
            self.remote.policy_reason = None;
        }
        if !self.monitors.is_empty() && self.monitors != frame.monitors {
            self.topology += 1;
            self.context.clear_screen();
            self.remote.semantic = None;
            let had_hint = self.remote.hint.is_some();
            self.retire_pointing();
            if had_hint {
                self.hint_repaint = Some(self.paint_pointing());
            }
        }
        self.monitors.clone_from(&frame.monitors);
        let scope = ObservationScope {
            instance_id: self.index.instance_id,
            session_id: &self.status.session_id,
            binding: self.binding.reference,
        };
        let stamp = ObservationStamp {
            observation,
            acquired_at: frame.captured_at,
            bounds: frame.bounds,
            raster: self
                .desktop
                .external()
                .and_then(|(_, adapter)| adapter.source_raster(frame.observation_id))
                .unwrap_or_else(|| frame.frame.dimensions()),
            topology_revision: self.topology,
            layout_revision: self
                .desktop
                .layout_revision(frame.observation_id)
                .unwrap_or(self.topology),
            source_revision: self.desktop.source_revision(frame.observation_id),
            scene_revision: self.status.scene_revision,
        };
        if self
            .index
            .publish(scope, Publication::Capture(stamp))
            .is_ok()
        {
            if self.desktop.binding() != self.binding {
                self.context.clear_screen();
                self.revoke_visual_history();
            } else if !client_frame {
                self.visual_history.record(
                    self.binding.reference,
                    crate::models::exchange::FrameView::Clean,
                    frame,
                );
                // A client-only capture cannot supply a different monitor's
                // foreground metadata to a running Brain exchange.
                let app = identity
                    .as_ref()
                    .and_then(|w| w.app.as_deref())
                    .filter(|app| {
                        self.binding.kind == SurfaceKind::Native
                            && !crate::desktop::semantic::app_excluded(
                                &self.config.privacy.excluded_apps,
                                || Some(*app),
                            )
                            && self.policy.permits_app(app)
                    });
                self.context.observe_screen(
                    observation,
                    self.status.scene_revision,
                    app,
                    self.reconcile_after
                        .is_none_or(|at| frame.captured_at >= at)
                        && (self.binding.kind == SurfaceKind::Native
                            || frame.captured_at.elapsed() <= execution::EXTERNAL_EVIDENCE_MAX_AGE),
                );
            }
            // Only a new foreground sample taken after both dispatch and
            // cleanup can establish the baseline for a new admission.
            if self.held.clear()
                && self.holding.is_none()
                && self
                    .reconcile_after
                    .is_some_and(|at| frame.captured_at >= at)
                && self.desktop.binding() == self.binding
            {
                // A new baseline supersedes outstanding evidence. It does not
                // revise the original dispatch or verification verdict.
                self.unresolved.retain(|r| !r.needs_observation());
                self.reconcile_after = None;
            }
            self.emit(SessionFact::ObservationPublished {
                observation,
                after_resume_of: None,
            });
            if let Some(started_ns) = self.clock.at_ns(frame.captured_at) {
                self.emit_timeline(ControlTimelineEvent::ObservationCaptured {
                    observation_id: frame.observation_id,
                    started_ns: self.clock.recording_ns(started_ns),
                });
            }
        }
    }

    // A native refusal can complete before a policy request is bound. Record
    // its probe identity while it is still available, before retiring the frame.
    pub(super) fn latch_handoff(&self, sampled: Option<&WindowIdentity>) {
        let binding = self.binding.reference;
        let trusted = ProtectionLedger::trusted_source(Some(self.desktop.as_ref()));
        with_protection(&self.image_responses, |ledger| {
            if sampled.is_none() {
                // A late or repeated refusal must not add an anonymous latch
                // on top of the protection already recorded for this focus.
                let foreground = ledger
                    .foreground
                    .as_ref()
                    .filter(|(b, _)| *b == binding)
                    .map(|(_, w)| w);
                if ledger.protected(binding, foreground) {
                    return;
                }
            }
            let entry = EntryEvidence {
                window: sampled.cloned(),
                sample: EntryEvidenceRef {
                    source: trusted,
                    state: EntryState::Protected,
                    reason: None,
                    sampled_mono_us: self.started.elapsed().as_micros() as u64,
                },
            };
            ledger.admit(binding, 0, sampled, Some(&entry), trusted);
        });
    }

    pub(super) fn interrupted(&mut self, kind: InterventionKind) {
        self.context.clear_screen();
        let prior_observation = self
            .local_observation_id()
            .and_then(|id| self.reference(id));
        self.emit(SessionFact::Intervention {
            kind,
            prior_observation,
            interrupted_origin: self.turn.as_ref().map(|t| t.origin.clone()),
        });
    }

    pub(super) fn open_attempt(&mut self, reply: &Destination, update: &Update) {
        let mut effect = effect(update);
        if !effect.requires_execution_authority() || self.config.task_kind == TaskKind::Plan {
            return;
        }
        if self.binding.kind != SurfaceKind::Native && effect.is_actuation() {
            effect = Effect::ExternalInput;
        }
        let (proposal_id, step_index) = if let Some(run) = &self.block {
            (run.proposal_id, run.index())
        } else {
            self.next_proposal += 1;
            (self.next_proposal, 0)
        };
        let step = StepRef {
            origin: reply.origin.clone(),
            proposal_id,
            step_index,
        };
        let evidence = EvidenceRefs {
            proposed_from: if reply.local() {
                self.local_observation_id()
            } else {
                reply
                    .source
                    .as_ref()
                    .map(|frame| frame.observation_id)
                    .or(self.status.observation_id)
            }
            .and_then(|id| self.reference(id)),
            ..Default::default()
        };
        let mut deadline = Instant::now() + self.config.model_timeout;
        if let Some(end) = self.turn.as_ref().unwrap().deadline {
            deadline = deadline.min(end);
        }
        if let Some(scope) = self.workflow() {
            deadline = deadline.min(scope.deadline);
        }
        if let Some(expiry) = self.authority.expires_at() {
            deadline = deadline.min(expiry.into());
        }
        self.turn.as_mut().unwrap().deadlines.action_end = Some(deadline);
        let mut attempt = Attempt::new(step.clone(), effect, evidence, deadline);
        // Keep the same tree even if another client reads a snapshot.
        if update.node_ids().next().is_some() {
            attempt.semantic = self
                .remote
                .semantic
                .as_ref()
                .filter(|binding| {
                    !reply.external
                        || self
                            .remote
                            .inflight
                            .as_ref()
                            .is_some_and(|m| m.client == binding.source.client)
                })
                .cloned();
        }
        if reply.external
            && let Some(mutation) = &self.remote.inflight
        {
            attempt.hold.clone_from(&mutation.hold);
            self.remote.registry.settle(
                mutation.client,
                mutation.id,
                crate::host::RequestState::InFlight(step.clone()),
            );
        }
        if let Some(spec) = reply.brain_hold.as_deref() {
            attempt.hold = Some(spec.clone());
        }
        if attempt.hold.is_some() {
            // Bind the DOWN token to this generation before the admission job
            // yields. Scoped Release may cancel the child without retiring the task.
            attempt.release = self.token.child_token();
        }
        let sensitive = gate::protected_entry(update)
            || matches!(update, Update::SemanticAction { .. })
            || update.node_ids().next().is_some();
        attempt.progress.get_mut().unwrap().defer_proposal = sensitive;
        if !self.protected_input {
            self.remote.policy_reason = None;
        }
        self.attempt = Some(Arc::new(attempt));
        self.context.record_task(TaskRecord {
            evidence,
            ..TaskRecord::new(step.clone(), effect)
        });
        if !sensitive {
            self.emit(SessionFact::ActionProposed {
                step,
                effect,
                evidence,
            });
        }
    }

    // A grant may be returned without a generation change. Fence its press
    // immediately, including while a renewal probe is suspended.
    pub(super) fn check_hold_authority(&self) {
        let Some(a) = self
            .attempt
            .as_ref()
            .filter(|a| a.hold.is_some() && !a.release.is_cancelled())
        else {
            return;
        };
        let protected = self.protected_input
            || a.bound.get().is_some_and(|bound| {
                let evidence = &bound.request().target.evidence;
                with_protection(&self.image_responses, |ledger| {
                    ledger.protected(evidence.binding, evidence.foreground.as_ref())
                })
            });
        if protected {
            a.refuse(RefusalCode::ProtectedEntry);
        } else if !self.permits(&a.step.origin)
            || self.invocation_tainted()
            || self.remote.inflight.is_some()
                && (!self.remote.active()
                    || self.authority.current_owner() != Some(GrantOwner::Mcp))
        {
            a.refuse(RefusalCode::StaleContext);
        } else {
            return;
        }
        a.release.cancel();
    }

    pub(super) fn record_policy(&mut self) {
        let Some(a) = self.attempt.clone() else {
            return;
        };
        let (decision, proposed, evidence, refused) = {
            let mut p = a.progress.lock().unwrap();
            let decision = p.decision.take();
            let refused = p.refusal == Some(RefusalCode::ProtectedEntry)
                || decision == Some(BoundaryDecision::Deny(PolicyReason::ProtectedEntry))
                || p.evidence
                    .entry
                    .is_some_and(|entry| entry.state == EntryState::Protected);
            if !refused && decision.is_none() {
                return;
            }
            (
                decision,
                std::mem::take(&mut p.defer_proposal),
                p.evidence,
                refused,
            )
        };
        let request = a.bound.get().map(|bound| bound.request());
        let binding = self.binding.reference;
        let foreground = request
            .and_then(|r| r.target.evidence.foreground.clone())
            .or_else(|| {
                self.client_observation
                    .as_ref()
                    .or(self.last.as_ref())
                    .and_then(|frame| {
                        self.desktop.window_identity(frame).or_else(|| {
                            // The native positive may already have retired the raster.
                            let window = frame.active_window.as_ref()?;
                            with_protection(&self.image_responses, |ledger| {
                                ledger
                                    .foreground
                                    .as_ref()
                                    .filter(|(b, w)| {
                                        *b == binding && w.id == window.id && w.app == window.app
                                    })
                                    .map(|(_, w)| w.clone())
                            })
                        })
                    })
            });
        let trusted = ProtectionLedger::trusted_source(Some(self.desktop.as_ref()));
        let mut entry = request.and_then(|r| r.entry.clone());
        if refused
            && !entry
                .as_ref()
                .is_some_and(|e| e.sample.state == EntryState::Protected)
        {
            // Admission and late native refusals may precede a bound request.
            // Never treat an earlier clear on that request as the final probe.
            entry = Some(EntryEvidence {
                window: foreground.clone(),
                sample: evidence
                    .entry
                    .filter(|e| e.state == EntryState::Protected)
                    .unwrap_or(EntryEvidenceRef {
                        source: trusted,
                        state: EntryState::Protected,
                        reason: None,
                        sampled_mono_us: self.started.elapsed().as_micros() as u64,
                    }),
            });
        }
        if let Some(entry) = entry.as_ref()
            && request.is_none_or(|r| r.target.evidence.binding == binding)
        {
            let cleared = with_protection(&self.image_responses, |ledger| {
                let prior = ledger.revision;
                let admitted = ledger.admit(binding, 0, foreground.as_ref(), Some(entry), trusted);
                prior != ledger.revision && admitted.is_some()
            });
            if cleared {
                self.protected_input = false;
                self.stream.set_protected_input(false);
            }
        }
        if refused || entry.is_some_and(|e| e.sample.state == EntryState::Protected) {
            self.begin_handoff();
            return;
        }
        let Some(decision) = decision else {
            return;
        };
        if proposed {
            self.emit(SessionFact::ActionProposed {
                step: a.step.clone(),
                effect: a.effect,
                evidence,
            });
        }
        self.remote.policy_reason = match decision {
            _ if self.protected_input => {
                Some(PolicyRestriction::Deny(PolicyReason::ProtectedEntry))
            }
            BoundaryDecision::Allow => None,
            BoundaryDecision::Deny(reason) => Some(PolicyRestriction::Deny(reason)),
        };
        self.emit(SessionFact::PolicyEvaluated {
            step: a.step.clone(),
            decision,
            policy_revision: self.policy.gate.revision,
        });
    }

    pub(super) fn released(&mut self, ok: bool) {
        let held = if let Some(pending) = self.desktop.held_inputs().filter(|h| !h.clear()) {
            pending
        } else if ok {
            self.input_window.lock().unwrap().release();
            HeldInputs::default()
        } else {
            let mut held = self.held.clone();
            held.state = if held.clear() {
                HeldInputState::Unknown
            } else {
                HeldInputState::ReleasePending
            };
            held
        };
        self.input_state(held);
    }

    pub(super) fn input_state(&mut self, held: HeldInputs) {
        if self.held != held {
            self.held = held;
            if let Some(step) = self
                .held_step
                .clone()
                .or_else(|| self.attempt.as_ref().map(|a| a.step.clone()))
            {
                if self.held.clear() {
                    // Reconcile only this step's outstanding release. The original
                    // ActuationSettled event remains an immutable historical fact.
                    self.unresolved
                        .retain(|r| r.actuation.step != step || r.needs_observation());
                    if self.reconcile_after.is_some() {
                        self.reconcile_after = Some(Instant::now());
                    }
                }
                self.emit(SessionFact::input_state_changed(step.clone(), &self.held));
                self.held_step = (!self.held.clear()).then_some(step);
            }
        }
    }

    pub(super) fn settle_attempt(&mut self, result: &Result<ResultMsg, ControlError>) {
        use VerificationDisposition as V;
        let Some(a) = self.attempt.take() else { return };
        let p = a.progress.lock().unwrap();
        self.holding = (*a.phase.lock().unwrap() == HoldState::ReleasePending).then(|| a.clone());
        let mut evidence = p.evidence;
        let verification = match result {
            Ok(ResultMsg::Verified(ev)) => {
                evidence.observed_after = self.reference(ev.observation_id);
                match ev.verdict {
                    Verdict::Confirmed { .. } => V::Confirmed,
                    Verdict::Contradicted { .. } => V::Contradicted,
                    Verdict::Uncertain { .. } => V::Uncertain,
                }
            }
            Ok(ResultMsg::AppliedUnverified { .. }) if evidence.observed_after.is_some() => {
                V::Uncertain
            }
            Ok(ResultMsg::AppliedUnverified { .. }) => V::Unavailable,
            _ => V::NotRequested,
        };
        if p.held.as_ref().is_some_and(|h| !h.clear()) || !self.held.clear() {
            self.held_step = Some(a.step.clone());
        }
        if let Some(held) = &p.held {
            self.input_state(held.clone());
        } else if let Some(held) = self.desktop.held_inputs().filter(|held| !held.clear()) {
            self.input_state(held);
        }
        let refusal = p.refusal.or(match result {
            Err(ControlError::Desktop(DesktopError::Preflight(code))) => Some(*code),
            Ok(ResultMsg::Failed(s)) if s == crate::ui_copy::ERR_REVIEW_UNAVAILABLE => {
                Some(RefusalCode::ConfirmationUnavailable)
            }
            Err(ControlError::ReviewRejected(_)) => Some(RefusalCode::StaleTarget),
            _ => None,
        });
        if let Some(mutation) = &mut self.remote.inflight {
            // Keep the submitted receipt (or the more specific failure detail)
            // when a plain refusal would discard evidence from the input edge.
            mutation.incomplete = matches!(
                p.dispatch,
                DispatchDisposition::Partial | DispatchDisposition::Uncertain
            );
            mutation.refusal = refusal.filter(|&code| {
                self.block.is_some()
                    || (!mutation.incomplete && a.refusal_detail(code) == code.label())
            });
        }
        let step = a.step.clone();
        let receipt = ActuationSettled {
            step: step.clone(),
            effect: a.effect,
            evidence: EvidenceRefs {
                observed_after: None,
                ..evidence
            },
            dispatch: p.dispatch,
            adapter_received: p.received,
            application: p.application,
            held_inputs: self.held.clone(),
        };
        self.context.record_task(TaskRecord {
            step: step.clone(),
            effect: a.effect,
            dispatch: Some(receipt.dispatch),
            verification: Some(verification),
            evidence,
            refusal,
        });
        self.emit(SessionFact::actuation(&receipt, refusal));
        if receipt.dispatch != DispatchDisposition::NotDispatched {
            // Correlate both events with the source. Settlement time includes
            // capture and verification latency and cannot represent either edge.
            let first = self.input_window.lock().unwrap().first.take().or_else(|| {
                // Background providers return a receipt directly from the press.
                if matches!(
                    a.bound.get().map(|b| &b.request().action),
                    Some(policy::PolicyAction::PressButton { .. })
                ) && let Ok(ResultMsg::AppliedUnverified { receipt, .. }) = result
                {
                    return Some(*receipt);
                }
                None
            });
            if let Some(edge) = first
                && evidence.dispatched_against.is_some()
                && let Some(sent) = self.clock.at_ns(edge.started_at)
            {
                let observation_id = edge.observation_id;
                self.emit_timeline(ControlTimelineEvent::ActionDispatched {
                    step: step.clone(),
                    observation_id,
                    at_ns: self.clock.recording_ns(sent),
                });
                let observed_move = self.active_step.as_ref().and_then(Step::observed_move);
                if let Some(after) = self.client_observation.as_ref().or(self.last.as_ref())
                    && receipt.dispatch == DispatchDisposition::Dispatched
                    && ((verification == V::Confirmed
                        && self.reference(after.observation_id) == evidence.observed_after)
                        || (matches!(result, Ok(ResultMsg::Executed { .. }))
                            && observed_move == Some(after.observation_id)))
                    && after.observation_id != observation_id
                    && after.captured_at >= edge.completed_at
                    && let Some(at) = self.clock.at_ns(after.captured_at)
                {
                    if observed_move.is_some()
                        && let Some(task) = &mut self.turn
                    {
                        task.verified_progress();
                    }
                    self.emit_timeline(ControlTimelineEvent::FirstEffect {
                        step: step.clone(),
                        observation_id,
                        at_ns: self.clock.recording_ns(at),
                    });
                }
            }
            self.emit(SessionFact::VerificationSettled {
                step,
                disposition: verification,
                evidence,
            });
        }
        let pending = PendingReceipt {
            actuation: receipt,
            verification,
        };
        let completed = match result {
            Ok(ResultMsg::AppliedUnverified { receipt, .. })
                if p.dispatch == DispatchDisposition::Dispatched =>
            {
                Some(receipt.completed_at)
            }
            _ => None,
        };
        let verified_refreshed = match result {
            Ok(ResultMsg::Verified(ev)) if p.dispatch == DispatchDisposition::Dispatched => {
                matches!(
                    (evidence.dispatched_against, evidence.observed_after),
                    (Some(before), Some(after)) if before != after
                ) && self
                    .client_observation
                    .as_ref()
                    .or(self.last.as_ref())
                    .is_some_and(|frame| frame.observation_id == ev.observation_id)
            }
            _ => false,
        };
        let refreshed = self.held.clear()
            && self.holding.is_none()
            && self.desktop.binding() == self.binding
            && (verified_refreshed
                || completed.is_some_and(|at| {
                    self.client_observation
                        .as_ref()
                        .or(self.last.as_ref())
                        .is_some_and(|frame| {
                            frame.captured_at >= at
                                && self.reference(frame.observation_id)
                                    != evidence.dispatched_against
                        })
                }));
        let needs_observation = pending.needs_observation() && !refreshed;
        if needs_observation {
            self.reconcile_after = Some(completed.unwrap_or_else(Instant::now));
        }
        if needs_observation || !pending.actuation.held_inputs.clear() {
            self.unresolved.push(pending);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{MemoryRevision, MemorySnapshot},
        models::routing::{RoutingConfig, build_models},
        session_events::SessionEventStream,
    };

    fn test_owner() -> Owner {
        let mut cfg = ControlConfig::default();
        cfg.session_events.enabled = true;
        Owner::new(
            cfg,
            Arc::new(crate::desktop::FakeDesktop::new()),
            Arc::new(crate::overlay::FakeOverlay::new()),
            None,
            build_models(&RoutingConfig::default()).unwrap(),
            ControlRuntime::default(),
        )
    }

    fn identity(id: &str) -> WindowIdentity {
        WindowIdentity {
            id: id.into(),
            app: Some("editor".into()),
            process_id: Some(1),
            lifetime: None,
        }
    }

    const BINDING: SurfaceBindingRef = SurfaceBindingRef {
        surface_id: 1,
        binding_generation: 1,
    };

    fn desk_window(process_id: Option<u32>) -> WindowIdentity {
        WindowIdentity {
            id: "91".into(),
            app: Some("org.example.Desk".into()),
            process_id,
            lifetime: None,
        }
    }

    #[test]
    fn partial_capture_preserves_process_across_admissions() {
        let mut ledger = ProtectionLedger::default();
        let full = desk_window(Some(42));
        let partial = desk_window(None);
        let stamp = ledger
            .admit(BINDING, 1, Some(&full), None, EntrySource::Ax)
            .unwrap();
        ledger.focus(BINDING, &partial);
        assert_eq!(ledger.foreground.as_ref().unwrap().1, full);
        assert_eq!(
            ledger.admit(BINDING, 1, Some(&full), None, EntrySource::Ax),
            Some(stamp)
        );
        assert_eq!(ledger.focus_generation, 0);

        ledger.focus(BINDING, &partial);
        let other = desk_window(Some(99));
        ledger.focus(BINDING, &other);
        assert_eq!(ledger.focus_generation, 1);
        assert_eq!(ledger.foreground, Some((BINDING, other)));
    }

    #[test]
    fn focus_keeps_new_lifetime_and_detects_identity_conflicts() {
        let full = WindowIdentity {
            lifetime: Some("first".into()),
            ..desk_window(Some(42))
        };
        for other in [
            WindowIdentity {
                id: "92".into(),
                ..full.clone()
            },
            WindowIdentity {
                app: None,
                ..full.clone()
            },
            WindowIdentity {
                lifetime: Some("second".into()),
                ..full.clone()
            },
        ] {
            let mut ledger = ProtectionLedger::default();
            ledger.focus(BINDING, &desk_window(None));
            ledger.focus(BINDING, &full);
            ledger.focus(BINDING, &desk_window(None));
            assert_eq!(ledger.foreground.as_ref().unwrap().1, full);
            assert_eq!(ledger.focus_generation, 0);
            ledger.focus(BINDING, &other);
            assert_eq!(ledger.focus_generation, 1);
            assert_eq!(ledger.foreground, Some((BINDING, other)));
        }
    }

    #[test]
    fn partial_identity_blocks_capture_but_cannot_clear_a_process_latch() {
        let mut ledger = ProtectionLedger::default();
        let full = desk_window(Some(42));
        let partial = desk_window(None);
        let trusted = EntrySource::Ax;
        let mut entry = EntryEvidence {
            window: Some(full.clone()),
            sample: EntryEvidenceRef {
                source: trusted,
                state: EntryState::Protected,
                reason: None,
                sampled_mono_us: 10,
            },
        };
        let admit = |ledger: &mut ProtectionLedger, entry: &EntryEvidence| {
            ledger.admit(BINDING, 1, entry.window.as_ref(), Some(entry), trusted)
        };
        assert!(admit(&mut ledger, &entry).is_none());
        assert!(ledger.protected(BINDING, Some(&partial)));
        assert!(!ledger.protected(BINDING, Some(&desk_window(Some(99)))));
        entry.sample.state = EntryState::Clear;
        entry.sample.sampled_mono_us = 11;
        entry.window = Some(partial.clone());
        assert!(admit(&mut ledger, &entry).is_none());
        assert!(ledger.protected(BINDING, Some(&full)));
        entry.window = Some(full);
        assert!(admit(&mut ledger, &entry).is_some());
        assert!(!ledger.protected(BINDING, Some(&partial)));
    }

    #[test]
    fn latch_requires_newer_trusted_clear_on_the_same_binding_and_window() {
        let binding = SurfaceBindingRef {
            surface_id: 1,
            binding_generation: 2,
        };
        let other = SurfaceBindingRef {
            binding_generation: 3,
            ..binding
        };
        let a = identity("a");
        let b = identity("b");
        let mut ledger = ProtectionLedger::default();
        let mut entry = EntryEvidence {
            window: Some(a.clone()),
            sample: EntryEvidenceRef {
                source: EntrySource::AtSpi,
                state: EntryState::Protected,
                reason: None,
                sampled_mono_us: 10,
            },
        };
        let mut admit = |binding, window: &WindowIdentity, entry: Option<&EntryEvidence>| {
            ledger.admit(binding, 7, Some(window), entry, EntrySource::AtSpi)
        };
        assert!(admit(binding, &a, Some(&entry)).is_none());
        assert!(admit(binding, &a, None).is_none());
        for state in [
            EntryState::Unavailable,
            EntryState::UnknownFocus,
            EntryState::Clear,
        ] {
            entry.sample.state = state;
            entry.sample.sampled_mono_us = 10;
            assert!(admit(binding, &a, Some(&entry)).is_none());
        }
        entry.sample.sampled_mono_us = 9;
        assert!(admit(binding, &a, Some(&entry)).is_none());
        entry.sample.sampled_mono_us = 11;
        entry.sample.reason = Some(crate::desktop::EntryReason::Timeout);
        assert!(admit(binding, &a, Some(&entry)).is_none());
        entry.sample.reason = None;
        entry.sample.source = EntrySource::Uia;
        assert!(admit(binding, &a, Some(&entry)).is_none());
        entry.sample.source = EntrySource::AtSpi;
        assert!(admit(other, &a, Some(&entry)).is_some());
        entry.window = Some(b.clone());
        assert!(admit(binding, &a, Some(&entry)).is_none());
        assert!(admit(binding, &b, Some(&entry)).is_some());
        assert!(admit(binding, &a, None).is_none());
        entry.window = Some(a.clone());
        let stamp = admit(binding, &a, Some(&entry)).unwrap();
        assert_eq!(stamp.visibility_revision, 7);
        assert_eq!(stamp.protection_revision, 2);
    }

    #[test]
    fn anonymous_protection_is_scoped_to_the_uninterrupted_focus() {
        let binding = BINDING;
        let mut ledger = ProtectionLedger::default();
        let trusted = EntrySource::Ax;
        let a = desk_window(Some(42));
        let entry = EntryEvidence {
            window: None,
            sample: EntryEvidenceRef {
                source: EntrySource::SecureInput,
                state: EntryState::Protected,
                reason: None,
                sampled_mono_us: 5,
            },
        };
        assert!(
            ledger
                .admit(binding, 1, Some(&a), Some(&entry), trusted)
                .is_none()
        );
        assert!(ledger.admit(binding, 2, Some(&a), None, trusted).is_none());
        ledger.focus(binding, &desk_window(None));
        assert!(ledger.admit(binding, 2, None, None, trusted).is_none());
        let stamp = ledger
            .admit(binding, 2, Some(&identity("b")), None, trusted)
            .unwrap();
        assert_eq!(stamp.focus_generation, 1);
    }

    #[tokio::test]
    async fn handoff_latches_the_sampled_window_before_interruption() {
        let mut owner = test_owner();
        let binding = owner.binding.reference;
        let previous = identity("previous");
        let sampled = identity("sampled");
        with_protection(&owner.image_responses, |ledger| {
            ledger.focus(binding, &previous)
        });
        owner.handoff_for(Some(sampled.clone()));
        owner.begin_handoff();
        with_protection(&owner.image_responses, |ledger| {
            assert!(ledger.protected(binding, Some(&sampled)));
            assert!(!ledger.protected(binding, Some(&previous)));
        });
    }

    #[tokio::test]
    async fn ordinary_allow_does_not_end_protected_handoff() {
        let mut owner = test_owner();
        owner.begin_turn();
        owner.open_attempt(
            &Destination::new(owner.proposal_origin()),
            &Update::Ready(Action::Text("private".into())),
        );
        owner
            .attempt
            .as_ref()
            .unwrap()
            .refuse(RefusalCode::ProtectedEntry);
        owner.record_policy();
        assert!(owner.protected_input);
        owner.attempt = None;
        owner.open_attempt(
            &Destination::new(owner.proposal_origin()),
            &Update::Ready(Action::Key {
                chord: vec!["F2".into()],
            }),
        );
        owner
            .attempt
            .as_ref()
            .unwrap()
            .progress
            .lock()
            .unwrap()
            .decision = Some(BoundaryDecision::Allow);
        owner.record_policy();
        assert!(owner.protected_input);
    }

    #[tokio::test]
    async fn screen_truth_clears_on_capture_failure_redirection_and_protection() {
        let mut owner = test_owner();
        let mut client = owner.client_work();
        client.capture(Default::default()).await.unwrap();
        owner.record_work(&client);
        assert!(
            owner
                .context
                .interactive_projection()
                .screen_truth
                .is_none()
        );
        let mut work = owner.work();
        let frame = work.capture(Default::default()).await.unwrap();
        owner.record_work(&work);
        let screen = |owner: &Owner| owner.context.interactive_projection().screen_truth;
        assert_eq!(screen(&owner).unwrap().app_id.as_deref(), Some("Fake"));

        let mut request = work.capture_request.clone();
        request.monitor_id = Some("missing".into());
        assert!(work.capture(request).await.is_err());
        owner.record_work(&work);
        assert!(screen(&owner).is_none());
        owner.publish_observation(&frame, false);
        assert!(screen(&owner).is_none());

        owner.config.privacy.excluded_apps.push("fake".into());
        let frame = work.capture(Default::default()).await.unwrap();
        owner.publish_observation(&frame, false);
        assert_eq!(screen(&owner).unwrap().app_id, None);
        owner.interrupted(InterventionKind::Superseded {
            reason: SupersessionReason::CommittedRedirect,
            retired_origin: owner.proposal_origin(),
        });
        assert!(screen(&owner).is_none());
        owner.config.privacy.excluded_apps.clear();
        let frame = work.capture(Default::default()).await.unwrap();
        owner.publish_observation(&frame, false);
        assert!(screen(&owner).unwrap().fresh);
        // A capture completed before isolation can still arrive afterwards.
        let pending = work.capture(Default::default()).await.unwrap();
        owner.begin_handoff();
        assert!(screen(&owner).is_none());
        assert!(matches!(
            work.capture(Default::default()).await,
            Err(ControlError::Model(ModelError::Cancelled))
        ));
        owner.publish_observation(&pending, false);
        assert!(screen(&owner).is_none());
    }

    #[tokio::test]
    async fn only_an_ungrounded_brain_can_recover_without_an_eligible_frame() {
        let mut owner = test_owner();
        let envelope = Envelope {
            session_id: owner.status.session_id.clone(),
            generation_id: owner.status.generation_id,
            scene_revision: owner.status.scene_revision,
            seq: 1,
            command_id: "private".into(),
            observation_id: Some(7),
        };
        for action in [
            Action::Inspect { target: None },
            Action::Wait(Duration::from_millis(1)),
        ] {
            let update = Update::Ready(action);
            assert!(owner.reject(&envelope, &update, true).is_none());
            assert!(owner.reject(&envelope, &update, false).is_some());
            owner.status.observation_id = Some(8);
            assert!(owner.reject(&envelope, &update, true).is_some());
            owner.status.observation_id = None;
        }
        let target = Target::Query("private".into());
        assert!(
            owner
                .reject(
                    &envelope,
                    &Update::Ready(Action::Inspect {
                        target: Some(target.clone())
                    }),
                    true
                )
                .is_some()
        );
        assert!(
            owner
                .reject(&envelope, &Update::Ready(Action::Move { target }), true)
                .is_some()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fresh_observation_retires_unverified_dispatch_without_changing_its_verdict() {
        use VerificationDisposition as V;
        let mut owner = test_owner();
        owner.begin_turn();
        let reader = owner.stream.reader();
        for disposition in [V::Unavailable, V::Uncertain] {
            let before = owner.desktop.observe(Default::default()).await.unwrap();
            let id = before.observation_id;
            owner.open_attempt(
                &Destination::new(owner.proposal_origin()),
                &Update::Ready(Action::Key {
                    chord: vec!["F2".into()],
                }),
            );
            let attempt = owner.attempt.as_ref().unwrap();
            let step = attempt.step.clone();
            attempt.mark(id, DispatchDisposition::Dispatched);
            tokio::time::advance(Duration::from_millis(1)).await;
            let result = if disposition == V::Unavailable {
                attempt.progress.lock().unwrap().held = Some(HeldInputs {
                    state: HeldInputState::ReleasePending,
                    ..Default::default()
                });
                ResultMsg::AppliedUnverified {
                    receipt: Receipt {
                        observation_id: id,
                        started_at: before.captured_at,
                        completed_at: Instant::now(),
                    },
                    reason: "capture failed".into(),
                }
            } else {
                ResultMsg::Verified(Evidence {
                    observation_id: id,
                    verdict: Verdict::Uncertain {
                        reason: "unclear".into(),
                    },
                    elapsed: Duration::ZERO,
                })
            };
            owner.settle_attempt(&Ok(result));
            owner.released(true);
            owner.publish_observation(&before, false);
            assert_eq!(owner.unresolved.len(), 1);
            assert_eq!(owner.unresolved[0].verification, disposition);
            let fresh = owner.desktop.observe(Default::default()).await.unwrap();
            owner.publish_observation(&fresh, false);
            assert!(owner.unresolved.is_empty());
            assert_eq!(
                owner.context.tasks.last().unwrap().verification,
                Some(disposition)
            );
            let verdicts = reader
                .read_after(0)
                .into_iter()
                .filter_map(|event| match event.fact {
                    SessionFact::VerificationSettled {
                        step: settled,
                        disposition,
                        ..
                    } if settled == step => Some(disposition),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(verdicts, [disposition]);
        }
    }

    #[tokio::test]
    async fn confirmed_release_reconciles_only_its_step_and_preserves_published_receipt() {
        let mut owner = test_owner();
        owner.begin_turn();
        let reader = owner.stream.reader();
        for dispatch in [
            DispatchDisposition::Uncertain,
            DispatchDisposition::Partial,
            DispatchDisposition::NotDispatched,
        ] {
            owner.open_attempt(
                &Destination::new(owner.proposal_origin()),
                &Update::Ready(Action::Key {
                    chord: vec!["F2".into()],
                }),
            );
            let a = owner.attempt.as_ref().unwrap();
            a.mark(1, dispatch);
            if dispatch != DispatchDisposition::Uncertain {
                a.progress.lock().unwrap().held = Some(HeldInputs {
                    state: HeldInputState::ReleasePending,
                    ..Default::default()
                });
            }
            owner.settle_attempt(&Err(DesktopError::Cancelled.into()));
            if dispatch == DispatchDisposition::Partial {
                let original = owner.unresolved.clone();
                owner.released(true);
                assert_eq!(owner.unresolved, original);
            }
        }
        assert_eq!(owner.unresolved.len(), 3);
        let pending = owner.unresolved[2].actuation.step.clone();
        owner.released(true);
        assert_eq!(owner.unresolved.len(), 2);
        assert!(
            owner
                .unresolved
                .iter()
                .all(PendingReceipt::needs_observation)
        );
        let fresh = owner.desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&fresh, false);
        assert!(owner.unresolved.is_empty());
        let events = reader.read_after(0);
        assert!(events.iter().any(|ev|matches!(&ev.fact,SessionFact::ActuationSettled{step,held_inputs,..} if step==&pending && held_inputs.state==HeldInputState::ReleasePending)));
        assert!(events.iter().any(|ev|matches!(&ev.fact,SessionFact::InputStateChanged{step,held_inputs} if step==&pending && held_inputs.state==HeldInputState::Known)));
    }

    #[tokio::test]
    async fn stamped_history_rejects_untrusted_replacement_and_keeps_one_late_commit() {
        for enabled in [true, false] {
            let mut cfg = ControlConfig::default();
            cfg.session_events.enabled = enabled;
            let mut owner = Owner::new(
                cfg,
                Arc::new(crate::desktop::FakeDesktop::new()),
                Arc::new(crate::overlay::FakeOverlay::new()),
                None,
                build_models(&RoutingConfig::default()).unwrap(),
                ControlRuntime::default(),
            );
            let reader = owner.stream.reader();
            let provisional = owner.provisional_origin();
            assert_eq!(owner.turn_id, 0);
            owner.context.commit_turn(0, "prior", "");
            owner.begin_turn();
            let origin = owner.proposal_origin();
            assert_eq!(origin.generation_id, provisional.generation_id);
            assert!(!owner.authority.permits(&ProposalOrigin {
                turn_id: origin.turn_id + 1,
                ..origin.clone()
            }));
            owner.open_attempt(
                &Destination::new(origin.clone()),
                &Update::Ready(Action::Text("secret".into())),
            );
            let a = owner.attempt.clone().unwrap();
            let mut work = owner.work();
            work.entry = Some(work.desktop.text_entry_evidence().await.unwrap());
            let frame = work.before().await.unwrap();
            let pin = ResolvedAction {
                observation_id: frame.observation_id,
                bounds: frame.bounds,
                step: ResolvedStep::Text("secret".into()),
            };
            work.evaluate(&frame, &pin).await.unwrap();
            a.mark(frame.observation_id, DispatchDisposition::Partial);
            owner.settle_attempt(&Err(DesktopError::Cancelled.into()));
            let original = owner.unresolved[0].clone();
            assert_eq!(
                original.actuation.evidence.dispatched_against,
                owner.reference(frame.observation_id)
            );
            for id in 2..=66 {
                owner.context.record_task(TaskRecord::new(
                    StepRef {
                        proposal_id: id,
                        ..a.step.clone()
                    },
                    a.effect,
                ));
            }
            assert!(owner.context.tasks.iter().all(|t| t.step != a.step));
            owner.context.begin_flush();
            owner
                .apply_memory_snapshot(MemorySnapshot {
                    profile: Default::default(),
                    revision: MemoryRevision(2),
                    text: "durable".into(),
                })
                .unwrap();
            owner
                .context
                .try_set_objective(owner.turn_id, "late request".into())
                .unwrap();
            owner.turn.as_mut().unwrap().utterance.answer = "late reply".into();
            owner.finish_command();
            let settled = owner.context.conversation.summary();
            assert_eq!(settled.lines().count(), 2);
            assert!(settled.starts_with("user: prior\nuser: late request "));
            assert!(settled.ends_with("assistant: late reply"));
            // An untagged replacement cannot overwrite admission-bound records.
            owner.context.finish_flush("replacement");
            owner.context.finish_flush("duplicate");
            assert_eq!(owner.context.conversation.summary(), settled);
            assert!(owner.context.objective.is_none());
            assert_eq!(owner.context.memory.as_ref().unwrap().text, "durable");
            owner.context.reset();
            let events = reader.read_after(0);
            assert_eq!(
                events.iter().any(|e| matches!(
                    e.fact,
                    SessionFact::ActuationSettled {
                        dispatch: DispatchDisposition::Partial,
                        ..
                    }
                )),
                enabled
            );
            assert_eq!(owner.unresolved, [original]);
            owner.begin_turn();
            assert!(!owner.permits(&origin));
            assert!(owner.proposal_origin().turn_id > origin.turn_id);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn verified_uncertain_with_post_action_observation_does_not_block_followup_clicks() {
        let click = Update::Ready(Action::Click {
            target: Target::Point(crate::desktop::NormPoint { x: 0.5, y: 0.6 }),
            button: crate::desktop::MouseButton::Left,
            count: 1,
        });

        // Positive case: Verified(Uncertain) already captured and published a new post-action frame.
        let mut owner = test_owner();
        owner.begin_turn();
        let before = owner.desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&before, false);
        owner.last = Some(before.clone());
        owner.open_attempt(&Destination::new(owner.proposal_origin()), &click);
        let attempt = owner.attempt.as_ref().unwrap().clone();
        attempt.mark(before.observation_id, DispatchDisposition::Dispatched);
        attempt.progress.lock().unwrap().evidence.dispatched_against =
            owner.reference(before.observation_id);
        let after = owner.desktop.observe(Default::default()).await.unwrap();
        assert_ne!(after.observation_id, before.observation_id);
        owner.publish_observation(&after, false);
        owner.last = Some(after.clone());
        owner.settle_attempt(&Ok(ResultMsg::Verified(Evidence {
            observation_id: after.observation_id,
            verdict: Verdict::Uncertain {
                reason: "No clear target change".into(),
            },
            elapsed: Duration::from_millis(17),
        })));
        assert!(owner.reconcile_after.is_none());
        assert!(owner.unresolved.is_empty());
        assert!(owner.input_error(&click, false).is_none());

        // Negative case: Verified(Uncertain) pointing at the pre-action frame still requires reconciliation.
        let mut owner = test_owner();
        owner.begin_turn();
        let before = owner.desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&before, false);
        owner.last = Some(before.clone());
        owner.open_attempt(&Destination::new(owner.proposal_origin()), &click);
        let attempt = owner.attempt.as_ref().unwrap().clone();
        attempt.mark(before.observation_id, DispatchDisposition::Dispatched);
        attempt.progress.lock().unwrap().evidence.dispatched_against =
            owner.reference(before.observation_id);
        owner.settle_attempt(&Ok(ResultMsg::Verified(Evidence {
            observation_id: before.observation_id,
            verdict: Verdict::Uncertain {
                reason: "No clear target change".into(),
            },
            elapsed: Duration::from_millis(17),
        })));
        assert!(owner.reconcile_after.is_some());
        assert!(matches!(
            owner.input_error(&click, false),
            Some(ControlError::Desktop(DesktopError::Unavailable(reason)))
                if reason == "input_unavailable"
        ));

        // Negative case: missing pre-action binding (dispatched_against == None) stays fail-closed.
        let mut owner = test_owner();
        owner.begin_turn();
        let before = owner.desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&before, false);
        owner.last = Some(before.clone());
        owner.open_attempt(&Destination::new(owner.proposal_origin()), &click);
        let attempt = owner.attempt.as_ref().unwrap().clone();
        attempt.mark(before.observation_id, DispatchDisposition::Dispatched);
        let after = owner.desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&after, false);
        owner.last = Some(after.clone());
        owner.settle_attempt(&Ok(ResultMsg::Verified(Evidence {
            observation_id: after.observation_id,
            verdict: Verdict::Uncertain {
                reason: "No clear target change".into(),
            },
            elapsed: Duration::from_millis(17),
        })));
        assert!(owner.reconcile_after.is_some());
    }
}
