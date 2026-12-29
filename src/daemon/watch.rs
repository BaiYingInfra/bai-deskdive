//! Passive condition notifications. Each resident worker owns its comparison baseline.

use std::{sync::Arc, time::Duration};

use crate::{
    config::{AppConfig, WatchConfig},
    control::{ControlConfig, TaskKind},
    desktop::{CaptureRequest, DesktopBackend, MonitorInfo, Observation, Rect, WindowInfo},
    models::{
        BudgetGuard, ConditionInput, ConditionVerdict, Ctx, Decider, DecisionPlan, ResolvedRoute,
        SessionMeter,
    },
    overlay::Overlay,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::watch,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;
use xxhash_rust::xxh3::xxh3_128;

struct WatchScope {
    bounds: Rect,
    size: (u32, u32),
    monitors: Vec<MonitorInfo>,
    active_window: Option<WindowInfo>,
}

impl PartialEq for WatchScope {
    fn eq(&self, other: &Self) -> bool {
        self.bounds == other.bounds
            && self.size == other.size
            && self.monitors == other.monitors
            && match (&self.active_window, &other.active_window) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    a.id == b.id && a.app == b.app && a.title == b.title && a.bounds == b.bounds
                }
                _ => false,
            }
    }
}

struct WatchBaseline {
    scope: WatchScope,
    attempted: u128,
    no_match: bool,
    previous_no_match: Option<u128>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchState {
    #[default]
    Idle,
    Watching,
    Matched,
    LocalOnly,
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchStatus {
    pub state: WatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_match_ms: Option<u64>,
    #[serde(default)]
    pub calls_used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub struct Watcher {
    config: WatchConfig,
    coverage: bool,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    request: CaptureRequest,
    decider: Arc<dyn Decider>,
    route: Option<ResolvedRoute>,
    meter: SessionMeter,
    budget: Option<BudgetGuard>,
    timeout: Duration,
    status: watch::Sender<WatchStatus>,
    handoff: Option<watch::Receiver<bool>>,
    quiet: watch::Sender<bool>,
}

impl Watcher {
    /// Use the plan and meter that were bound to this exact decider. A local
    /// first composite can still upload a frame to its secondary route.
    pub fn new(
        app: &AppConfig,
        plan: DecisionPlan,
        meter: SessionMeter,
        decider: Arc<dyn Decider>,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
    ) -> Self {
        let config = app.watch.clone();
        let mut status = WatchStatus::default();
        let mut budget = None;
        if config.enabled && config.condition.is_some() {
            status.condition.clone_from(&config.condition);
            status.state = WatchState::Watching;
            match &plan {
                DecisionPlan::Disabled => status.unavailable("Decider disabled"),
                DecisionPlan::Local => status.unavailable("Decider lacks visual condition support"),
                DecisionPlan::Composite { remote, .. } => {
                    if !remote.is_free_loopback() {
                        budget = Some(meter.budget_guard());
                    }
                    if budget.is_some() && !config.allow_remote {
                        status.state = WatchState::LocalOnly;
                    } else if budget.is_some() && config.max_calls.is_none() {
                        status.unavailable("Remote watching requires a call limit");
                    } else if !remote.capabilities.decision_vision {
                        status.unavailable("Decider lacks visual condition support");
                    }
                }
            }
        }
        let control = ControlConfig::from(app);
        let mut request = control.capture;
        let mut timeout = control.model_timeout;
        let route = match plan {
            DecisionPlan::Composite { remote, .. } => {
                request.max_size = remote.vision_max_edge.map(|edge| (edge, edge));
                timeout = Duration::from_secs(remote.timeout_secs);
                Some(remote)
            }
            _ => None,
        };
        Self {
            config,
            coverage: desktop
                .configure_exclusions(&app.privacy.excluded_apps)
                .is_ok(),
            desktop,
            overlay,
            request,
            decider,
            route,
            meter,
            budget,
            timeout,
            handoff: None,
            quiet: watch::channel(status.state != WatchState::Watching).0,
            status: watch::channel(status).0,
        }
    }

    /// Bind before starting the worker. A handoff ends this watch permanently.
    pub fn with_handoff(mut self, mut handoff: watch::Receiver<bool>) -> Self {
        // Keep the starting version. Only clones consume notifications, so even
        // a handoff cleared before the worker wakes retires this watch.
        if *handoff.borrow_and_update() {
            handoff.mark_changed();
        }
        self.handoff = Some(handoff);
        self
    }

    fn is_isolated(&self) -> bool {
        self.handoff
            .as_ref()
            .is_some_and(|rx| rx.has_changed().unwrap_or(true))
    }

    /// True once the worker has stopped sampling and released its private state.
    pub fn quiet_state(&self) -> watch::Receiver<bool> {
        self.quiet.subscribe()
    }

    pub(super) async fn wait_for_handoff(&self) -> bool {
        if self.quiet_state().wait_for(|&quiet| quiet).await.is_err() {
            return false;
        }
        // A cancelled sample can outlive its future in a native worker.
        self.desktop.wait_passive_captures_idle().await;
        true
    }

    async fn interrupted(&self, cancel: &CancellationToken) {
        let Some(mut handoff) = self.handoff.clone() else {
            return cancel.cancelled().await;
        };
        tokio::select! {
            biased;
            _ = handoff.changed() => {}
            _ = cancel.cancelled() => {}
        }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<WatchStatus> {
        self.status.subscribe()
    }

    pub(super) fn status(&self) -> WatchStatus {
        self.status.borrow().clone()
    }

    /// Take one private sample without advancing the foreground frame sequence.
    pub async fn capture(&self, cancel: &CancellationToken) -> Option<Observation> {
        if !self.coverage || cancel.is_cancelled() || self.is_isolated() {
            return None;
        }
        let mut hide_requested = false;
        let sample = async {
            hide_requested = true;
            self.overlay.hide_for_capture().await.ok()?;
            if cancel.is_cancelled() || self.is_isolated() {
                return None;
            }
            let frame = self
                .desktop
                .observe_passive(self.request.clone())
                .await
                .ok()?;
            // The trait default delegates to observe(). Never accept that ID.
            (frame.observation_id == 0).then_some(frame)
        };
        // An interruption can cancel the read, never its matching restoration.
        let frame = tokio::select! {
            biased;
            _ = self.interrupted(cancel) => None,
            frame = timeout(self.timeout, sample) => frame.ok().flatten(),
        };
        if hide_requested {
            self.overlay.restore_after_capture().await.ok()?;
        }
        frame.filter(|_| !cancel.is_cancelled() && !self.is_isolated())
    }

    pub(super) async fn run(&self, cancel: CancellationToken) {
        // The sample loop owns the digest baseline and any in-flight assessment.
        self.sample_loop(cancel).await;
        self.quiet.send_replace(true);
    }

    async fn sample_loop(&self, cancel: CancellationToken) {
        let mut status = self.status();
        if status.state != WatchState::Watching {
            return;
        }
        let (Some(condition), Some(route)) = (&self.config.condition, &self.route) else {
            return;
        };
        let mut baseline: Option<WatchBaseline> = None;
        let interval = Duration::from_millis(self.config.interval_ms);
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut delay = Duration::ZERO;
        loop {
            tokio::select! {
                biased;
                _ = self.interrupted(&cancel) => break,
                _ = tokio::time::sleep(delay) => {},
            }
            // Sleep between samples. Slow capture or inference never creates a backlog.
            delay = interval;
            if self.overlay.active_trusted().is_some() {
                continue;
            }
            let Some(sample) = self.capture(&cancel).await else {
                if cancel.is_cancelled() || self.is_isolated() {
                    break;
                }
                let mut unavailable = status.clone();
                unavailable.unavailable("Passive capture unavailable");
                self.publish(&unavailable);
                continue;
            };
            // Keep the full-raster signature scan off the input-monitor runtime.
            let scan = tokio::task::spawn_blocking(move || {
                let frame = sample.frame;
                let scope = WatchScope {
                    bounds: sample.bounds,
                    size: frame.dimensions(),
                    monitors: sample.monitors,
                    active_window: sample.active_window,
                };
                (scope, xxh3_128(frame.as_raw()), frame)
            });
            let result = tokio::select! {
                biased;
                _ = self.interrupted(&cancel) => break,
                result = scan => result,
            };
            let Ok((scope, digest, frame)) = result else {
                status.unavailable("Frame comparison unavailable");
                self.publish(&status);
                return;
            };
            if let Some(last) = &baseline {
                if last.scope != scope {
                    baseline = None;
                } else if last.attempted == digest || last.previous_no_match == Some(digest) {
                    self.publish(&status);
                    continue;
                }
            }
            // FreeLocal tariffs can also cover LAN engines. Only a direct
            // loopback assessment may bypass an exhausted session budget.
            if self.budget.as_ref().is_some_and(BudgetGuard::exceeded) {
                status.unavailable("Session spending limit reached");
                self.publish(&status);
                return;
            }
            if let Err(err) = self.meter.reserve(route) {
                status.unavailable(&err.to_string());
                self.status.send_replace(status);
                return;
            }
            // Only consecutive assessments can establish a reusable pair.
            let previous = baseline
                .as_ref()
                .filter(|last| last.no_match)
                .map(|last| last.attempted);
            let attempt = baseline.insert(WatchBaseline {
                scope,
                attempted: digest,
                no_match: false,
                previous_no_match: None,
            });
            status.calls_used += 1;
            status.state = WatchState::Watching;
            status.note = None;
            self.publish(&status);
            let result = tokio::select! {
                biased;
                _ = self.interrupted(&cancel) => break,
                result = self.assess(&cancel, &session_id, condition, frame) => result,
            };
            match result {
                Ok(ConditionVerdict::Match { .. }) => {
                    status.state = WatchState::Matched;
                    status.last_match_ms = Some(
                        std::time::UNIX_EPOCH
                            .elapsed()
                            .unwrap_or_default()
                            .as_millis() as u64,
                    );
                }
                Ok(ConditionVerdict::NoMatch { .. }) => {
                    attempt.no_match = true;
                    attempt.previous_no_match = previous;
                }
                Ok(ConditionVerdict::Uncertain { reason }) => status.unavailable(&reason),
                Err(reason) => status.unavailable(reason),
            }
            if self
                .config
                .max_calls
                .is_some_and(|limit| status.calls_used >= limit)
            {
                if status.state == WatchState::Watching {
                    status.unavailable("Watch call limit reached");
                }
                self.status.send_replace(status);
                return;
            }
            self.publish(&status);
        }
        self.status.send_replace(WatchStatus::default());
    }

    fn publish(&self, status: &WatchStatus) {
        if *self.status.borrow() != *status {
            self.status.send_replace(status.clone());
        }
    }

    async fn assess(
        &self,
        cancel: &CancellationToken,
        session_id: &str,
        condition: &str,
        frame: Arc<image::RgbaImage>,
    ) -> Result<ConditionVerdict, &'static str> {
        let token = cancel.child_token();
        let _guard = token.clone().drop_guard();
        let deadline = Instant::now() + self.timeout;
        let ctx = Ctx {
            budget: self.budget.clone(),
            memory: Default::default(),
            task_kind: TaskKind::Guide,
            command_origin: None,
            session_id: session_id.to_owned(),
            generation_id: 0,
            deadline,
            cancellation_token: token,
        };
        let input = ConditionInput {
            frame,
            condition: condition.to_owned(),
        };
        timeout_at(deadline, self.decider.assess_condition(ctx, input))
            .await
            .map_err(|_| "Condition assessment timed out")?
            .map_err(|_| "Condition assessment failed")
    }
}

impl WatchStatus {
    fn unavailable(&mut self, reason: &str) {
        self.state = WatchState::Unavailable;
        self.note = Some(
            reason
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{self, DesktopError},
        models::{decider::Decision, *},
        overlay::FakeOverlay,
    };
    use futures::{future::BoxFuture, stream::BoxStream};

    struct Samples(watch::Sender<usize>);

    impl DesktopBackend for Samples {
        fn observe(&self, _: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            unreachable!()
        }

        fn observe_passive(
            &self,
            _: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.0.send_modify(|n| *n += 1);
            if *self.0.borrow() == 3 {
                return Box::pin(std::future::pending());
            }
            Box::pin(async {
                Ok(Observation {
                    observation_id: 0,
                    captured_at: Instant::now(),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    },
                    frame: Arc::new(image::RgbaImage::new(1, 1)),
                    monitors: vec![],
                    active_window: None,
                    pointer: None,
                })
            })
        }

        fn apply(
            &self,
            _: u64,
            _: desktop::Primitive,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<desktop::Receipt, DesktopError>> {
            unreachable!()
        }

        fn events(&self) -> BoxStream<'static, Result<desktop::InputEvent, DesktopError>> {
            unreachable!()
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            unreachable!()
        }

        fn capabilities(&self) -> desktop::Capabilities {
            unreachable!()
        }
    }

    struct PendingCondition(watch::Sender<Option<CancellationToken>>);

    impl Decider for PendingCondition {
        fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
            unreachable!()
        }
        fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
            unreachable!()
        }
        fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
            unreachable!()
        }
        fn assess_condition(&self, ctx: Ctx, _: ConditionInput) -> Decision<ConditionVerdict> {
            self.0.send_replace(Some(ctx.cancellation_token));
            Box::pin(std::future::pending())
        }
    }

    fn start(
        desktop: Arc<Samples>,
        overlay: Arc<FakeOverlay>,
        decider: Arc<dyn Decider>,
        isolation: watch::Receiver<bool>,
    ) -> (Arc<Watcher>, tokio::task::JoinHandle<()>) {
        let app = AppConfig::from_toml_str(
            r#"
            version=1
            [watch]
            enabled=true
            interval_ms=20
            condition="ready?"
            [routing]
            decide="observer"
            [providers.observer]
            kind="ollama"
            model="gpt-4o"
            "#,
        )
        .unwrap();
        let watcher = Arc::new(
            Watcher::new(
                &app,
                RoutePlan::resolve(&app, &Catalog::builtin())
                    .unwrap()
                    .decide,
                SessionMeter::new(None),
                decider,
                desktop,
                overlay,
            )
            .with_handoff(isolation),
        );
        let worker = watcher.clone();
        (
            watcher,
            tokio::spawn(async move { worker.run(CancellationToken::new()).await }),
        )
    }

    #[tokio::test]
    async fn handoff_interrupts_passive_capture_and_retires_the_watch_baseline() {
        let overlay = Arc::new(FakeOverlay::new());
        let (count, mut samples) = watch::channel(0);
        let desktop = Arc::new(Samples(count));
        let (handoff, isolation) = watch::channel(false);
        let start = || {
            start(
                desktop.clone(),
                overlay.clone(),
                Arc::new(NoopDecider),
                isolation.clone(),
            )
        };
        timeout(Duration::from_secs(2), async {
            let (watcher, worker) = start();
            let mut quiet = watcher.quiet_state();
            samples.wait_for(|&n| n == 3).await.unwrap();
            assert!(overlay.is_hidden());
            assert!(!*quiet.borrow());
            assert_eq!(watcher.status().calls_used, 1);
            handoff.send_replace(true);
            quiet.wait_for(|&done| done).await.unwrap();
            assert!(!overlay.is_hidden());
            assert_eq!(watcher.status(), WatchStatus::default());
            assert!(watcher.capture(&CancellationToken::new()).await.is_none());
            worker.await.unwrap();

            let (blocked, worker) = start();
            worker.await.unwrap();
            assert!(*blocked.quiet_state().borrow());
            handoff.send_replace(false);
            assert!(watcher.capture(&CancellationToken::new()).await.is_none());
            assert_eq!(*samples.borrow(), 3);

            // A fresh watch must assess even the identical raster.
            let (restarted, worker) = start();
            restarted
                .subscribe()
                .wait_for(|s| s.calls_used == 1)
                .await
                .unwrap();
            handoff.send_replace(true);
            worker.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn handoff_cancels_assessment_before_quiet_even_if_resume_races_the_wakeup() {
        let (handoff, isolation) = watch::channel(false);
        let (count, samples) = watch::channel(0);
        let (assess, mut pending) = watch::channel(None);
        let (watcher, worker) = start(
            Arc::new(Samples(count)),
            Arc::new(FakeOverlay::new()),
            Arc::new(PendingCondition(assess)),
            isolation,
        );
        timeout(Duration::from_secs(2), async {
            let mut quiet = watcher.quiet_state();
            let token = pending
                .wait_for(Option::is_some)
                .await
                .unwrap()
                .clone()
                .unwrap();
            assert!(!token.is_cancelled());
            handoff.send_replace(true);
            handoff.send_replace(false);
            quiet.wait_for(|&done| done).await.unwrap();
            assert!(token.is_cancelled());
            assert_eq!(*samples.borrow(), 1);
            assert_eq!(watcher.status(), WatchStatus::default());
            worker.await.unwrap();
        })
        .await
        .unwrap();
    }
}
