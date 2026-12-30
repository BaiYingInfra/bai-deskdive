use super::*;
use crate::models::OutputState;

use crate::context::replay::{
    OBJECTIVE_BYTES as MAX_OBJECTIVE_BYTES, OVERFLOW as OBJECTIVE_OVERFLOW,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpokenControlKind {
    Stop,
    Cancel,
}

fn classify_spoken_control(text: &str) -> Option<SpokenControlKind> {
    match text
        .trim()
        .trim_end_matches(['.', '!', '。', '！'])
        .to_lowercase()
        .as_str()
    {
        "stop"
        | "emergency stop"
        | "halt"
        | "停止"
        | "停"
        | "停下"
        | "停一下"
        | "住手"
        | "别动"
        | "停止操作"
        | "别操作了"
        | "立刻停止"
        | "стоп"
        | "остановись"
        | "экстренная остановка" => Some(SpokenControlKind::Stop),
        "cancel"
        | "abort"
        | "never mind"
        | "nevermind"
        | "取消"
        | "取消操作"
        | "不要了"
        | "算了"
        | "别做了"
        | "放弃"
        | "отмена"
        | "отмени"
        | "отменить" => Some(SpokenControlKind::Cancel),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BusyVoiceIntent {
    MuteNarration,
    Absorb,
    Steer(String),
    FollowUp(String),
}

fn classify_busy_voice(text: &str) -> Option<BusyVoiceIntent> {
    let trimmed = text
        .trim()
        .trim_end_matches(['.', '!', '。', '！', ',', '，']);
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "别说了"
            | "闭嘴"
            | "不用念了"
            | "别念了"
            | "安静"
            | "stop talking"
            | "be quiet"
            | "mute voice"
    ) {
        return Some(BusyVoiceIntent::MuteNarration);
    }
    if matches!(
        lower.as_str(),
        "嗯" | "嗯嗯" | "好的" | "好" | "行" | "不错" | "继续" | "可以" | "ok" | "okay" | "uh huh" | "keep going"
    ) {
        return Some(BusyVoiceIntent::Absorb);
    }
    for prefix in [
        "顺便",
        "待会儿",
        "待会",
        "一会儿",
        "完了之后",
        "等下再",
        "等一下再",
        "完成后再",
        "and then ",
        "also ",
    ] {
        if let Some(rest) = trimmed
            .strip_prefix(prefix)
            .or_else(|| lower.strip_prefix(prefix).map(|r| &trimmed[trimmed.len() - r.len()..]))
        {
            let next = rest.trim().trim_start_matches([',', '，']);
            if !next.is_empty() {
                return Some(BusyVoiceIntent::FollowUp(next.to_owned()));
            }
        }
    }
    if [
        "不对",
        "点错了",
        "错了",
        "不是那个",
        "改成",
        "改发给",
        "换成",
        "换一个",
        "点下面",
        "点上面",
        "点左边",
        "点右边",
        "重来",
        "no,",
        "not that",
        "wrong one",
        "instead",
    ]
    .iter()
    .any(|cue| trimmed.starts_with(cue) || lower.starts_with(cue) || trimmed.contains(cue))
    {
        return Some(BusyVoiceIntent::Steer(trimmed.to_owned()));
    }
    None
}

#[test]
fn prop_busy_voice_arbitration_classifies_four_modes_and_preserves_domain_stops() {
    for phrase in ["停止播放音乐", "取消会议", "stop the music", "cancel the meeting"] {
        assert_eq!(classify_spoken_control(phrase), None, "{phrase}");
    }
    for phrase in ["别说了", "不用念了", "stop talking", "be quiet"] {
        assert_eq!(classify_busy_voice(phrase), Some(BusyVoiceIntent::MuteNarration), "{phrase}");
    }
    for phrase in ["嗯", "好的", "继续", "ok", "keep going"] {
        assert_eq!(classify_busy_voice(phrase), Some(BusyVoiceIntent::Absorb), "{phrase}");
    }
    assert_eq!(
        classify_busy_voice("不对，点下面那个"),
        Some(BusyVoiceIntent::Steer("不对，点下面那个".into()))
    );
    assert_eq!(
        classify_busy_voice("改发给张三"),
        Some(BusyVoiceIntent::Steer("改发给张三".into()))
    );
    assert_eq!(
        classify_busy_voice("顺便打开浏览器"),
        Some(BusyVoiceIntent::FollowUp("打开浏览器".into()))
    );
    assert_eq!(
        classify_busy_voice("待会儿保存文档"),
        Some(BusyVoiceIntent::FollowUp("保存文档".into()))
    );
}

fn finish_summary_completes(
    task_kind: TaskKind,
    autonomous: bool,
    result: &Result<ResultMsg, ControlError>,
) -> bool {
    task_kind == TaskKind::Run
        && autonomous
        && matches!(
            result,
            Ok(ResultMsg::Executed { .. }
                | ResultMsg::Verified(Evidence {
                    verdict: Verdict::Confirmed { .. },
                    ..
                }))
        )
}

#[test]
fn prop_finish_summary_only_completes_on_confirmed_success() {
    let receipt = Receipt {
        observation_id: 1,
        started_at: Instant::now(),
        completed_at: Instant::now(),
    };
    let ok_exec = Ok(ResultMsg::Executed {
        receipt,
        timings: Timings {
            queued: Duration::ZERO,
            grounding: None,
            execution: Duration::ZERO,
        },
    });
    let ok_verified = Ok(ResultMsg::Verified(Evidence {
        observation_id: 1,
        verdict: Verdict::Confirmed {
            reason: "done".into(),
        },
        elapsed: Duration::ZERO,
    }));
    let planned = Ok(ResultMsg::Planned {
        observation_id: 1,
        preview: None,
    });
    let unverified = Ok(ResultMsg::AppliedUnverified {
        receipt,
        reason: "uncertain".into(),
    });
    let failed = Ok(ResultMsg::Failed("boom".into()));
    assert!(finish_summary_completes(TaskKind::Run, true, &ok_exec));
    assert!(finish_summary_completes(TaskKind::Run, true, &ok_verified));
    assert!(!finish_summary_completes(TaskKind::Run, true, &planned));
    assert!(!finish_summary_completes(TaskKind::Plan, true, &ok_verified));
    assert!(!finish_summary_completes(TaskKind::Guide, true, &ok_verified));
    assert!(!finish_summary_completes(TaskKind::Run, false, &ok_verified));
    assert!(!finish_summary_completes(TaskKind::Run, true, &unverified));
    assert!(!finish_summary_completes(TaskKind::Run, true, &failed));
}

#[test]
fn prop_spoken_control_recognizes_zh_en_stop_and_cancel() {
    for phrase in ["stop", "停", "停下！", "住手。", "别动", "停止操作", "立刻停止"] {
        assert_eq!(classify_spoken_control(phrase), Some(SpokenControlKind::Stop), "{phrase}");
    }
    for phrase in ["cancel", "取消", "取消操作。", "不要了", "算了", "别做了"] {
        assert_eq!(classify_spoken_control(phrase), Some(SpokenControlKind::Cancel), "{phrase}");
    }
    for phrase in ["打开微信", "点击停止按钮", "输入取消两个字", "不要打开微信"] {
        assert_eq!(classify_spoken_control(phrase), None, "{phrase}");
    }
}

pub(in crate::control::owner) async fn resolve_app_or_window(
    work: &Work,
    intent: instant::AppOrWindowIntent,
    exact_title: bool,
) -> Result<Option<Update>, ControlError> {
    use crate::desktop::{FocusMatch, focus::pick_focus_window};
    let (focus_only, raw_target) = match intent {
        instant::AppOrWindowIntent::FocusWindow(t) => (true, t),
        instant::AppOrWindowIntent::OpenApp(t) => (false, t),
    };
    let candidates = if exact_title {
        vec![raw_target.clone()]
    } else {
        instant::app_candidates(&raw_target)
    };
    if candidates.is_empty() {
        return Ok(None);
    }
    match work.wait(work.desktop.list_windows()).await {
        Ok(Some(windows)) => {
            for cand in &candidates {
                if let FocusMatch::Unique(chosen) = pick_focus_window(&windows, cand)
                    && (!exact_title || (!chosen.id.is_empty() && chosen.title == raw_target))
                {
                    return Ok(Some(Update::SemanticAction {
                        intent: "focus_window".into(),
                        target: chosen.id.clone(),
                        expected_effect: "Focus window".into(),
                    }));
                }
            }
            if focus_only {
                return Ok(None);
            }
        }
        Ok(None) => {
            if focus_only {
                return Ok(None);
            }
        }
        Err(error) => {
            if work.ctx.cancellation_token.is_cancelled() {
                return Err(error);
            }
            if focus_only {
                return Ok(None);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        for cand in &candidates {
            match work
                .wait(crate::desktop::xdg::resolve_launch_target(cand.clone()))
                .await
            {
                Ok(Some(desktop_id)) => {
                    return Ok(Some(Update::SemanticAction {
                        intent: "launch_app".into(),
                        target: desktop_id,
                        expected_effect: "Launch application".into(),
                    }));
                }
                Ok(None) => {}
                Err(error) if work.ctx.cancellation_token.is_cancelled() => return Err(error),
                Err(_) => {}
            }
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        for cand in &candidates {
            match crate::control::native::resolve_launch(work, cand).await {
                Ok(identity) => {
                    return Ok(Some(Update::SemanticAction {
                        intent: "launch_app".into(),
                        target: identity,
                        expected_effect: "Launch application".into(),
                    }));
                }
                Err(error) if work.ctx.cancellation_token.is_cancelled() => return Err(error),
                Err(_) => {}
            }
        }
    }
    Ok(None)
}

impl Owner {
    pub(in crate::control::owner) fn has_work(&self) -> bool {
        self.dialogue.is_some()
            || self.job.is_some()
            || self.playback.is_some()
            || self.speech.is_some()
    }

    fn deferred_withdrawn(&mut self) {
        if !self.command_acted {
            self.record_outcome(CommandOutcome::Cancelled);
        }
    }

    fn check_memory_reload(&self) -> Result<(), ControlError> {
        if self.dialogue.is_some() {
            self.models.brain.check_memory_reload()?;
        }
        Ok(())
    }

    pub(in crate::control::owner) fn apply_memory_snapshot(
        &mut self,
        snapshot: crate::config::MemorySnapshot,
    ) -> Result<(), ControlError> {
        self.check_memory_reload()?;
        self.install_memory_snapshot(snapshot)
    }

    fn install_memory_snapshot(
        &mut self,
        snapshot: crate::config::MemorySnapshot,
    ) -> Result<(), ControlError> {
        self.context
            .reload_memory(Some(snapshot.clone()))
            .map_err(|reason| ControlError::InvalidRequest(reason.into()))?;
        if let Some(brain) = &mut self.dialogue {
            self.context.begin_flush();
            let summary = self.context.conversation.summary();
            self.replacement_summary = Some(summary.clone());
            brain.memory_reload = Some(Arc::new(crate::config::EpochSnapshot {
                task_kind: self.config.task_kind,
                anchors: Default::default(),
                summary,
                memory: Some(snapshot),
            }));
            brain.flush_memory();
        }
        Ok(())
    }

    pub(in crate::control::owner) async fn command(
        &mut self,
        origin: CommandOrigin,
        text: String,
        reply: Option<CommandReply>,
    ) {
        self.route_command(origin, text, reply, false).await;
    }

    async fn route_command(
        &mut self,
        origin: CommandOrigin,
        text: String,
        reply: Option<CommandReply>,
        addressed: bool,
    ) {
        if text.len() > MAX_OBJECTIVE_BYTES {
            self.reject_command(
                reply,
                ControlError::InvalidRequest(OBJECTIVE_OVERFLOW.into()),
            );
            return;
        }
        let instant = if origin == CommandOrigin::CommittedSpeech
            && let Some(literal) = dictation(&text)
        {
            Some(Update::Ready(Action::Text(literal.into())))
        } else if self.config.aliases.matches(&text) {
            // Window enumeration is cancellable and must never stall physical Stop.
            if self.shortcut_check.is_some() || self.shell.running() {
                self.reject_command(reply, ControlError::Blocked(self.status.state));
                return;
            }
            let work = self.work();
            let aliases = self.config.aliases.clone();
            self.shortcut_check = Some(Box::pin(async move {
                let result = work
                    .wait(async {
                        aliases
                            .resolve(origin, addressed, &text, work.desktop.as_ref())
                            .await
                            .and_then(|update| update.ok_or("Unknown alias"))
                            .map_err(|reason| ControlError::InvalidRequest(reason.into()))
                    })
                    .await;
                (origin, text, reply, result)
            }));
            return;
        } else {
            let recent_scroll = self
                .last_scroll
                .filter(|(at, _)| at.elapsed() <= Duration::from_secs(15))
                .map(|(_, delta)| delta);
            self.desktop
                .capabilities()
                .capture
                .then(|| {
                    instant::parse(&text).or_else(|| {
                        recent_scroll.and_then(|delta| instant::scroll_followup(&text, delta))
                    })
                })
                .flatten()
        };
        self.admit_command(origin, text, reply, instant).await;
    }

    pub(in crate::control::owner) fn reject_command(
        &self,
        reply: Option<CommandReply>,
        error: ControlError,
    ) {
        if let Some(reply) = reply {
            reply.reject(error);
        } else {
            self.report_error(error);
        }
    }

    pub(in crate::control::owner) async fn admit_command(
        &mut self,
        origin: CommandOrigin,
        text: String,
        reply: Option<CommandReply>,
        instant: Option<Update>,
    ) {
        let external_voice_grant = origin == CommandOrigin::CommittedSpeech
            && reply.is_some()
            && self.voice_grant.is_none()
            && self.authority.current_owner() == Some(GrantOwner::Voice);
        let error = if blocked(self.status.state) || !self.authority.is_active() {
            Some(ControlError::Blocked(self.status.state))
        } else if origin == CommandOrigin::CommittedSpeech
            && self.voice_grant.is_none()
            && !external_voice_grant
            && let Some(holder) = self.authority.current_owner()
        {
            Some(ControlError::Busy(holder))
        } else if !origin.can_remember() && gate::local_command(&text) {
            Some(ControlError::InvalidRequest(
                "Local command requires trusted input".into(),
            ))
        } else if text.trim().is_empty() {
            Some(ControlError::InvalidRequest("Empty command".into()))
        } else {
            instant
                .as_ref()
                .and_then(|update| self.input_error(update, true))
        };
        if let Some(error) = error {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        if let Some(intent) = RememberIntent::parse(&text) {
            // A refused reload must leave the note safe to retry.
            if let Err(error) = self.check_memory_reload() {
                self.reject_command(reply, error);
                return;
            }
            let temporary = origin == CommandOrigin::CommittedSpeech
                && self.voice_grant.is_none()
                && !external_voice_grant;
            if temporary && let Err(error) = self.acquire_voice_grant() {
                if let Some(reply) = reply {
                    reply.reject(error);
                }
                return;
            }
            let result = intent.persist(origin, &self.config.memory).await;
            if temporary {
                self.release_voice_grant();
            }
            match result {
                Ok(snapshot) => {
                    if let Err(error) = self.install_memory_snapshot(snapshot) {
                        self.reject_command(reply, error);
                        return;
                    }
                    self.overlay
                        .set_companion_outcome(CommandOutcome::Completed);
                    match reply {
                        Some(CommandReply::Accepted(tx)) => {
                            let _ = tx.send(Ok(()));
                        }
                        Some(CommandReply::Terminal(tx)) => {
                            let _ = tx.send(Ok(CommandReport::new(CommandOutcome::Completed)));
                        }
                        None => {}
                    }
                }
                Err(error) => self.reject_command(reply, error),
            }
            return;
        }
        if self.shell.running() {
            self.reject_command(reply, ControlError::InvalidRequest("shell_busy".into()));
            return;
        }
        if instant.is_none() && self.shell_selected() {
            match self.start_shell(Uuid::new_v4(), text, origin) {
                Ok(()) => match reply {
                    Some(CommandReply::Accepted(tx)) => {
                        let _ = tx.send(Ok(()));
                    }
                    Some(CommandReply::Terminal(tx)) => self.terminal = Some(tx),
                    None => {}
                },
                Err(code) => self.reject_command(reply, ControlError::InvalidRequest(code.into())),
            }
            return;
        }
        if instant.is_none() && brain::is_disabled(&self.models.brain) {
            let caps = self.desktop.capabilities();
            if caps.capture
                && caps.input_injection
                && self.shortcut_check.is_none()
                && browser_candidate(&text)
            {
                // A shortcut needs live focus. Keep the check cancellable and
                // leave the client's observation and current Turn untouched.
                let work = self.work();
                let request = self.config.capture.clone();
                self.shortcut_check = Some(Box::pin(async move {
                    let shortcut = work
                        .wait(work.desktop.observe_passive(request))
                        .await
                        .and_then(|frame| {
                            instant::parse_browser(&text, frame.active_window.as_ref())
                                .ok_or_else(|| brain::no_brain_selected().into())
                        });
                    (origin, text, reply, shortcut)
                }));
            } else {
                self.reject_command(reply, brain::no_brain_selected().into());
            }
            return;
        }
        let mut mic = self.speech.take();
        if let Some(microphone) = &mut mic {
            microphone.onset = SpeechOnset::default();
            microphone.clear_check("superseded");
        }
        if matches!(self.status.state, Ready | Listening)
            && self.job.is_none()
            && self.dialogue.as_ref().is_some_and(|brain| brain.dormant)
        {
            self.partial(String::new());
            self.deferred_capture = None;
            self.status.state = Running;
        } else if let Err(error) = self.interrupt(Running).await {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        if origin == CommandOrigin::CommittedSpeech
            && !external_voice_grant
            && let Err(error) = self.acquire_voice_grant()
        {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        self.begin_turn();
        // A local dictation contributes its typed action outcome only. The
        // objective is shared with live exchanges and later conversation.
        let office = if instant.is_none()
            && origin.can_remember()
            && !self.config.single_click_per_turn
            && office::available()
        {
            office::Plan::parse(&text).filter(|_| self.button_reader().is_some())
        } else {
            None
        };
        let private = office.is_some()
            || self.config.aliases.matches(&text)
            || matches!(instant, Some(Update::Ready(Action::Text(_))));
        if !private && let Err(error) = self.context.try_set_objective(self.turn_id, text.clone()) {
            self.speech = mic;
            self.reject_command(reply, error.into());
            let _ = self.end_task().await;
            return;
        }
        self.command_origin = Some(origin);
        self.command_acted = false;
        let reply = match reply {
            Some(CommandReply::Accepted(tx)) => Some(tx),
            Some(CommandReply::Terminal(tx)) => {
                self.terminal = Some(tx);
                None
            }
            None => None,
        };
        self.speech = mic;
        if self.speech.is_none() {
            self.listen();
        }
        if let Some(plan) = office {
            self.prepare_office(plan, reply);
            return;
        }
        let Some(update) = instant else {
            if origin.can_remember()
                && !self.protected_input
                && self.config.task_kind == TaskKind::Run
                && !self.shell_selected()
            {
                let app_key = self
                    .last
                    .as_ref()
                    .and_then(|f| f.active_window.as_ref())
                    .and_then(|w| w.app.as_deref().or(Some(w.title.as_str())))
                    .unwrap_or("")
                    .to_owned();
                if let Some(steps) = self.semantic_replay.lookup(&text, &app_key)
                    && steps.len() == 1
                    && let Some(replayed) = steps[0].to_update()
                    && self.input_error(&replayed, true).is_none()
                {
                    self.active_replay_key = Some((text.clone(), app_key));
                    self.submit_instant(replayed, reply).await;
                    return;
                }
            }
            self.prepare_brain(BrainInput::Text(text), reply);
            return;
        };
        self.hud_command =
            (!private && origin != CommandOrigin::CommittedSpeech).then(|| Arc::from(text));
        self.submit_instant(update, reply).await;
    }

    pub(in crate::control::owner) async fn submit_instant(
        &mut self,
        update: Update,
        reply: Option<Reply<()>>,
    ) {
        self.instant_turn = true;
        self.submit(
            Envelope {
                session_id: self.status.session_id.clone(),
                generation_id: self.status.generation_id,
                seq: self.status.next_seq,
                command_id: format!("instant-{}", self.status.next_seq),
                observation_id: self.local_observation_id(),
                scene_revision: self.status.scene_revision,
            },
            update,
            Destination {
                command_reply: reply,
                ..Destination::new(self.proposal_origin())
            },
        )
        .await;
    }

    pub(in crate::control::owner) fn prepare_brain(
        &mut self,
        input: BrainInput,
        reply: Option<Reply<()>>,
    ) {
        self.hud_command = match &input {
            BrainInput::Text(text)
                if self.command_origin != Some(CommandOrigin::CommittedSpeech) =>
            {
                Some(Arc::from(text.as_str()))
            }
            _ => None,
        };
        let mut work = self.work();
        let request = self.config.capture.clone();
        let scene = self.scene();
        let context = self.hud_context();
        let cues = self.feedback();
        self.active_command = None;
        let origin = self.proposal_origin();
        let early = self
            .speech
            .as_mut()
            .and_then(|mic| mic.preview.take())
            .filter(|_| self.command_origin == Some(CommandOrigin::CommittedSpeech))
            .and_then(|mut rx| rx.try_recv().ok());
        let continuation = self.turn.as_mut().and_then(|task| task.next_button.take());
        let multi = !self.config.single_click_per_turn;
        let reader = self.button_reader();
        let lookup = match &input {
            BrainInput::Text(text) => {
                let pair = if multi {
                    instant::two_buttons(text)
                } else {
                    None
                };
                let lower = text.to_ascii_lowercase();
                let label = pair
                    .as_ref()
                    .map(|p| p.first)
                    .or_else(|| instant::button_label(&lower));
                label.and_then(|label| {
                    Some((
                        reader.clone()?,
                        label.to_owned(),
                        pair.and_then(|p| p.return_to.map(str::to_owned)),
                    ))
                })
            }
            _ => None,
        };
        let control_lookup = if lookup.is_none() && continuation.is_none() {
            match &input {
                BrainInput::Text(text) => instant::control_label(text)
                    .and_then(|label| Some((reader.clone()?, label.to_owned()))),
                _ => None,
            }
        } else {
            None
        };
        let can_fast_app = continuation.is_none()
            && lookup.is_none()
            && control_lookup.is_none()
            && self.binding.kind == SurfaceKind::Native
            && self.config.task_kind == TaskKind::Run
            && !self.protected_input
            && self.desktop.capabilities().capture
            && self.desktop.capabilities().input_injection
            && !self
                .desktop
                .capabilities()
                .intervention
                .is_some_and(|i| i.source == crate::desktop::InterventionSource::Fake);
        let focus_pair = match &input {
            BrainInput::Text(text) if multi && can_fast_app && reader.is_some() => {
                instant::focus_then_button(text)
            }
            _ => None,
        };
        let exact_title = focus_pair.is_some();
        let app_intent = if let Some((title, _)) = focus_pair {
            Some(instant::AppOrWindowIntent::FocusWindow(title))
        } else {
            match &input {
                BrainInput::Text(text) if can_fast_app => {
                    instant::parse_app_or_window_intent(text, None)
                }
                _ => None,
            }
        };
        let symbol = match &input {
            BrainInput::Text(text) if can_fast_app && reader.is_some() => {
                symbol::Symbol::parse(text)
            }
            _ => None,
        };
        let passive_a11y = (lookup.is_none() && control_lookup.is_none() && continuation.is_none())
            .then_some(reader)
            .flatten();
        let compound_split = if can_fast_app
            && !exact_title
            && app_intent.is_none()
            && symbol.is_none()
        {
            match &input {
                BrainInput::Text(text) => instant::split_compound_prefix(text),
                _ => None,
            }
        } else {
            None
        };
        let allow_cdp = !self.protected_input && self.binding.kind == SurfaceKind::Native;
        let cdp_port = allow_cdp
            .then(crate::desktop::cdp::configured_port)
            .flatten();
        let config_root = crate::config::default_config_dir();
        self.job = Some(Box::pin(async move {
            let mut button = None;
            let mut extras = PromptExtras::default();
            let result = async {
                work.wait(work.overlay.present_hud(scene, context)).await?;
                cues.send(HudCueKind::Phase(HudPhase::Thinking));
                let mut observed_frame: Option<Observation> = None;
                if let Some((reader, label, start_page)) = lookup {
                    let (frame, tree) = tokio::join!(work.capture(request), reader.snapshot());
                    let frame = frame?;
                    if let Some(tree) = tree {
                        if work.desktop.window_identity(&frame).as_ref() == Some(&tree.window)
                            && continuation.as_ref().is_none_or(|(w, _)| {
                                w.matches(&tree.window, frame.active_window.as_ref())
                            })
                        {
                            extras.a11y = preview::format_a11y_controls(&tree, &frame);
                            button = reader
                                .resolve(&label, &frame, early, tree, start_page.as_deref())
                                .await?;
                        }
                    }
                    observed_frame = Some(frame);
                } else if let Some((reader, label)) = control_lookup {
                    let (frame, tree) = tokio::join!(work.capture(request), reader.snapshot());
                    let frame = frame?;
                    if let Some(tree) = tree {
                        extras.a11y = preview::format_a11y_controls(&tree, &frame);
                        if work.desktop.window_identity(&frame).as_ref() == Some(&tree.window) {
                            button = reader.resolve_control(&label, &frame, early, tree).await;
                        }
                    }
                    observed_frame = Some(frame);
                } else if let Some(intent) = app_intent {
                    let needs_active = instant::needs_active_window_for_app_intent(&intent);
                    let mut captured = None;
                    let allow = if needs_active {
                        let frame = work.capture(request.clone()).await?;
                        let ok = !instant::is_browser(frame.active_window.as_ref());
                        captured = Some(frame);
                        ok
                    } else {
                        true
                    };
                    if allow {
                        button = resolve_app_or_window(&work, intent, exact_title).await?;
                    }
                    if exact_title && button.is_none() {
                        return Err(ControlError::InvalidRequest(
                            "A unique destination window is required before clicking".into(),
                        ));
                    }
                    if button.is_none() {
                        if let Some(frame) = captured {
                            if let Some(reader) = passive_a11y
                                && let Ok(Some(tree)) = tokio::time::timeout(
                                    Duration::from_millis(120),
                                    reader.snapshot(),
                                )
                                .await
                            {
                                extras.a11y = preview::format_a11y_controls(&tree, &frame);
                            }
                            observed_frame = Some(frame);
                        } else if work.desktop.capabilities().capture {
                            let (frame, tree) = match passive_a11y {
                                Some(reader) => {
                                    let (f, t) = tokio::join!(
                                        work.capture(request),
                                        tokio::time::timeout(
                                            Duration::from_millis(120),
                                            reader.snapshot(),
                                        ),
                                    );
                                    (f?, t.ok().flatten())
                                }
                                None => (work.capture(request).await?, None),
                            };
                            if let Some(tree) = tree {
                                extras.a11y = preview::format_a11y_controls(&tree, &frame);
                            }
                            observed_frame = Some(frame);
                        }
                    }
                } else if work.desktop.capabilities().capture {
                    if let Some((lead, tail)) = compound_split {
                        let (lead_update, lead_desc) = match lead {
                            instant::CompoundLead::OpenUrl(url) => (
                                Some(Update::SemanticAction {
                                    intent: "open_url".into(),
                                    target: url.clone(),
                                    expected_effect: "Open URL".into(),
                                }),
                                format!("打开 {url}"),
                            ),
                            instant::CompoundLead::OpenApp(name) => (
                                resolve_app_or_window(
                                    &work,
                                    instant::AppOrWindowIntent::OpenApp(name.clone()),
                                    false,
                                )
                                .await?,
                                format!("打开{name}"),
                            ),
                            instant::CompoundLead::FocusWindow(name) => (
                                resolve_app_or_window(
                                    &work,
                                    instant::AppOrWindowIntent::FocusWindow(name.clone()),
                                    false,
                                )
                                .await?,
                                format!("切换到{name}"),
                            ),
                        };
                        if let Some(step) = lead_update {
                            button = Some(step);
                            extras.handover_goal = Some((lead_desc, tail));
                        }
                    }
                    if button.is_none() {
                        let (frame, tree) = match passive_a11y {
                            Some(reader) => {
                                let (f, t) = tokio::join!(
                                    work.capture(request.clone()),
                                    tokio::time::timeout(
                                        Duration::from_millis(120),
                                        reader.snapshot(),
                                    ),
                                );
                                (f?, t.ok().flatten())
                            }
                            None => (work.capture(request.clone()).await?, None),
                        };
                        if let Some(symbol) = symbol
                            && !tree.as_ref().is_some_and(|t| {
                                t.truncated || t.nodes.iter().any(|n| n.protected)
                            })
                        {
                            button = symbol.resolve(&mut work, request, &frame).await?;
                        }
                        if let Some(tree) = tree {
                            extras.a11y = preview::format_a11y_controls(&tree, &frame);
                        }
                        observed_frame = Some(frame);
                    }
                }
                if button.is_none()
                    && let Some(frame) = observed_frame.as_ref()
                {
                    let app_id = frame.active_window.as_ref().and_then(|w| w.app.as_deref());
                    let title = frame.active_window.as_ref().map(|w| w.title.as_str());
                    let mut hint_parts = Vec::new();
                    if let Some(h) =
                        playbooks::app_playbook_hint(app_id, title, extras.a11y.is_some())
                    {
                        hint_parts.push(h);
                    }
                    let app_key = app_id.or(title).unwrap_or("");
                    if let Some(notes) =
                        playbooks::load_active_app_notes(config_root.as_deref(), app_key)
                    {
                        hint_parts.push(notes);
                    }
                    if !hint_parts.is_empty() {
                        extras.app_hint = Some(hint_parts.join(" "));
                    }
                    if let Some(port) = cdp_port
                        && instant::is_browser(frame.active_window.as_ref())
                    {
                        extras.cdp_dom = crate::desktop::cdp::observe_active_tab(
                            port,
                            title,
                            Duration::from_millis(150),
                        )
                        .await;
                    }
                }
                if continuation.is_some() && button.is_none() {
                    return Err(ControlError::InvalidRequest(
                        "Second button unavailable after screen change".into(),
                    ));
                }
                Ok(input)
            }
            .await;
            (work, Completion::Prompt(origin, reply, result, button, extras))
        }));
    }

    fn stream_context(&self, deadline: Instant) -> Ctx {
        let mut ctx = self.context(CancellationToken::new());
        if self.models.capabilities.brain_audio_input || self.config.memory.enabled {
            // The transport takes a fixed Instant. For retained streams only the
            // owner can enforce the renewable turn deadline, so park that timer
            // beyond the session lifetime. Dropping either stream cancels it.
            ctx.deadline = Instant::now() + Duration::from_secs(u32::MAX.into());
        } else {
            ctx.deadline = self
                .turn
                .as_ref()
                .map_or(deadline, |t| t.active_stream_deadline());
        }
        ctx
    }

    pub(in crate::control::owner) fn start_turn(&mut self, prompt: BrainInput) {
        let deadline = self
            .turn
            .as_mut()
            .and_then(|task| task.start_response(self.brain_timeout));
        let still_enabled = self.still_enabled();
        let committed = self.proposal_origin();
        if deadline.is_none() {
            if let Some(task) = &mut self.turn {
                task.stop_reason = Some(ModelError::DeadlineExceeded);
            }
            return;
        }
        if let Some(brain) = &mut self.dialogue
            && brain.dormant
            && brain.still_enabled == still_enabled
            && brain.connected()
        {
            brain.committed = committed;
            brain.dormant = false;
            brain.finishing = 0;
            brain.deadline = deadline;
            brain.clear_delivery();
        } else {
            self.dialogue = Some(self.open_brain());
        }
        let brain = self.dialogue.as_mut().unwrap();
        let exchange = brain.exchange;
        brain.refresh_projection(&self.context, self.config.task_kind, self.heard_revision);
        brain.enqueue(prompt, self.last.as_ref(), self.status.scene_revision);
        self.emit(SessionFact::ExchangeBound {
            origin: self.proposal_origin(),
            exchange,
        });
    }

    fn open_brain(&mut self) -> Dialogue {
        let (input, mut rx) = mpsc::channel(128);
        let unread_feedback = Arc::new(AtomicUsize::new(0));
        let feedback_drained = Arc::new(Notify::new());
        let deadline = self
            .turn
            .as_ref()
            .and_then(|task| task.deadlines.response_end)
            .unwrap_or_else(|| Instant::now() + self.brain_timeout);
        let mut ctx = self.stream_context(deadline);
        ctx.command_origin = if self.turn.is_none() {
            Some(CommandOrigin::ProvisionalSpeech)
        } else {
            self.command_origin
        };
        self.next_exchange += 1;
        let exchange = ExchangeRef {
            connection_id: ConnectionId(self.next_exchange),
            prompt_epoch: EpochId(0),
            stream_turn: 1,
            exchange_id: self.next_exchange,
        };
        let cancel = ctx.cancellation_token.clone().drop_guard();
        let unread = unread_feedback.clone();
        let drained = feedback_drained.clone();
        let inputs = stream::poll_fn(move |cx| {
            let item = rx.poll_recv(cx);
            if matches!(&item, Poll::Ready(Some(input)) if feedback(input))
                && unread.fetch_sub(1, Ordering::AcqRel) == 1
            {
                drained.notify_one();
            }
            item
        });
        let still_enabled = self.turn.is_some() && self.still_enabled();
        let audio = self.audio.clone();
        let mut handover = self.context.handover(CapabilityRole::Brain, ctx.task_kind);
        if self
            .turn
            .as_ref()
            .is_some_and(|task| task.schema_streak == brain::MAX_SCHEMA_CORRECTIONS + 1)
        {
            handover.snapshot.summary.push('\n');
            handover
                .snapshot
                .summary
                .push_str(r#"{"error":"invalid_tool_batch","consecutive":4,"executed":false}"#);
        }
        let snapshot = ExchangeSnapshot {
            handover: Arc::new(handover),
            response: ResponseBinding {
                exchange,
                origin: self.proposal_origin(),
            },
            surface: self.binding.reference,
            deadline: Some(deadline),
            playback_precision: audio
                .as_ref()
                .map(|a| a.playback_precision())
                .unwrap_or_default(),
            playback: None,
            heard_revision: self.heard_revision,
            tool: None,
        };
        let (projection, tool_delta, correction_reset, events) =
            ExchangeContext::open_with_tool_delta(
                snapshot,
                move || audio.as_ref()?.raw_playback_position(),
                || {
                    brain::STILL_EXPORT.sync_scope(still_enabled, || {
                        self.models.brain.open(ctx, inputs.boxed())
                    })
                },
            );
        Dialogue {
            projection,
            tool_delta: Some(tool_delta),
            correction_reset,
            still_enabled,
            playing: None,
            epoch: None,
            memory_reload: None,
            frames: TransmittedObservations::default(),
            baseline: None,
            offered: Default::default(),
            acknowledged: None,
            motion: Default::default(),
            input,
            events: events.fuse().peekable(),
            pending_feedback: VecDeque::new(),
            unread_feedback,
            feedback_drained,
            pending_audio: VecDeque::new(),
            forwarding_drops: 0,
            paint: None,
            finishing: 0,
            eof: false,
            deferred: VecDeque::new(),
            stream_generation: self.status.generation_id,
            committed: self.proposal_origin(),
            exchange,
            _cancel: cancel,
            deadline: Some(deadline),
            dormant: false,
        }
    }

    pub(in crate::control::owner) fn record_heard_prefix(&mut self) {
        if let Some(playing) = self
            .dialogue
            .as_mut()
            .and_then(|brain| brain.playing.take())
            && let Some(audio) = &self.audio
        {
            audio.interrupted(crate::audio::heard_prefix(
                playing.key,
                playing.submitted,
                audio.snapshot_playback(playing.key),
            ));
        }
    }

    async fn cancel_stream_speech(&mut self) {
        let Some(mut speech) = self.stream_speech.take() else {
            return;
        };
        if let Some(turn) = &mut self.turn {
            turn.utterance.speech_interrupted = true;
        }
        if self.playback.is_some() {
            self.clear_playback();
        }
        let heard = match speech.interrupt().await {
            Ok(heard) => heard,
            Err(error) => {
                self.report_error(error);
                speech.confirmed_prefix()
            }
        };
        self.retain_heard_prefix(&heard.text);
    }

    fn candidate_speech(&mut self) {
        let preview = self.speech_preview();
        if let Some(mic) = &mut self.speech {
            mic.preview = preview;
            mic.started_in = Some(self.status.generation_id);
            if let Some(audio) = &self.audio {
                audio.duck_playback();
            }
        }
    }

    async fn barge_in(&mut self, objective: String) {
        self.record_heard_prefix();
        if self.models.capabilities.brain_audio_input
            && let Some(mut brain) = self.dialogue.take()
        {
            // The opening PCM is already on this socket. Detach it during
            // cleanup so a drained job cannot reply to a withdrawn tool.
            let microphone = self.speech.take();
            brain.deferred.clear();
            brain.pending_feedback.clear();
            brain.clear_delivery();
            brain.frames = TransmittedObservations::default();
            // The old turn's frame is gone, but the retained connection still
            // requires delivery receipts. Legacy streams never start an epoch.
            if brain.epoch.is_some() {
                brain.frames.begin_epoch(None, self.status.scene_revision);
            }
            brain.advance_finished_turns();
            // A redirect can retain the existing voice grant, never mint one.
            let voice = self.voice_grant.take();
            if self.interrupt(Running).await.is_ok() {
                self.voice_grant = voice;
                self.speech = microphone;
                self.begin_turn();
                if let Err(error) = self.context.try_set_objective(self.turn_id, objective) {
                    self.brain_error(error.into()).await;
                    return;
                }
                let task = self.turn.as_mut().unwrap();
                let Some(deadline) = task.start_response(self.brain_timeout) else {
                    self.brain_error(ModelError::DeadlineExceeded.into()).await;
                    return;
                };
                // An interactive socket already retired its interrupted response.
                if brain.epoch.is_none() {
                    brain.exchange.stream_turn += 1;
                }
                brain.deadline = Some(deadline);
                brain.committed = self.proposal_origin();
                self.dialogue = Some(brain);
                if let Err(error) = self.present().await {
                    self.fail_control(error).await;
                }
            } else if self.status.state == Ready {
                self.redirect_deadlines = None;
                self.speech = microphone;
                if self.speech.is_some() {
                    self.status.state = Listening;
                }
                if let Some(grant) = voice {
                    self.authority.release(grant.id);
                }
                let _ = self.present().await;
            }
        }
    }

    pub(in crate::control::owner) fn respond(
        &mut self,
        mut reply: Destination,
        mut result: Result<ResultMsg, ControlError>,
    ) {
        if self.resume_gate == ResumeGate::HandoffPending {
            reply.inline = None;
            reply.post_frame = None;
            reply.tool = None;
        }
        if let Some(lease) = reply.grant.take() {
            self.authority.release(lease.id);
        }
        if reply.external {
            if self.shell.running()
                && matches!(
                    result,
                    Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. }))
                )
            {
                self.record_outcome(CommandOutcome::Planned);
            }
            self.external_result(result, reply.inline.map(|image| *image));
            return;
        }
        let mut recovery_hint = None;
        if reply.tool.is_some()
            && let Some(task) = &mut self.turn
        {
            let failed = matches!(
                &result,
                Err(_)
                    | Ok(ResultMsg::Failed(_)
                        | ResultMsg::Nack { .. }
                        | ResultMsg::Block(BlockOutcome::Aborted { .. }))
            );
            task.failed_actions.finish(failed);
            if failed {
                recovery_hint = task.failed_actions.recovery_hint();
            }
        }
        if !reply.local() && (self.instant_turn || reply.tool.is_some()) {
            let step_failed = matches!(
                &result,
                Err(_)
                    | Ok(ResultMsg::Failed(_)
                        | ResultMsg::Nack { .. }
                        | ResultMsg::AppliedUnverified { .. }
                        | ResultMsg::Block(BlockOutcome::Aborted { .. }))
            );
            if step_failed {
                self.pending_replay_step = None;
                if let Some((task_key, app_key)) = self.active_replay_key.take() {
                    self.semantic_replay.invalidate(&task_key, &app_key);
                }
            } else {
                if self.active_replay_key.is_some() {
                    self.active_replay_key = None;
                }
                if matches!(
                    &result,
                    Ok(ResultMsg::Executed { .. }
                        | ResultMsg::Verified(Evidence {
                            verdict: Verdict::Confirmed { .. },
                            ..
                        }))
                ) && let Some((task_key, app_key, step)) = self.pending_replay_step.take()
                {
                    self.semantic_replay.record(&task_key, &app_key, vec![step]);
                }
            }
            match &result {
                Err(ControlError::Model(ModelError::Cancelled)) => {
                    self.record_outcome(CommandOutcome::Cancelled)
                }
                Ok(
                    ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Verified(Evidence {
                        verdict: Verdict::Uncertain { .. },
                        ..
                    }),
                ) => self.record_outcome(CommandOutcome::AppliedUnverified),
                Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. })) => {
                    self.record_outcome(CommandOutcome::Planned)
                }
                Ok(ResultMsg::Nack { .. }) if reply.discovery => {}
                Ok(
                    ResultMsg::Verified(Evidence {
                        verdict: Verdict::Confirmed { .. },
                        ..
                    })
                    | ResultMsg::Executed { .. }
                    | ResultMsg::StillExported { .. }
                    | ResultMsg::Block(BlockOutcome::Completed {
                        completed_steps: 1..,
                    }),
                ) => self.command_acted = true,
                Err(error) => self.record_failure(FailureDetail::from_control(error)),
                _ => self.record_outcome(CommandOutcome::Failed),
            }
        }
        if let Ok(ResultMsg::Executed { timings, .. }) = &mut result {
            timings.queued = reply.queued;
        }
        let autonomous = self.autonomous();
        let pending_finish = if reply.tool.is_some() {
            self.pending_finish_summary.take()
        } else {
            None
        };
        if reply.tool.is_some()
            && let Some(summary) = pending_finish
            && finish_summary_completes(self.config.task_kind, autonomous, &result)
            && self.turn.is_some()
            && self.dialogue.is_some()
            && !self.turn.as_ref().unwrap().finished
        {
            self.reset_response();
            let utterance = &mut self.turn.as_mut().unwrap().utterance;
            if let Some(visible) = utterance
                .append_visible(&summary, self.config.visible_reply_bytes)
                .filter(|t| !t.trim().is_empty())
            {
                utterance.commit();
                let _ = self.events.send(SessionEvent::Text(visible));
            }
            let task = self.turn.as_mut().unwrap();
            task.schema_streak = 0;
            task.utterance.speech_interrupted = false;
            task.finished = true;
            task.deadlines.response_end = None;
            self.record_outcome(CommandOutcome::Completed);
            self.dialogue.as_mut().unwrap().finishing = 1;
            return;
        }
        if let (Some(command_id), Some(brain)) = (reply.tool, &mut self.dialogue)
            && brain.connected()
        {
            // Even refusal must not implicitly upload the clean source or a local error.
            let mut result = match &result {
                Ok(msg @ ResultMsg::StillExported { .. }) => msg.clone(),
                _ if reply.still => ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into()),
                Ok(msg) => msg.clone(),
                Err(error) => ResultMsg::Failed(error.to_string()),
            };
            if let Some(hint) = recovery_hint {
                match &mut result {
                    ResultMsg::Failed(reason) if !reason.contains(hint) => reason.push_str(hint),
                    ResultMsg::Nack { reason, .. } if !reason.contains(hint) => {
                        reason.push_str(hint)
                    }
                    _ => {}
                }
            }
            let frame = self.last.as_ref().filter(|_| {
                !reply.still
                    && !reply.discovery
                    && !matches!(result, ResultMsg::StillExported { .. })
            });
            if let (Some(frame), Some(pt)) = (frame, reply.inspect_zoom)
                && (frame.bounds.width > 1280 || frame.bounds.height > 860)
            {
                let roi = crate::models::brain::media::focus_crop_rect(frame.bounds, pt);
                self.context
                    .set_screen_zoom(frame.observation_id, Some(roi));
            }
            if let Some(task) = &mut self.turn {
                task.deadlines.wait_end = None;
                task.deadlines.action_end = None;
                // A synchronous refusal can precede the next buffered sibling.
                // Only the final result starts a response on inline transports.
                if brain.finishing == 0
                    && !brain.deferred.iter().any(|s| s.envelope().is_some())
                    && match std::pin::Pin::new(&mut brain.events).peek().now_or_never() {
                        Some(Some(Ok(BrainEvent::Update { update, .. }))) => {
                            matches!(update, Update::Cancelled(_))
                        }
                        Some(Some(Ok(BrainEvent::UtteranceComplete))) => false,
                        _ => true,
                    }
                {
                    if autonomous && let Err(reason) = task.end_response() {
                        task.stop_reason = Some(ModelError::NoProgress(reason.into()));
                        return;
                    }
                    let Some(deadline) = task.start_response(self.brain_timeout) else {
                        task.stop_reason = Some(ModelError::DeadlineExceeded);
                        return;
                    };
                    brain.deadline = Some(deadline);
                    brain.refresh_projection(
                        &self.context,
                        self.config.task_kind,
                        self.heard_revision,
                    );
                }
            }
            brain.enqueue(
                BrainInput::ToolResult { command_id, result },
                frame,
                self.status.scene_revision,
            );
            self.reset_response();
        }
        if let Some(caller) = reply.caller {
            let _ =
                caller.send(result.map(|message| (message, reply.post_frame.map(|frame| *frame))));
        } else if reply.command_reply.is_some() || self.instant_turn {
            let outcome = result.and_then(|msg| match msg {
                // A keyboard shortcut can legitimately leave pixels unchanged.
                // Keep AppliedUnverified in the report for both typed and spoken input.
                ResultMsg::AppliedUnverified { ref reason, .. }
                    if reply.command_reply.is_some()
                        || (self.instant_turn
                            && self.command_origin == Some(CommandOrigin::CommittedSpeech)
                            && reason == KEY_DELIVERED) =>
                {
                    Ok(())
                }
                ResultMsg::Failed(reason)
                | ResultMsg::AppliedUnverified { reason, .. }
                | ResultMsg::Block(BlockOutcome::Aborted { reason, .. }) => {
                    Err(ControlError::InvalidRequest(reason))
                }
                ResultMsg::Nack { reason, .. } if !reply.discovery => {
                    Err(ControlError::InvalidRequest(reason))
                }
                _ => Ok(()),
            });
            if outcome.is_ok() && self.report.outcome == CommandOutcome::Incomplete {
                self.record_outcome(CommandOutcome::Completed);
            }
            if let Some(caller) = reply.command_reply {
                let _ = caller.send(outcome);
            } else if let Err(error) = outcome {
                self.report_error(error);
            }
        }
    }

    async fn brain_error(&mut self, error: DialogueError) {
        let detail = match &error {
            DialogueError::Model(e) => FailureDetail::from_model(e),
            DialogueError::Limit(_) => {
                FailureDetail::new(FailureStage::Brain, FailureKind::Rejected)
            }
        };
        if self
            .turn
            .as_ref()
            .is_some_and(|task| task.utterance.output.load() == OutputState::OutputCommitted)
            && matches!(
                self.report.outcome,
                CommandOutcome::Incomplete | CommandOutcome::AppliedUnverified
            )
            && !matches!(error, DialogueError::Model(ModelError::Cancelled))
        {
            let task = self.turn.as_mut().unwrap();
            task.utterance.close(true);
            task.utterance.speech_interrupted = false;
            self.report.failure = Some(detail);
            self.report_error(error);
            let _ = self.end_task().await;
            return;
        }
        self.fail_task(error, detail).await;
    }

    // A tool result or a correction starts a fresh response in the same turn.
    fn reset_response(&mut self) {
        if let Some(mut speech) = self.stream_speech.take() {
            speech.abort_now();
            self.retain_heard_prefix(&speech.confirmed_prefix().text);
        }
        self.stream_speech_closed = false;
        if let Some(turn) = &mut self.turn {
            turn.utterance.close(false);
            let heard = std::mem::take(&mut turn.utterance.heard);
            turn.utterance = session::Utterance::default();
            turn.utterance.heard = heard;
        }
    }

    pub(in crate::control::owner) async fn brain_event(
        &mut self,
        step: Result<BrainStep, DialogueError>,
    ) {
        // The first PCM opens only recognition. A provisional stream owns
        // no observation, execution grant or committed turn.
        let provisional = self
            .dialogue
            .as_ref()
            .is_some_and(|d| d.committed.turn_id == 0);
        if provisional {
            match &step {
                Ok(BrainStep::Event(
                    BrainEvent::InputTranscript(_) | BrainEvent::EpochStarted { .. },
                    _,
                )) => {}
                Err(_)
                | Ok(
                    BrainStep::Disconnected
                    | BrainStep::Cancelled
                    | BrainStep::Event(
                        BrainEvent::UtteranceComplete
                        | BrainEvent::Update { .. }
                        | BrainEvent::TaskFinish(_),
                        _,
                    ),
                ) => {
                    self.dialogue = None;
                    if let Err(error) = step {
                        self.report_error(error);
                    }
                    return;
                }
                _ => return,
            }
        }
        if self.turn.as_ref().is_some_and(|task| task.finished) {
            match &step {
                Ok(BrainStep::Event(
                    BrainEvent::Interrupted
                    | BrainEvent::Update {
                        update: Update::Ready(Action::Stop),
                        ..
                    },
                    _,
                )) => {}
                Err(_) | Ok(BrainStep::Cancelled | BrainStep::Disconnected) => {
                    if let Some(brain) = &mut self.dialogue {
                        brain.eof = true;
                    }
                    return;
                }
                _ => return,
            }
        }
        let (event, stream) = match step {
            Ok(BrainStep::Cancelled) => {
                self.record_outcome(CommandOutcome::Cancelled);
                let _ = self.end_task().await;
                return;
            }
            Ok(BrainStep::ToolDelta) => {
                self.stream_speech_closed = true;
                self.cancel_stream_speech().await;
                if let Some(turn) = &mut self.turn
                    && turn.utterance.output.load() == OutputState::Draft
                {
                    turn.utterance.clear_answer();
                }
                return;
            }
            Ok(BrainStep::CorrectionReset(ack)) => {
                let Some(task) = &mut self.turn else { return };
                if task.utterance.output.load() != OutputState::Draft {
                    self.brain_error(ModelError::Protocol("incomplete".into()).into())
                        .await;
                    return;
                }
                let rotate = match brain::Recovery::schema(&mut task.schema_streak) {
                    Ok(rotate) => rotate,
                    Err(error) => {
                        self.brain_error(error.into()).await;
                        return;
                    }
                };
                self.reset_response();
                if rotate {
                    // Drop the original exchange before opening one bounded continuation.
                    self.dialogue = None;
                    self.start_turn(BrainInput::Continue);
                } else {
                    let _ = ack.send(());
                }
                return;
            }
            Ok(BrainStep::Event(event, origin)) => (event, origin),
            Ok(BrainStep::Disconnected) => {
                if self.dialogue.as_ref().is_some_and(|brain| brain.dormant) {
                    self.dialogue = None;
                } else {
                    self.brain_error(ModelError::Transport("Brain disconnected".into()).into())
                        .await;
                }
                return;
            }
            Err(error) => {
                self.brain_error(error).await;
                return;
            }
        };
        let origin = stream.proposal;
        let exchange = stream.exchange;
        if matches!(event, BrainEvent::Update { ref update, .. }
            if !matches!(update, Update::Cancelled(_) | Update::Ready(Action::Stop)))
            && self.spending_limit_reached()
        {
            self.fail_control("Session spending limit reached").await;
            return;
        }
        let event = match event {
            BrainEvent::FrameReceipt { epoch, delivery } => {
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch != Some(epoch)
                    || delivery.source.surface_id != self.binding.reference.surface_id
                    || delivery.recipient
                        != crate::models::FrameRecipient::Inference(brain.exchange)
                    || brain.baseline.is_some_and(|base| {
                        base.frame.stream_generation == delivery.frame.stream_generation
                            && delivery.frame.sequence <= base.frame.sequence
                    })
                {
                    return;
                }
                let Some(ack) =
                    delivery.inference_ack(brain.exchange, delivery.frame, brain.baseline)
                else {
                    return;
                };
                if delivery.acknowledged_baseline.is_none() {
                    brain.baseline = Some(delivery);
                }
                self.emit(SessionFact::ViewDelivered {
                    view_id: crate::desktop::ViewId(delivery.frame.sequence),
                    delivery,
                });
                BrainEvent::FrameDelivery {
                    epoch,
                    delivery: ack,
                }
            }
            event => event,
        };
        match event {
            BrainEvent::FrameReceipt { .. } => unreachable!(),
            BrainEvent::WaitingOnModel { elapsed_ms } => {
                tracing::warn!(target: "deskdive::control", elapsed_ms, "waiting_on_model");
                self.feedback().send(HudCueKind::Phase(HudPhase::Waiting));
            }
            BrainEvent::InputTranscript(text) => {
                if let Some(emit) = &self.runtime.transcript {
                    emit(TranscriptEntry::Final(&text));
                }
                if text.len() > MAX_OBJECTIVE_BYTES {
                    if provisional {
                        self.dialogue = None;
                        self.report_error(OBJECTIVE_OVERFLOW);
                    } else if self.permits(&origin) && self.context.objective.is_none() {
                        self.brain_error(ModelError::Protocol(OBJECTIVE_OVERFLOW.into()).into())
                            .await;
                    } else {
                        self.report_error(OBJECTIVE_OVERFLOW);
                    }
                    return;
                }
                if self.models.capabilities.brain_audio_input
                    && self.speech.is_some()
                    && (provisional || self.permits(&origin))
                {
                    if self.spoken_control(&text).await {
                        return;
                    }
                    if provisional {
                        if let Some(brain) = self.dialogue.as_mut().filter(|b| b.epoch.is_some()) {
                            // A completed recognition turn has no tool authority.
                            // Reuse its idle socket only after addressability passes.
                            brain.exchange.stream_turn += 1;
                            brain.dormant = true;
                            brain.deadline = None;
                        } else {
                            self.dialogue = None;
                        }
                    }
                    let command = addressed(&self.config, &text)
                        .unwrap_or_default()
                        .to_owned();
                    self.check_address(text, command, true);
                } else if self.permits(&origin)
                    && self.context.objective.is_none()
                    && let Err(error) = self.context.try_set_objective(self.turn_id, text)
                {
                    self.brain_error(error.into()).await;
                }
            }
            BrainEvent::FrameDelivery { epoch, delivery } => {
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch == Some(epoch) {
                    let revision = self.status.scene_revision;
                    self.bytes_avoided += brain.acknowledge(delivery, revision) as u64;
                }
            }
            BrainEvent::EpochStarted {
                connection_id,
                prompt_epoch,
            } => {
                let brain = self.dialogue.as_mut().unwrap();
                let started = PromptEpoch {
                    connection_id,
                    prompt_epoch,
                };
                if brain.epoch != Some(started) {
                    if brain.epoch.is_some() {
                        brain.clear_delivery();
                        if let Some(frame) = self.last.as_ref() {
                            brain.offer(frame, self.status.scene_revision);
                        }
                    }
                    brain
                        .frames
                        .begin_epoch(self.last.as_ref(), self.status.scene_revision);
                    if brain
                        .epoch
                        .is_some_and(|old| old.connection_id != connection_id)
                    {
                        brain.exchange.stream_turn = 1;
                    }
                    brain.paint = None;
                    brain.epoch = Some(started);
                    brain.baseline = None;
                    brain.exchange.connection_id = connection_id;
                    brain.exchange.prompt_epoch = prompt_epoch;
                    brain.flush_memory();
                    let exchange = brain.exchange;
                    if let Some(summary) = self.replacement_summary.take() {
                        self.context.finish_flush(&summary);
                    }
                    if self.permits(&origin) {
                        self.emit(SessionFact::ExchangeBound { origin, exchange });
                    }
                    if matches!(self.input_use, InputUse::Pointing(_)) {
                        self.remote.hint = None;
                        self.input_use = InputUse::Free;
                        self.hint_repaint = Some(self.paint_pointing());
                    }
                }
            }
            BrainEvent::BarrierReady(rotation) => {
                // The socket can revoke a grant without emitting a turn event.
                // Recheck each offer. An empty input queue excludes a queued grant.
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch == Some(rotation.epoch())
                    && brain.idle()
                    && brain.pending_audio.is_empty()
                    && brain.input.capacity() == brain.input.max_capacity()
                    && self.job.is_none()
                    && self.active_command.is_none()
                    && !self.has_partial
                    && self.playback.is_none()
                    && self.audio_queue.is_empty()
                    && !self.audio.as_ref().is_some_and(|audio| audio.is_playing())
                {
                    let _ = brain.input.try_send(BrainInput::RotateEpoch(rotation));
                }
            }
            BrainEvent::Update { envelope, update } => {
                self.submit_brain_tool(envelope, update, origin, exchange)
                    .await;
            }
            BrainEvent::Audio(pcm) => {
                if !pcm.is_empty()
                    && let Some(task) = &mut self.turn
                {
                    if !task.utterance.commit() {
                        return;
                    }
                    task.utterance.audio = true;
                }
                if self.audio.is_none() {
                    return;
                }
                let queued_samples: usize = self.audio_queue.iter().map(|(_, pcm)| pcm.len()).sum();
                if self.audio_queue.len() >= MAX_AUDIO_CHUNKS
                    || queued_samples.saturating_add(pcm.len()) > MAX_AUDIO_SAMPLES
                {
                    self.brain_error(DialogueError::Limit("Too many queued audio chunks"))
                        .await;
                    return;
                }
                self.audio_queue.push_back((exchange.stream_turn, pcm));
                self.start_playback();
            }
            BrainEvent::FinishHint(summary) => {
                if self.permits(&origin) && !summary.trim().is_empty() {
                    self.pending_finish_summary = Some(summary);
                }
            }
            BrainEvent::TaskFinish(finish) => {
                if !self.permits(&origin) || self.turn.as_ref().is_some_and(|task| task.finished) {
                    return;
                }
                let brain = self.dialogue.as_ref().unwrap();
                if !self.autonomous()
                    || brain.exchange != exchange
                    || self.active_command.is_some()
                    || self.job.is_some()
                    || self.block.is_some()
                    || self.attempt.is_some()
                    || !self.held.clear()
                    || self.holding.is_some()
                    || finish.summary.trim().is_empty()
                    || brain.deferred.iter().any(|step| step.envelope().is_some())
                {
                    self.brain_error(
                        ModelError::Protocol("Invalid standalone finish".into()).into(),
                    )
                    .await;
                    return;
                }
                let utterance = &self.turn.as_ref().unwrap().utterance;
                let published = utterance.output.load() == OutputState::OutputCommitted
                    && utterance.answer.trim() == finish.summary.trim();
                if !published {
                    self.reset_response();
                    let utterance = &mut self.turn.as_mut().unwrap().utterance;
                    let Some(summary) = utterance
                        .append_visible(&finish.summary, self.config.visible_reply_bytes)
                        .filter(|text| !text.trim().is_empty())
                    else {
                        self.brain_error(
                            ModelError::Protocol("Empty finish summary".into()).into(),
                        )
                        .await;
                        return;
                    };
                    utterance.commit();
                    let _ = self.events.send(SessionEvent::Text(summary));
                }
                let task = self.turn.as_mut().unwrap();
                task.schema_streak = 0;
                task.utterance.speech_interrupted = false;
                task.finished = true;
                task.deadlines.response_end = None;
                self.record_outcome(match finish.status {
                    FinishDisposition::Completed => CommandOutcome::Completed,
                    FinishDisposition::Blocked => CommandOutcome::Blocked,
                });
                self.dialogue.as_mut().unwrap().finishing = 1;
            }
            BrainEvent::UtteranceComplete => {
                if matches!(self.input_use, InputUse::Pointing(_)) {
                    self.retire_pointing();
                    self.hint_repaint = Some(self.paint_pointing());
                }
                if let Some(task) = &mut self.turn {
                    task.deadlines.response_end = None;
                    if !task.utterance.answer.is_empty()
                        && task
                            .utterance
                            .output
                            .transition(OutputState::Draft, OutputState::OutputCommitted)
                    {
                        let _ = self
                            .events
                            .send(SessionEvent::Text(task.utterance.visible_text()));
                    }
                }
                self.dialogue.as_mut().unwrap().finishing += 1;
            }
            // Some providers emit this on VAD alone. A transcript still has to
            // pass addressability before it can supersede an active task.
            BrainEvent::Interrupted => {
                self.candidate_speech();
                // Match the wire's retired turn without retiring the Task.
                if let Some(brain) = self.dialogue.as_mut().filter(|b| b.epoch.is_some()) {
                    brain.exchange.stream_turn += 1;
                }
            }
            BrainEvent::ToolWithdrawn {
                command_id,
                turn_id,
            } => {
                let Some(brain) = &mut self.dialogue else {
                    return;
                };
                let authority = &brain.committed;
                if authority.session_id != self.status.session_id
                    || authority.generation_id != self.status.generation_id
                {
                    return;
                }
                let tool = ToolCall {
                    command_id,
                    origin,
                    exchange: Some(ExchangeRef {
                        stream_turn: turn_id,
                        ..exchange
                    }),
                };
                if self.active_command.as_ref() == Some(&tool) {
                    // Sibling calls in the same turn still need their own results.
                    brain.deferred.retain(|step| {
                        !step.envelope().is_some_and(|(e, queued_turn)| {
                            queued_turn == turn_id && e.command_id == tool.command_id
                        })
                    });
                    brain.deadline = self.turn.as_ref().map(|t| {
                        t.deadlines
                            .response_end
                            .unwrap_or_else(|| t.active_stream_deadline())
                    });
                    self.cancel_work();
                    self.audio_queue
                        .retain(|(chunk_turn, _)| *chunk_turn != turn_id);
                    let stop_audio = self.playing_turn == Some(turn_id);
                    if stop_audio {
                        self.record_heard_prefix();
                        self.clear_playback();
                    }
                    if let Err(error) = self
                        .drain_cancelled(stop_audio, ModelError::Cancelled.into())
                        .await
                    {
                        self.fail_control(error).await;
                    } else {
                        self.start_playback();
                        self.feedback().send(HudCueKind::ActionFinished);
                    }
                    return;
                }
                let queued = brain.deferred.len();
                brain.deferred.retain(|step| {
                    !step.envelope().is_some_and(|(e, queued_turn)| {
                        queued_turn == turn_id
                            && e.command_id == tool.command_id
                            && e.session_id == authority.session_id
                            && e.generation_id == authority.generation_id
                    })
                });
                if brain.deferred.len() != queued {
                    self.deferred_withdrawn();
                }
            }
            BrainEvent::TextDelta(text) => {
                if self.stream_speech_closed {
                    return;
                }
                let Some(mut delta) = self
                    .turn
                    .as_mut()
                    .filter(|turn| turn.origin == origin)
                    .and_then(|turn| {
                        turn.utterance
                            .append_visible(&text, self.config.visible_reply_bytes)
                    })
                else {
                    return;
                };
                let utterance = &self.turn.as_ref().unwrap().utterance;
                let streaming = self
                    .runtime
                    .voice_output
                    .as_ref()
                    .is_some_and(|v| v.stream_sentences())
                    && !self.models.capabilities.brain_audio_output
                    && self.audio.is_some();
                if streaming && utterance.output.load() == OutputState::Draft {
                    if !crate::models::voice_output::first_sentence_ready(&utterance.answer) {
                        return;
                    }
                    delta = utterance.visible_text();
                }
                if !utterance.commit() {
                    return;
                }
                if streaming
                    && !blocked(self.status.state)
                    && !self.protected_input
                    && !self.shell.running()
                    && let Some(audio) = self.audio.clone()
                {
                    if self.stream_speech.is_none() {
                        let key = self.playback_key();
                        if let Ok(Some(speech)) = crate::models::voice_output::stream_sentences(
                            self.runtime.voice_output.clone(),
                            false,
                            audio,
                            key,
                            false,
                        ) {
                            self.stream_speech = Some(speech);
                        }
                    }
                    if let Some(speech) = &mut self.stream_speech {
                        // SentenceSpeech owns the consumed byte offset, including
                        // any suffix held back by synthesis backpressure.
                        speech.on_visible_text(&self.turn.as_ref().unwrap().utterance.answer);
                    }
                }
                let _ = self.events.send(SessionEvent::Text(delta));
            }
        }
    }

    // The codec validates the whole batch before passing a standalone HoldSpec.
    // Its ordinary key or click form is for admission only.
    async fn submit_brain_tool(
        &mut self,
        envelope: Envelope,
        tool: Update,
        origin: ProposalOrigin,
        exchange: ExchangeRef,
    ) {
        let (update, brain_hold) = match tool {
            Update::Hold(spec) => {
                if self.config.task_kind != TaskKind::Run
                    || self.block.is_some()
                    || self.job.is_some()
                    || self.attempt.is_some()
                    || self.active_command.is_some()
                    || !self.permits(&origin)
                    || self.spending_limit_reached()
                    || !self.desktop.supports_hold()
                    || !spec.authorized(self.remote.registry.max_hold_ms())
                    || !crate::surface::external::valid_hold(&spec.inputs)
                    || self.dialogue.as_ref().is_none_or(|brain| {
                        brain.dormant
                            || brain.exchange != exchange
                            || brain.deferred.iter().any(|step| step.envelope().is_some())
                    })
                {
                    self.respond(
                        Destination {
                            tool: Some(envelope.command_id),
                            exchange: Some(exchange),
                            ..Destination::new(origin)
                        },
                        Ok(ResultMsg::Failed("hold_unavailable".into())),
                    );
                    return;
                }
                (spec.safety_update(), Some(Box::new(spec)))
            }
            update => (update, None),
        };
        if !matches!(update, Update::Cancelled(_))
            && (self.stream_speech.is_some() || !self.stream_speech_closed)
            && self
                .runtime
                .voice_output
                .as_ref()
                .is_some_and(|v| v.stream_sentences())
        {
            self.stream_speech_closed = true;
            self.cancel_stream_speech().await;
        }
        if matches!(update, Update::Cancelled(_))
            && self
                .dialogue
                .as_mut()
                .is_some_and(|brain| brain.prune(&envelope))
        {
            self.deferred_withdrawn();
            return;
        }
        let tool = (!matches!(
            update,
            Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_)
        ))
        .then(|| envelope.command_id.clone());
        if tool.is_some()
            && let Some(task) = &mut self.turn
        {
            if !task.failed_actions.begin(&update) {
                self.brain_error(
                    ModelError::NoProgress("Repeated failed desktop action".into()).into(),
                )
                .await;
                return;
            }
            task.response.tool = true;
            task.deadlines.response_end = None;
            let brain = self.dialogue.as_mut().unwrap();
            brain.deadline = Some(task.active_stream_deadline());
        }
        self.submit(
            envelope,
            update,
            Destination {
                tool,
                brain_hold,
                exchange: Some(exchange),
                ..Destination::new(origin)
            },
        )
        .await;
    }

    fn playback_key(&self) -> PlaybackKey {
        static NEXT_OUTPUT: AtomicU64 = AtomicU64::new(1);
        PlaybackKey {
            epoch: self
                .dialogue
                .as_ref()
                .and_then(|brain| brain.epoch)
                .map(|e| e.prompt_epoch)
                .unwrap_or_default(),
            output_id: OutputId(NEXT_OUTPUT.fetch_add(1, Ordering::Relaxed)),
        }
    }

    pub(in crate::control::owner) fn speak_final(&mut self, text: &str) {
        use crate::models::voice_output;
        let brain_audio = self.models.capabilities.brain_audio_output;
        let (Some(output), Some(audio)) = (self.runtime.voice_output.clone(), self.audio.clone())
        else {
            return;
        };
        if !voice_output::eligible(true, brain_audio, text) {
            return;
        }
        let key = self.playback_key();
        let text = text.to_owned();
        // Owner drops this future on interruption, just like queued Brain audio.
        self.playback = Some(Box::pin(async move {
            if let Err(_error) = voice_output::play_final(
                Some(output.as_ref()),
                brain_audio,
                &text,
                audio.as_ref(),
                key,
            )
            .await
            {
                tracing::warn!(
                    target: "deskdive::control::owner::dialogue",
                    "voice_output_unavailable"
                );
            }
            Ok(())
        }));
    }

    pub(in crate::control::owner) fn start_playback(&mut self) {
        if self.playback.is_none()
            && let Some((turn_id, pcm)) = self.audio_queue.pop_front()
            && let Some(audio) = self.audio.clone()
        {
            self.playing_turn = Some(turn_id);
            let key = self.playback_key();
            let brain = self.dialogue.as_mut().expect("queued brain audio");
            let epoch = brain.epoch.map(|e| e.prompt_epoch).unwrap_or_default();
            if brain
                .playing
                .as_ref()
                .is_none_or(|p| p.turn != turn_id || p.key.epoch != epoch)
            {
                brain.playing = Some(Playing {
                    turn: turn_id,
                    key,
                    submitted: 0,
                });
            }
            let playing = brain.playing.as_mut().unwrap();
            let first = playing.submitted == 0;
            playing.submitted += pcm.len();
            let key = playing.key;
            if first {
                self.emit_timeline(ControlTimelineEvent::FirstPlayback {
                    at_ns: crate::recording::audio::timestamp_ns(),
                    precision: audio.playback_precision(),
                });
            }
            self.playback = Some(Box::pin(
                async move { audio.play_keyed_24k(key, pcm).await },
            ));
        }
    }

    pub(in crate::control::owner) fn draining_audio(&mut self) -> bool {
        if let Some(brain) = &mut self.dialogue
            && brain.finishing > 0
            && brain.idle()
            && self.job.is_none()
        {
            if self.audio.as_ref().is_some_and(|audio| audio.is_playing()) {
                return true;
            }
            // Retire the key before publishing the next response or rotation grant.
            brain.playing = None;
            self.playing_turn = None;
        }
        false
    }

    fn autonomous(&self) -> bool {
        self.config.task_kind == TaskKind::Run
            && self.models.capabilities.declared.structured_tools
                != crate::models::StructuredTools::None
    }

    pub(in crate::control::owner) async fn dialogue_ready(&mut self) -> bool {
        if let Some(error) = self.turn.as_mut().and_then(|t| t.stop_reason.take()) {
            self.brain_error(error.into()).await;
            return false;
        }
        let Some(brain) = self.dialogue.as_ref().filter(|brain| !brain.dormant) else {
            return true;
        };
        let Some(task) = self.turn.as_ref() else {
            return false;
        };
        if task.finished {
            return true;
        }
        if brain.finishing == 0 || !brain.idle() || self.job.is_some() || self.attempt.is_some() {
            return false;
        }
        if !self.autonomous() {
            // A presentation or a text-only route has no finish tool.
            if self.report.outcome == CommandOutcome::Incomplete
                && (task.utterance.audio
                    || !task.utterance.answer.trim().is_empty()
                    || self.command_acted)
            {
                self.record_outcome(CommandOutcome::Completed);
            }
            return true;
        }
        if !brain.connected() {
            self.brain_error(ModelError::Transport("Brain disconnected".into()).into())
                .await;
            return false;
        }
        let decision = self.turn.as_mut().unwrap().end_response();
        match decision {
            Ok(session::ResponseDecision::Continue) => {}
            Ok(session::ResponseDecision::Settle) => {
                let (answered, commit_text) = {
                    let task = self.turn.as_mut().unwrap();
                    let has_text = !task.utterance.answer.trim().is_empty();
                    let commit_text = if has_text
                        && task
                            .utterance
                            .output
                            .transition(OutputState::Draft, OutputState::OutputCommitted)
                    {
                        Some(task.utterance.visible_text())
                    } else {
                        None
                    };
                    task.utterance.speech_interrupted = false;
                    task.finished = true;
                    task.deadlines.response_end = None;
                    (
                        task.utterance.audio || has_text || self.command_acted,
                        commit_text,
                    )
                };
                if let Some(text) = commit_text {
                    let _ = self.events.send(SessionEvent::Text(text));
                }
                if self.report.outcome == CommandOutcome::Incomplete
                    && self.report.failure.is_none()
                    && answered
                {
                    self.record_outcome(CommandOutcome::Completed);
                }
                return true;
            }
            Err(reason) => {
                self.brain_error(ModelError::NoProgress(reason.into()).into())
                    .await;
                return false;
            }
        }
        let task = self.turn.as_mut().unwrap();
        let Some(deadline) = task.start_response(self.brain_timeout) else {
            self.brain_error(ModelError::DeadlineExceeded.into()).await;
            return false;
        };
        if !task.utterance.answer.trim().is_empty() {
            task.committed_answer = Some(std::mem::take(&mut task.utterance.answer));
        }
        self.reset_response();
        let brain = self.dialogue.as_mut().unwrap();
        brain.advance_finished_turns();
        brain.deadline = Some(deadline);
        brain.refresh_projection(&self.context, self.config.task_kind, self.heard_revision);
        let exchange = brain.exchange;
        brain.enqueue(
            BrainInput::Continue,
            self.last.as_ref(),
            self.status.scene_revision,
        );
        self.emit(SessionFact::ExchangeBound {
            origin: self.proposal_origin(),
            exchange,
        });
        false
    }

    pub(in crate::control::owner) fn retire_dialogue(&mut self) {
        // Standalone submissions keep the client's observation and any pending capture.
        if !self.instant_turn && self.dialogue.as_ref().is_none_or(|brain| brain.dormant) {
            return;
        }
        // Keep the epoch channel available for local memory reloads between turns.
        if (self.models.capabilities.brain_audio_input || self.config.memory.enabled)
            && self
                .dialogue
                .as_ref()
                .is_some_and(|brain| brain.epoch.is_some() && brain.connected())
        {
            self.clear_turn();
            let brain = self.dialogue.as_mut().unwrap();
            brain.advance_finished_turns();
            brain.playing = None;
            brain.pending_audio.clear();
            brain.clear_delivery();
            brain.finishing = 0;
            brain.dormant = true;
            brain.deadline = None;
        } else if self.dialogue.is_some() {
            // The recognizer owns the next utterance, even as the old turn ends.
            let microphone = self.speech.take();
            self.retire_generation();
            self.speech = microphone;
        } else if self.instant_turn {
            self.status.generation_id += 1;
            self.deferred_capture = None;
            self.hud_command = None;
        }
        self.instant_turn = false;
    }
}

impl Owner {
    pub(in crate::control) fn listen(&mut self) {
        if self.muted {
            return;
        }
        let Some(audio) = self.audio.clone() else {
            return;
        };
        if !self.models.capabilities.speech_input {
            return;
        }
        let duplex = self.models.capabilities.brain_audio_input && !self.shell_selected();
        let events = self.events.clone();
        let pcm = audio
            .capture_16k()
            .inspect(move |chunk| {
                if let Err(error) = chunk {
                    tracing::warn!(
                        target: "deskdive::control::owner::dialogue",
                        "microphone_stopped"
                    );
                    let _ = events.send(SessionEvent::Error(error.to_string()));
                }
            })
            .take_while(|chunk| futures::future::ready(chunk.is_ok()))
            .filter_map(|chunk| futures::future::ready(chunk.ok()))
            .boxed();
        let ctx = self.context(CancellationToken::new());
        self.speech = Some(Microphone {
            _cancel: ctx.cancellation_token.clone().drop_guard(),
            started_in: None,
            preview: None,
            check: None,
            transcript: self.runtime.transcript.clone(),

            onset: SpeechOnset::default(),
            events: crate::models::speech::open_microphone(
                self.models.speech.as_ref(),
                ctx,
                pcm,
                &self.config,
                None,
                (!duplex).then_some(audio),
            ),
        });
        if self.status.state == Ready {
            self.status.state = Listening;
        }
    }

    fn voice(&mut self, make: impl FnOnce(u64, u64) -> crate::overlay::VoiceLine) {
        if self.config.voice_transcript
            && !self.muted
            && !self.protected_input
            && matches!(self.status.state, Listening | Running | Ready)
        {
            self.voice_active = true;
            self.voice_revision += 1;
            let line = make(self.status.generation_id, self.voice_revision);
            self.feedback().send(HudCueKind::Voice(Some(line)));
        }
    }

    pub(in crate::control::owner) fn clear_voice(&mut self) {
        self.has_partial = false;
        if std::mem::take(&mut self.voice_active) {
            self.feedback().send(HudCueKind::Voice(None));
        }
    }

    pub(in crate::control::owner) fn partial(&mut self, text: String) {
        if text.is_empty() {
            if self.has_partial {
                self.clear_voice();
            }
        } else if self.status.state == Listening {
            self.has_partial = true;
            // Show non-sensitive live captions on the floating Pill while masking
            // dictation payloads and protected inputs.
            let command = (!self.protected_input
                && dictation(&text).is_none()
                && !text.trim().is_empty())
            .then_some(text.as_str());
            self.voice(|g, r| crate::overlay::VoiceLine::draft(g, r, command));
        }
    }

    fn ignored_voice(&mut self, reason: &str) {
        use crate::i18n::MsgKey;
        let key = match reason {
            "not_addressed" => MsgKey::SpeechNotAddressed,
            "check_failed" => MsgKey::CheckFailed,
            "check_timed_out" => MsgKey::TuiTimedOut,
            _ => return self.clear_voice(),
        };
        self.voice(|g, r| crate::overlay::VoiceLine::ignored(g, r, key));
    }

    fn check_address(&mut self, check_text: String, command_text: String, duplex: bool) {
        if command_text.len() > MAX_OBJECTIVE_BYTES {
            self.report_error(OBJECTIVE_OVERFLOW);
            return;
        }
        if command_text.trim().is_empty() {
            self.speech
                .as_ref()
                .unwrap()
                .ignored("not_addressed", &check_text);
            self.ignored_voice("not_addressed");
            return;
        }
        let token = CancellationToken::new();
        let mut ctx = self.context(token.clone());
        ctx.command_origin = Some(CommandOrigin::CommittedSpeech);
        let origin = self.provisional_origin();
        let destination_generation = self.shell.generation;
        let mic = self.speech.as_mut().unwrap();
        let deadline = ctx.deadline;
        let transcript = mic.transcript.as_ref().map(|_| check_text.clone());
        let decision = self.models.decider.addressability_with_context(
            ctx,
            check_text,
            self.context.decider_projection().to_vec(),
        );
        let cancel = token.drop_guard();
        mic.check = Some(AddressCheck {
            transcript,
            decision: Box::pin(async move {
                let _cancel = cancel;
                let outcome = match tokio::time::timeout_at(deadline, decision).await {
                    Ok(Ok(AddressabilityVerdict::Command)) => AddressOutcome::Command,
                    Ok(Ok(AddressabilityVerdict::Uncertain)) => AddressOutcome::Uncertain,
                    Ok(Ok(AddressabilityVerdict::Ignore)) => AddressOutcome::NotAddressed,
                    Err(_) | Ok(Err(ModelError::DeadlineExceeded)) => AddressOutcome::CheckTimedOut,
                    Ok(Err(_)) => AddressOutcome::CheckFailed,
                };
                VoiceInput::Decided {
                    origin,
                    destination_generation,
                    duplex,
                    text: command_text,
                    outcome,
                }
            }),
        });
    }

    async fn spoken_control(&mut self, text: &str) -> bool {
        match classify_spoken_control(
            addressed(&self.config, text)
                .filter(|s| !s.is_empty())
                .unwrap_or(text),
        ) {
            Some(SpokenControlKind::Stop) => {
                self.pending_followup = None;
                crate::audio::earcon::play_if_enabled(
                    &self.audio,
                    self.muted,
                    crate::audio::earcon::Earcon::Stop,
                );
                let _ = self.interrupt(Terminated).await;
                true
            }
            Some(SpokenControlKind::Cancel) => {
                self.pending_followup = None;
                crate::audio::earcon::play_if_enabled(
                    &self.audio,
                    self.muted,
                    crate::audio::earcon::Earcon::Stop,
                );
                let _ = self.end_task().await;
                true
            }
            None => false,
        }
    }

    pub(in crate::control::owner) async fn speech_event(&mut self, input: VoiceInput) {
        let event = match input {
            VoiceInput::Raw(event) => event,
            VoiceInput::Decided {
                origin,
                destination_generation,
                duplex,
                text,
                outcome,
            } => {
                let alias = self.config.aliases.matches(&text);
                let positive = matches!(outcome, AddressOutcome::Command);
                let ignored = if origin != self.provisional_origin()
                    || destination_generation != self.shell.generation
                {
                    Some("superseded")
                } else if !self.authority.is_active()
                    || (self.voice_grant.is_none() && self.authority.current_owner().is_some())
                {
                    Some("interrupted")
                } else {
                    match outcome {
                        AddressOutcome::Uncertain
                            if self.shell_selected()
                                || alias
                                || self.turn.is_some()
                                || self.job.is_some() =>
                        {
                            Some("not_addressed")
                        }
                        AddressOutcome::Command | AddressOutcome::Uncertain => None,
                        AddressOutcome::NotAddressed => Some("not_addressed"),
                        AddressOutcome::CheckFailed => Some("check_failed"),
                        AddressOutcome::CheckTimedOut => Some("check_timed_out"),
                    }
                };
                let mic = self.speech.as_mut().unwrap();
                if let Some(reason) = ignored {
                    mic.clear_check(reason);
                    self.ignored_voice(reason);
                    return;
                }
                mic.check = None;
                let show = self.config.voice_transcript
                    && positive
                    && !self.protected_input
                    && dictation(&text).is_none();
                let spoken = show.then(|| text.clone());
                self.last_objective = Some(text.clone());
                if duplex && self.turn.is_some() {
                    self.barge_in(text).await;
                    return;
                }
                let has_scroll_followup = self
                    .last_scroll
                    .filter(|(at, _)| at.elapsed() <= Duration::from_secs(15))
                    .is_some_and(|(_, delta)| instant::scroll_followup(&text, delta).is_some());
                if alias
                    || self.shell_selected()
                    || brain::is_disabled(&self.models.brain)
                    || self.status.state == Running
                    || self.job.is_some()
                    || (self.desktop.capabilities().capture
                        && (instant::parse(&text).is_some() || has_scroll_followup))
                {
                    self.route_command(CommandOrigin::CommittedSpeech, text, None, positive)
                        .await;
                } else {
                    if self.acquire_voice_grant().is_err() {
                        return;
                    }
                    self.begin_turn();
                    if let Err(error) = self.context.try_set_objective(self.turn_id, text.clone()) {
                        self.brain_error(error.into()).await;
                        return;
                    }
                    self.command_acted = false;
                    self.command_origin = Some(CommandOrigin::CommittedSpeech);
                    self.status.state = Running;
                    self.prepare_brain(BrainInput::Text(text), None);
                }
                if let Some(spoken) = spoken {
                    self.voice(|g, r| crate::overlay::VoiceLine::final_command(g, r, &spoken));
                }
                crate::audio::earcon::play_if_enabled(
                    &self.audio,
                    self.muted,
                    crate::audio::earcon::Earcon::Ack,
                );
                return;
            }
        };
        if let Some(emit) = &self.runtime.transcript {
            match &event {
                Some(Ok(SpeechEvent::Partial(text))) => emit(TranscriptEntry::Partial(text)),
                Some(Ok(SpeechEvent::Final(text))) => emit(TranscriptEntry::Final(text)),
                Some(Ok(SpeechEvent::RetryReady)) => {
                    emit(TranscriptEntry::Step("RetryReady: 语音识别暂时失败，60秒内可点击重试"));
                }
                _ => {}
            }
        }
        if self.protected_input {
            self.models.speech.set_context_prompt(String::new());
        }
        if (self.status.state == Running
            || self.playback.is_some()
            || self.audio.as_ref().is_some_and(|a| a.is_playing()))
            && let Some(Ok(speech)) = &event
            && let SpeechEvent::Partial(text) | SpeechEvent::Final(text) = speech
            && self.spoken_control(text).await
        {
            return;
        }
        match event {
            Some(Ok(SpeechEvent::Partial(text))) => {
                let generation = self.status.generation_id;
                let mic = self.speech.as_mut().unwrap();
                if *mic.started_in.get_or_insert(generation) != generation {
                    return;
                }
                let command = addressed(&self.config, &text)
                    .unwrap_or_default()
                    .to_owned();
                self.partial(command);
            }
            Some(Ok(SpeechEvent::Final(text))) => {
                self.partial(String::new());
                let command = addressed(&self.config, &text)
                    .unwrap_or_default()
                    .to_owned();
                let busy = self.status.state == Running
                    || self.turn.is_some()
                    || self.job.is_some()
                    || self.playback.is_some()
                    || self.audio.as_ref().is_some_and(|a| a.is_playing());
                if busy && let Some(intent) = classify_busy_voice(&command) {
                    if let Some(mic) = self.speech.as_mut() {
                        mic.started_in = None;
                        mic.clear_check("superseded");
                    }
                    match intent {
                        BusyVoiceIntent::MuteNarration => {
                            self.clear_playback();
                            if let Some(emit) = &self.runtime.transcript {
                                emit(TranscriptEntry::Step("已静音播报，当前任务继续执行"));
                            }
                            return;
                        }
                        BusyVoiceIntent::Absorb => {
                            return;
                        }
                        BusyVoiceIntent::FollowUp(next) => {
                            self.pending_followup = Some(next);
                            if let Some(emit) = &self.runtime.transcript {
                                emit(TranscriptEntry::Step("已记住后续指令，当前完成后继续"));
                            }
                            return;
                        }
                        BusyVoiceIntent::Steer(correction) => {
                            let steered = match &self.last_objective {
                                Some(prev) if !prev.trim().is_empty() => {
                                    format!("上次要求：{prev}；用户中途纠正：{correction}")
                                }
                                _ => correction,
                            };
                            if let Some(emit) = &self.runtime.transcript {
                                emit(TranscriptEntry::Step("收到中途纠正，正在调整操作…"));
                            }
                            let _ = self.end_task().await;
                            self.last_objective = Some(steered.clone());
                            self.command(CommandOrigin::CommittedSpeech, steered, None)
                                .await;
                            return;
                        }
                    }
                }
                let mic = self.speech.as_mut().unwrap();
                mic.clear_check("superseded");
                if mic
                    .started_in
                    .take()
                    .is_some_and(|generation| generation != self.status.generation_id)
                {
                    mic.ignored("superseded", &text);
                    return;
                }
                if RememberIntent::parse(&command).is_some() || dictation(&command).is_some() {
                    self.command(CommandOrigin::CommittedSpeech, command, None)
                        .await;
                } else {
                    self.check_address(text, command, false);
                }
            }
            Some(Ok(SpeechEvent::SpeechEnded)) => {
                self.emit_timeline(ControlTimelineEvent::UtteranceEnded {
                    at_ns: crate::recording::audio::timestamp_ns(),
                });
                let mic = self.speech.as_mut().unwrap();
                mic.started_in = None;
                // The recognizer emits SpeechEnded immediately after Final.
                // Only another final or an authority change can supersede the decision.
                self.partial(String::new());
            }
            Some(Ok(SpeechEvent::Audio(pcm)))
                if self.models.capabilities.brain_audio_input
                    && !self.shell_selected()
                    && !self.config.wake_enabled =>
            {
                if self.spending_limit_reached()
                    || self.shell.running()
                    || !matches!(
                        self.authority.current_owner(),
                        None | Some(GrantOwner::Voice)
                    )
                {
                    return;
                }
                if let Some(brain) = &mut self.dialogue
                    && !brain.dormant
                    && !brain.eof
                {
                    if let Some(audio) = self.audio.as_ref().filter(|a| a.is_playing()) {
                        let onset = &mut self.speech.as_mut().unwrap().onset;
                        if onset.detect(&pcm).is_some() {
                            onset.recent.clear();
                            audio.duck_playback();
                        }
                    }
                    brain.send_audio(pcm);
                    return;
                }
                let Some(onset) = self.speech.as_mut().unwrap().onset.push(pcm) else {
                    return;
                };
                self.candidate_speech();
                if self.job.is_some() || self.turn.is_some() || blocked(self.status.state) {
                    return;
                }
                let origin = self.proposal_origin();
                if let Some(brain) = self
                    .dialogue
                    .as_mut()
                    .filter(|b| b.dormant && b.connected())
                {
                    brain.committed = origin;
                    brain.dormant = false;
                    brain.deadline = Some(Instant::now() + self.brain_timeout);
                    brain.refresh_projection(
                        &self.context,
                        self.config.task_kind,
                        self.heard_revision,
                    );
                } else {
                    self.dialogue = Some(self.open_brain());
                }
                self.dialogue.as_mut().unwrap().send_audio(onset);
            }
            Some(Ok(SpeechEvent::SpeechStarted)) => {
                self.candidate_speech();
            }
            Some(Err(ModelError::DeadlineExceeded)) => {
                self.partial(String::new());
                self.speech = None;
                self.listen();
            }
            None | Some(Err(_)) => {
                self.partial(String::new());
                if let Some(Err(_)) = event {
                    tracing::warn!(
                        target: "deskdive::control::owner::dialogue",
                        "voice_input_stopped"
                    );
                }
                self.speech = None;
                if self.status.state == Listening {
                    self.status.state = Ready;
                    let _ = self.present().await;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::{MockAudio, PlaybackPosition},
        models::{
            Brain, Input, PlaybackPrecision, VoiceOutput,
            routing::{RoutingConfig, build_models},
        },
    };

    struct Replies;

    impl Brain for Replies {
        fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
            input
                .map(|item| {
                    Ok(BrainEvent::TextDelta(match item {
                        BrainInput::Text(text) => text,
                        BrainInput::ToolResult { .. } => "Done".into(),
                        _ => panic!("unexpected input"),
                    }))
                })
                .boxed()
        }
    }

    #[derive(Default)]
    struct Voice {
        stream_sentences: bool,
        spoken: Mutex<Vec<String>>,
    }

    impl VoiceOutput for Voice {
        fn stream_sentences(&self) -> bool {
            self.stream_sentences
        }

        fn synthesize<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Pcm, ModelError>> {
            self.spoken.lock().unwrap().push(text.to_owned());
            Box::pin(async { Ok(vec![1; 480]) })
        }

        fn play_stream<'a>(
            &'a self,
            text: &'a str,
            audio: &'a dyn AudioBackend,
            key: PlaybackKey,
        ) -> BoxFuture<'a, Result<usize, ModelError>> {
            Box::pin(async move {
                let pcm = self.synthesize(text).await?;
                let samples = pcm.len();
                audio.play_keyed_24k(key, pcm).await.unwrap();
                if !self.stream_sentences {
                    // Hold the final response open after the first packet.
                    return std::future::pending().await;
                }
                Ok(samples)
            })
        }
    }

    fn speaking_owner(text: &str, stream_sentences: bool) -> (Owner, Arc<MockAudio>) {
        speaking_owner_with(
            text,
            Arc::new(Replies),
            Arc::new(Voice {
                stream_sentences,
                ..Default::default()
            }),
        )
    }

    fn speaking_owner_with(
        text: &str,
        brain: Arc<dyn Brain>,
        voice: Arc<Voice>,
    ) -> (Owner, Arc<MockAudio>) {
        let audio = Arc::new(MockAudio::new());
        let mut models = build_models(&RoutingConfig::default()).unwrap();
        models.brain = brain;
        models.capabilities.speech_input = true;
        let mut owner = Owner::new(
            ControlConfig::default(),
            Arc::new(crate::desktop::FakeDesktop::new()),
            Arc::new(crate::overlay::FakeOverlay::new()),
            Some(audio.clone()),
            models,
            ControlRuntime {
                voice_output: Some(voice),
                ..Default::default()
            },
        );
        owner.status.state = Running;
        owner.begin_turn();
        owner.start_turn(BrainInput::Text(text.into()));
        (owner, audio)
    }

    async fn next_reply(owner: &mut Owner) {
        let reply = owner
            .dialogue
            .as_mut()
            .unwrap()
            .next_event(false, false, &owner.status)
            .now_or_never()
            .unwrap();
        owner.brain_event(reply).await;
    }

    async fn delta(owner: &mut Owner, text: &str) {
        let stream = StreamOrigin {
            proposal: owner.proposal_origin(),
            exchange: owner.dialogue.as_ref().unwrap().exchange,
        };
        owner
            .brain_event(Ok(BrainStep::Event(
                BrainEvent::TextDelta(text.into()),
                stream,
            )))
            .await;
    }

    struct Continuations(Arc<Mutex<Vec<ResponseBinding>>>);

    impl Brain for Continuations {
        fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
            let projection = ExchangeContext::current().unwrap();
            let requests = self.0.clone();
            input
                .map(move |item| {
                    assert!(matches!(item, BrainInput::Text(_) | BrainInput::Continue));
                    requests
                        .lock()
                        .unwrap()
                        .push(projection.latest().unwrap().response);
                    Ok(BrainEvent::UtteranceComplete)
                })
                .boxed()
        }
    }

    fn autonomous_owner() -> (Owner, Arc<Mutex<Vec<ResponseBinding>>>) {
        let requests = Arc::default();
        let (mut owner, _) = speaking_owner_with(
            "complete the task",
            Arc::new(Continuations(Arc::clone(&requests))),
            Arc::new(Voice::default()),
        );
        owner.models.capabilities.declared.structured_tools =
            crate::models::StructuredTools::Declared;
        owner
            .context
            .set_objective(owner.turn_id, "complete the task".to_owned());
        (owner, requests)
    }

    async fn emit(owner: &mut Owner, event: BrainEvent) {
        let stream = owner.dialogue.as_ref().unwrap().origin();
        owner.brain_event(Ok(BrainStep::Event(event, stream))).await;
    }

    #[tokio::test]
    async fn task_seam_utterance_rebinds_before_continue_and_finish_has_no_echo() {
        for (status, outcome) in [
            (FinishDisposition::Completed, TaskOutcome::Completed),
            (FinishDisposition::Blocked, TaskOutcome::Blocked),
        ] {
            let (mut owner, requests) = autonomous_owner();
            let (tx, mut rx) = oneshot::channel();
            owner.terminal = Some(tx);
            let start = owner.proposal_origin();
            let end = owner.turn.as_ref().unwrap().deadline;
            delta(&mut owner, "Checking the screen.").await;
            next_reply(&mut owner).await;
            owner.settle_turn().await;
            assert!(rx.try_recv().is_err());
            assert_eq!(owner.proposal_origin(), start);
            assert_eq!(owner.turn.as_ref().unwrap().deadline, end);
            assert_eq!(
                owner.context.objective.as_ref().unwrap().text,
                "complete the task"
            );
            assert!(owner.turn.as_ref().unwrap().utterance.answer.is_empty());
            // Read the queued input without manufacturing a terminal tool response.
            let step = owner
                .dialogue
                .as_mut()
                .unwrap()
                .next_event(false, false, &owner.status)
                .await;
            assert!(matches!(
                step,
                Ok(BrainStep::Event(BrainEvent::UtteranceComplete, _))
            ));
            {
                let bindings = requests.lock().unwrap();
                assert_eq!(bindings.len(), 2);
                assert_eq!(bindings[1].origin, start);
                assert_eq!(
                    bindings[1].exchange.stream_turn,
                    bindings[0].exchange.stream_turn + 1
                );
            }
            emit(
                &mut owner,
                BrainEvent::TaskFinish(TaskFinish {
                    status,
                    summary: "Final reply".into(),
                }),
            )
            .await;
            owner
                .brain_event(Err(
                    ModelError::Transport("closed after finish".into()).into()
                ))
                .await;
            owner.settle_turn().await;
            owner.settle_turn().await;
            let report = rx.await.unwrap().unwrap();
            assert_eq!(report.outcome, outcome);
            assert_eq!(report.text.as_deref(), Some("Final reply"));
            assert_eq!(requests.lock().unwrap().len(), 2);
            assert!(owner.turn.is_none() && owner.context.objective.is_none());
            assert!(matches!(owner.status.state, Ready | Listening));
        }
    }

    #[tokio::test]
    async fn cancelled_landed_block_does_not_admit_the_next_step() {
        let (mut owner, _) = autonomous_owner();
        let block = ActionBlock::new(vec![ActionBlockStep::Wait { ms: 1 }; 2]).unwrap();
        owner.block = Some(block::BlockRun::start(block, None, 1, false).0);
        let (tx, rx) = oneshot::channel();
        let mut reply = Destination::new(owner.proposal_origin());
        reply.caller = Some(tx);
        let work = owner.work();
        let result = owner.ack();
        owner.job = Some(Box::pin(async move {
            (work, Completion::Submitted(reply, None, Ok(result)))
        }));
        owner
            .drain_cancelled(false, ModelError::Cancelled.into())
            .await
            .unwrap();
        assert!(owner.job.is_none() && owner.block.is_none());
        assert_eq!(owner.report.outcome, TaskOutcome::AppliedUnverified);
        assert!(matches!(
            rx.await.unwrap().unwrap().0,
            ResultMsg::Block(BlockOutcome::Aborted {
                completed_steps: 1,
                planned_steps: 1,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn schema_streak_rotates_once_and_refuses_the_sixth_batch() {
        use crate::models::exchange::http_reply;
        use serde_json::json;
        let (listener, brain) = http_brain().await;
        let (mut owner, _) = speaking_owner_with("Inspect", brain, Arc::new(Voice::default()));
        let initial = owner.dialogue.as_ref().unwrap().exchange;
        let deadline = owner.turn.as_ref().unwrap().deadline;
        let mut events = owner.events.subscribe();
        let server = async {
            for count in 1..=6 {
                let calls = [0, 1].map(|i| {
                    json!({"index":i, "id":format!("bad-{count}-{i}"),
                    "function":{"name":"inspect","arguments":"{"}})
                });
                let body = http_reply(
                    &listener,
                    &[json!({"choices":[{
                        "delta":{"tool_calls":calls},"finish_reason":"tool_calls"
                    }]})],
                )
                .await;
                if count == 5 {
                    let messages = body["messages"].to_string();
                    assert!(messages.contains("invalid_tool_batch"), "{messages}");
                    assert!(!messages.contains("bad-1-0"));
                }
            }
        };
        let run = async {
            for count in 1..=6 {
                loop {
                    let step = owner
                        .dialogue
                        .as_mut()
                        .unwrap()
                        .next_event(false, false, &owner.status)
                        .await;
                    let rejected = matches!(step, Ok(BrainStep::CorrectionReset(_)));
                    owner.brain_event(step).await;
                    assert!(owner.job.is_none());
                    if rejected {
                        break;
                    }
                }
                if count < 6 {
                    let task = owner.turn.as_mut().unwrap();
                    assert_eq!(task.schema_streak, count);
                    assert_eq!(task.deadline, deadline);
                    task.verified_progress();
                    let brain = owner.dialogue.as_ref().unwrap();
                    assert_eq!(
                        brain.exchange.exchange_id,
                        initial.exchange_id + u64::from(count >= 4)
                    );
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, server) })
            .await
            .unwrap();
        assert!(owner.turn.is_none());
        assert!(
            matches!(events.try_recv(), Ok(SessionEvent::Error(s)) if s.contains("schema_recovery_exhausted"))
        );
    }

    #[tokio::test]
    async fn objective_limit_is_utf8_bytes_and_refusal_preserves_the_previous_turn() {
        let (mut owner, _) = speaking_owner("", false);
        let full = "é".repeat(MAX_OBJECTIVE_BYTES / 2);
        emit(&mut owner, BrainEvent::InputTranscript(full.clone())).await;
        assert_eq!(owner.context.objective.as_ref().unwrap().text, full);
        let before = owner.proposal_origin();
        let (tx, rx) = oneshot::channel();
        owner
            .command(
                CommandOrigin::CommittedSpeech,
                full.clone() + "x",
                Some(CommandReply::Accepted(tx)),
            )
            .await;
        assert!(
            matches!(rx.await.unwrap(), Err(ControlError::InvalidRequest(reason)) if reason == OBJECTIVE_OVERFLOW)
        );
        assert_eq!(owner.proposal_origin(), before);
        assert_eq!(owner.context.objective.as_ref().unwrap().text, full);
    }

    #[tokio::test]
    async fn committed_voice_refuses_correction_and_preserves_the_visible_prefix() {
        let (mut owner, audio) = speaking_owner("", true);
        let mut events = owner.events.subscribe();
        delta(&mut owner, "A draft").await;
        assert!(events.try_recv().is_err());
        assert_eq!(
            owner.turn.as_ref().unwrap().utterance.output.load(),
            OutputState::Draft
        );
        delta(&mut owner, ".").await;
        assert!(matches!(events.try_recv(), Ok(SessionEvent::Text(s)) if s == "A draft."));
        tokio::task::yield_now().await;
        audio.set_playback_position(Some(PlaybackPosition {
            key: audio.playback_key().unwrap(),
            precision: PlaybackPrecision::Confirmed,
            samples: 480,
        }));
        let (tx, report) = oneshot::channel();
        owner.terminal = Some(tx);
        let (ack, rx) = oneshot::channel();
        owner.brain_event(Ok(BrainStep::CorrectionReset(ack))).await;
        assert!(rx.await.is_err());
        let report = report.await.unwrap().unwrap();
        assert_eq!(report.outcome, TaskOutcome::Incomplete);
        assert_eq!(report.text.as_deref(), Some("A draft."));
        assert_eq!(owner.context.conversation.summary(), "assistant: A draft.");
        assert_eq!(audio.raw_playback_position().unwrap().samples, 480);
    }

    #[tokio::test]
    async fn speech_onset_never_retires_a_task_but_a_spoken_stop_does() {
        for stop in [
            SpeechEvent::Partial("STOP".into()),
            SpeechEvent::Final("停止".into()),
            SpeechEvent::Partial("стоп".into()),
        ] {
            let (mut owner, audio) = speaking_owner("In progress.", true);
            owner.listen();
            next_reply(&mut owner).await;
            let origin = owner.proposal_origin();
            let revision = owner.context.context_revision;
            owner
                .speech_event(VoiceInput::Raw(Some(Ok(SpeechEvent::SpeechStarted))))
                .await;
            emit(&mut owner, BrainEvent::Interrupted).await;
            assert!(owner.permits(&origin));
            assert_eq!(owner.context.context_revision, revision);
            assert_eq!(audio.flush_count(), 0);
            owner.speech_event(VoiceInput::Raw(Some(Ok(stop)))).await;
            assert_eq!(owner.status.state, Terminated);
            assert!(!owner.permits(&origin));
        }
    }

    #[tokio::test]
    async fn shell_summary_uses_owner_evidence_and_original_admission() {
        use crate::models::ShellSummary;
        let (mut owner, _) = autonomous_owner();
        owner.record_outcome(TaskOutcome::AppliedUnverified);
        let mut summary = ShellSummary {
            turn_id: owner.turn_id,
            outcome: TaskOutcome::Completed,
            reply: Some((
                owner.admission,
                Arc::new(zeroize::Zeroizing::new("文".repeat(800))),
            )),
        };
        owner.commit_shell_summary(summary.clone(), |ctx, summary| {
            assert_eq!(summary.outcome, TaskOutcome::AppliedUnverified);
            assert!(ctx.commit_shell(summary));
            let [crate::models::Episode::Shell(saved)] = ctx.episodes.as_slice() else {
                panic!()
            };
            assert_eq!(saved.reply.as_ref().unwrap().1.len(), 2046);
            assert!(ctx.conversation.summary().is_empty());
        });
        summary.reply.as_mut().unwrap().0.focus_generation += 1;
        owner.commit_shell_summary(summary.clone(), |_, summary| {
            assert!(summary.reply.is_none());
        });
        owner.revoke_observations();
        owner.commit_shell_summary(summary, |_, _| panic!("revoked summary"));
    }

    #[tokio::test]
    async fn explicit_shell_timeout_can_exceed_the_native_task_default() {
        let (mut owner, _) = autonomous_owner();
        owner.finish_command();
        let deadline = Instant::now() + Duration::from_secs(3600);
        owner.begin_turn_until(deadline);
        assert_eq!(owner.turn.as_ref().unwrap().deadline, Some(deadline));
    }

    async fn http_brain() -> (tokio::net::TcpListener, Arc<dyn Brain>) {
        use crate::models::ProfileConfig;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let brain = brain::build(
            &ProfileConfig {
                adapter: "openai-compat".into(),
                endpoint: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
                model: Some("local".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        (listener, brain)
    }

    #[tokio::test]
    async fn brain_hold_reserves_and_releases_a_standalone_run_step() {
        use crate::models::exchange::http_reply;
        use serde_json::json;
        let (listener, brain) = http_brain().await;
        let (mut owner, _) = speaking_owner_with("Hold a", brain, Arc::new(Voice::default()));
        let spec = HoldSpec {
            inputs: HeldGroup::Keys {
                keys: HeldKeys::One(["a".into()]),
                modifier: None,
            },
            duration_ms: std::num::NonZeroU16::new(30).unwrap(),
        };
        let server = async {
            let hold = json!({"index":0,"id":"press","function":{"name":"hold","arguments":serde_json::to_string(&spec).unwrap()}});
            let other =
                json!({"index":1,"id":"other","function":{"name":"inspect","arguments":"{}"}});
            for calls in [json!([hold, other]), json!([hold])] {
                let request = http_reply(
                    &listener,
                    &[json!({"choices":[{
                        "finish_reason":"tool_calls","delta":{"tool_calls":calls}
                    }]})],
                )
                .await;
                let tools = request["tools"].as_array().unwrap();
                let find = |name: &str| tools.iter().find(|t| t["function"]["name"] == name);
                assert_eq!(
                    find("hold").unwrap()["function"]["parameters"]["properties"]["duration_ms"]["maximum"],
                    10_000
                );
                assert!(find("renew_hold").is_none());
            }
        };
        let run = async {
            while owner.job.is_none() {
                let step = owner
                    .dialogue
                    .as_mut()
                    .unwrap()
                    .next_event(false, false, &owner.status)
                    .await;
                owner.brain_event(step).await;
                assert!(owner.turn.is_some());
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, server) })
            .await
            .unwrap();
        assert_eq!(owner.turn.as_ref().unwrap().schema_streak, 0);
        assert_eq!(owner.attempt.as_ref().unwrap().hold, Some(spec));
        let (mut work, completion) = owner.job.take().unwrap().await;
        owner.record_work(&work);
        owner.last = work.last.take();
        owner.complete(completion).await;
        assert_eq!(owner.hold_state(), HoldState::Reserved);
        let (work, completion) = owner.job.take().unwrap().await;
        owner.record_work(&work);
        owner.complete(completion).await;
        assert!(owner.held.clear());
        assert!(owner.desktop.held_inputs().unwrap().clear());
    }

    #[tokio::test]
    async fn synchronous_sibling_refusals_consume_one_decision() {
        let (mut owner, _) = autonomous_owner();
        owner.turn.as_mut().unwrap().deadlines.responses_left = Some(10);
        let events = (1..=3)
            .map(|seq| {
                Ok(BrainEvent::Update {
                    envelope: Envelope {
                        session_id: owner.status.session_id.clone(),
                        generation_id: owner.status.generation_id,
                        seq,
                        command_id: seq.to_string(),
                        observation_id: None,
                        scene_revision: owner.status.scene_revision + 1,
                    },
                    update: Update::Ready(Action::Clear),
                })
            })
            .collect::<Vec<_>>();
        let (input, _rx) = mpsc::channel(8);
        let brain = owner.dialogue.as_mut().unwrap();
        brain.input = input;
        brain.events = stream::iter(events)
            .chain(stream::pending())
            .boxed()
            .fuse()
            .peekable();
        for _ in 0..3 {
            next_reply(&mut owner).await;
        }
        let task = owner.turn.as_ref().unwrap();
        assert_eq!(task.deadlines.responses_left, Some(9));
        assert!(task.stop_reason.is_none());
    }

    #[tokio::test]
    async fn playback_key_clears_after_sink_drain_before_continuation() {
        let (mut owner, audio) = speaking_owner("listen", false);
        owner.models.capabilities.declared.structured_tools =
            crate::models::StructuredTools::Declared;
        let projection = owner.dialogue.as_ref().unwrap().projection.subscribe();
        emit(&mut owner, BrainEvent::Audio(vec![1; 240])).await;
        emit(&mut owner, BrainEvent::UtteranceComplete).await;
        assert!(!owner.settle_turn().await);
        assert_eq!(owner.dialogue.as_ref().unwrap().finishing, 1);
        owner.playback.take().unwrap().await.unwrap();
        owner.dialogue.as_ref().unwrap().refresh_projection(
            &owner.context,
            TaskKind::Run,
            owner.heard_revision,
        );
        assert!(owner.settle_turn().await);
        assert!(projection.borrow().playback.is_some());
        audio.take_playback();
        assert!(!owner.settle_turn().await);
        assert!(projection.borrow().playback.is_none());
    }

    #[tokio::test]
    async fn task_seam_two_empty_retries_end_only_the_task() {
        let (mut owner, requests) = autonomous_owner();
        let mut events = owner.events.subscribe();
        for attempt in 0..3 {
            emit(&mut owner, BrainEvent::WaitingOnModel { elapsed_ms: 2000 }).await;
            next_reply(&mut owner).await;
            owner.settle_turn().await;
            assert_eq!(owner.turn.is_some(), attempt < 2);
        }
        assert_eq!(requests.lock().unwrap().len(), 3);
        assert!(matches!(owner.status.state, Ready | Listening));
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(
            |event| matches!(event, SessionEvent::Error(text) if text.contains("empty_response"))
        ));
    }

    #[tokio::test]
    async fn task_seam_repeated_responses_continue_under_the_same_task_budget() {
        let (mut owner, requests) = autonomous_owner();
        let origin = owner.proposal_origin();
        owner.turn.as_mut().unwrap().deadlines.responses_left = Some(16);
        for index in 0..9 {
            match index {
                1..=3 | 7 => {
                    let task = owner.turn.as_mut().unwrap();
                    task.response.observing = true;
                    task.response.tool = index == 1;
                }
                4 => delta(&mut owner, "<reasoning>private</reasoning>").await,
                _ => delta(&mut owner, "Checking.").await,
            }
            next_reply(&mut owner).await;
            owner.settle_turn().await;
            let task = owner.turn.as_ref().unwrap();
            assert_eq!(task.origin, origin);
            assert_eq!(task.deadlines.responses_left, Some(16 - index - 1));
            assert_eq!(task.empty_retries, 0);
        }
        assert_eq!(requests.lock().unwrap().len(), 9);
        assert!(owner.authority.is_active());
    }

    #[tokio::test]
    async fn task_seam_working_multistep_tool_task_resets_text_only_streak_past_ten_steps() {
        let (mut owner, requests) = autonomous_owner();
        let origin = owner.proposal_origin();
        for index in 0..12 {
            match index % 4 {
                0 => {
                    delta(&mut owner, "Narration 1.").await;
                    next_reply(&mut owner).await;
                    owner.settle_turn().await;
                    assert_eq!(owner.turn.as_ref().unwrap().text_only_streak, 1);
                }
                1 => {
                    delta(&mut owner, "Narration 2.").await;
                    next_reply(&mut owner).await;
                    owner.settle_turn().await;
                    assert_eq!(owner.turn.as_ref().unwrap().text_only_streak, 2);
                }
                2 => {
                    owner.turn.as_mut().unwrap().response.tool = true;
                    delta(&mut owner, "Acting.").await;
                    next_reply(&mut owner).await;
                    owner.settle_turn().await;
                    assert_eq!(owner.turn.as_ref().unwrap().text_only_streak, 0);
                }
                _ => {
                    let task = owner.turn.as_mut().unwrap();
                    if index == 3 {
                        task.verified_progress();
                    } else {
                        task.response.observing = true;
                    }
                    next_reply(&mut owner).await;
                    owner.settle_turn().await;
                    assert_eq!(owner.turn.as_ref().unwrap().text_only_streak, 0);
                }
            }
            let task = owner.turn.as_ref().unwrap();
            assert_eq!(task.origin, origin);
        }
        assert_eq!(requests.lock().unwrap().len(), 12);
        assert!(owner.authority.is_active());
    }

    #[tokio::test]
    async fn task_seam_plain_text_only_replies_nudge_and_settle_cleanly() {
        for unverified in [false, true] {
            let (mut owner, requests) = autonomous_owner();
            let mut events = owner.events.subscribe();
            let (tx, rx) = oneshot::channel();
            owner.terminal = Some(tx);
            if unverified {
                owner.record_outcome(TaskOutcome::AppliedUnverified);
            }
            owner.turn.as_mut().unwrap().utterance.heard = "Spoken prefix".into();
            for attempt in 0..3 {
                delta(&mut owner, &format!("Summary {attempt}.")).await;
                next_reply(&mut owner).await;
                owner.settle_turn().await;
                if attempt < 2 {
                    let task = owner.turn.as_ref().unwrap();
                    assert_eq!(task.text_only_streak, (attempt + 1) as u8);
                }
            }
            assert!(owner.turn.is_none());
            assert_eq!(requests.lock().unwrap().len(), 3);
            let report = rx.await.unwrap().unwrap();
            assert_eq!(
                report.outcome,
                if unverified {
                    TaskOutcome::AppliedUnverified
                } else {
                    TaskOutcome::Completed
                }
            );
            assert_eq!(report.text.as_deref(), Some("Summary 2."));
            assert!(matches!(owner.status.state, Ready | Listening));
            assert!(
                owner
                    .context
                    .conversation
                    .summary()
                    .contains("Spoken prefix Summary 2.")
                    || owner
                        .context
                        .conversation
                        .working_summary()
                        .contains("Spoken prefix Summary 2.")
            );
            let errors: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|event| match event {
                    SessionEvent::Error(text) => Some(text),
                    _ => None,
                })
                .collect();
            assert!(
                errors
                    .iter()
                    .all(|text| !text.contains("DeadlineExceeded") && !text.contains("NoProgress")),
                "{errors:?}"
            );
        }
    }

    #[tokio::test]
    async fn task_seam_unverified_keeps_reply_and_later_verification_can_complete() {
        for verified in [false, true] {
            let (mut owner, _) = autonomous_owner();
            let (tx, rx) = oneshot::channel();
            owner.terminal = Some(tx);
            let receipt = Receipt {
                observation_id: 1,
                started_at: Instant::now(),
                completed_at: Instant::now(),
            };
            owner.finish_step(
                Destination::new(owner.proposal_origin()),
                Ok(ResultMsg::AppliedUnverified {
                    receipt,
                    reason: "No target change".into(),
                }),
            );
            assert_eq!(owner.report.outcome, TaskOutcome::AppliedUnverified);
            if verified {
                owner.finish_step(
                    Destination::new(owner.proposal_origin()),
                    Ok(ResultMsg::Verified(Evidence {
                        observation_id: 2,
                        verdict: Verdict::Confirmed {
                            reason: "Target changed".into(),
                        },
                        elapsed: Duration::from_millis(5),
                    })),
                );
            }
            emit(
                &mut owner,
                BrainEvent::TaskFinish(TaskFinish {
                    status: FinishDisposition::Completed,
                    summary: "Saved reply".into(),
                }),
            )
            .await;
            owner.settle_turn().await;
            let report = rx.await.unwrap().unwrap();
            assert_eq!(
                report.outcome,
                if verified {
                    TaskOutcome::Completed
                } else {
                    TaskOutcome::AppliedUnverified
                }
            );
            assert_eq!(report.text.as_deref(), Some("Saved reply"));
            assert_eq!(owner.status.pause_cause, None);
        }
    }

    #[tokio::test]
    async fn task_seam_disconnect_retains_visible_text_without_inventing_completion() {
        let (mut owner, _) = autonomous_owner();
        let (tx, rx) = oneshot::channel();
        owner.terminal = Some(tx);
        delta(&mut owner, "<think>private</think>Committed answer").await;
        let step = owner.dialogue.as_mut().unwrap().end_stream();
        owner.brain_event(Ok(step)).await;
        let report = rx.await.unwrap().unwrap();
        assert_eq!(report.outcome, TaskOutcome::Incomplete);
        assert_eq!(report.text.as_deref(), Some("Committed answer"));
        assert!(matches!(owner.status.state, Ready | Listening));
    }

    #[tokio::test(start_paused = true)]
    async fn task_seam_wait_keeps_sampling_without_replacing_the_job() {
        let (mut owner, _) = autonomous_owner();
        let exchange = owner.dialogue.as_ref().unwrap().exchange;
        owner.execute(
            Update::Ready(Action::Wait(Duration::from_secs(5))),
            Destination::new(owner.proposal_origin()),
        );
        assert!(owner.observing());
        let mut last = None;
        for _ in 0..5 {
            owner.request_demanded_frame(exchange);
            let (binding, result) = owner.passive.take().unwrap().capture.await;
            owner
                .complete(Completion::FrameDemanded(binding, result))
                .await;
            assert!(owner.job.is_some());
            assert_ne!(last, owner.status.observation_id);
            last = owner.status.observation_id;
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert!(!owner.observing());
        assert!(owner.turn.as_ref().unwrap().response.observing);
    }

    #[tokio::test]
    async fn task_seam_invalid_finish_never_completes_or_echoes() {
        for mixed in [true, false] {
            let (mut owner, requests) = autonomous_owner();
            let (tx, rx) = oneshot::channel();
            owner.terminal = Some(tx);
            if mixed {
                owner.execute(
                    Update::Ready(Action::Wait(Duration::from_secs(5))),
                    Destination::new(owner.proposal_origin()),
                );
            }
            emit(
                &mut owner,
                BrainEvent::TaskFinish(TaskFinish {
                    status: FinishDisposition::Completed,
                    summary: if mixed { "premature" } else { "   " }.into(),
                }),
            )
            .await;
            let report = rx.await.unwrap().unwrap();
            assert_eq!(report.outcome, TaskOutcome::Failed);
            assert!(requests.lock().unwrap().is_empty());
            assert!(matches!(owner.status.state, Ready | Listening));
        }
    }

    #[tokio::test]
    async fn task_seam_delayed_ack_keeps_the_model_source_distinct_from_local_capture() {
        let (mut owner, _) = autonomous_owner();
        let a = owner.desktop.observe(Default::default()).await.unwrap();
        let b = owner.desktop.observe(Default::default()).await.unwrap();
        let brain = owner.dialogue.as_mut().unwrap();
        brain.frames.begin_epoch(None, 7);
        brain.offer(&a, 7);
        brain.offer(&b, 7);
        brain.acknowledge(crate::frame::FrameDelivery::Sent(a.observation_id), 7);
        let (source, id) = brain.model_frame(&b, 7).unwrap();
        assert_eq!(id, a.observation_id);
        assert_eq!(source.observation_id, id);
        assert!(brain.model_frame(&b, 8).is_none());
        brain.acknowledge(crate::frame::FrameDelivery::Sent(b.observation_id), 7);
        assert_eq!(brain.model_frame(&b, 7).unwrap().1, b.observation_id);
    }

    #[tokio::test]
    async fn task_seam_task_deadline_and_response_budget_never_renew() {
        let mut models = build_models(&RoutingConfig::default()).unwrap();
        models.brain = Arc::new(Continuations(Arc::default()));
        models.capabilities.speech_input = true;
        models.capabilities.declared.structured_tools = crate::models::StructuredTools::Declared;
        let mut owner = Owner::new(
            ControlConfig {
                max_task_responses: Some(4),
                max_task_secs: Some(60),
                ..Default::default()
            },
            Arc::new(crate::desktop::FakeDesktop::new()),
            Arc::new(crate::overlay::FakeOverlay::new()),
            Some(Arc::new(MockAudio::new())),
            models,
            ControlRuntime {
                voice_output: Some(Arc::new(Voice::default())),
                ..Default::default()
            },
        );
        owner.status.state = Running;
        owner.begin_turn();
        owner.start_turn(BrainInput::Text("bounded".into()));
        let task = owner.turn.as_mut().unwrap();
        assert_eq!(task.deadlines.responses_left, Some(3));
        let original = task.deadlines.task_end.expect("configured task_end");
        assert_eq!(task.deadline, Some(original));
        assert_eq!(
            task.start_response(Duration::from_secs(3600)),
            Some(original)
        );
        for _ in 0..2 {
            assert!(task.start_response(Duration::from_secs(1)).is_some());
        }
        assert!(task.start_response(Duration::from_secs(1)).is_none());
        assert_eq!(task.deadlines.task_end, Some(original));
    }

    #[tokio::test]
    async fn redirect_stops_when_the_response_budget_is_exhausted() {
        let (mut owner, _) = autonomous_owner();
        owner.models.capabilities.brain_audio_input = true;
        owner.listen();
        owner.turn.as_mut().unwrap().deadlines.responses_left = Some(0);
        let mut events = owner.events.subscribe();
        owner.barge_in("open settings".into()).await;
        assert!(owner.turn.is_none());
        assert!(owner.dialogue.is_none());
        assert_eq!(owner.status.state, Listening);
        assert!(matches!(
            events.try_recv(),
            Ok(SessionEvent::Error(text)) if text == ModelError::DeadlineExceeded.to_string()
        ));
    }

    async fn owner_with_pending_wait() -> Owner {
        let (mut owner, _) = autonomous_owner();
        let envelope = Envelope {
            session_id: owner.status.session_id.clone(),
            generation_id: owner.status.generation_id,
            seq: owner.status.next_seq,
            command_id: "wait".into(),
            observation_id: None,
            scene_revision: owner.status.scene_revision,
        };
        emit(
            &mut owner,
            BrainEvent::Update {
                envelope,
                update: Update::Ready(Action::Wait(Duration::from_secs(1))),
            },
        )
        .await;
        assert!(owner.active_command.is_some());
        let task = owner.turn.as_ref().unwrap();
        assert!(task.deadlines.task_end.is_none());
        assert!(task.deadlines.response_end.is_none());
        owner
    }

    #[tokio::test(start_paused = true)]
    async fn unbounded_task_keeps_stream_deadline_during_tool() {
        let owner = owner_with_pending_wait().await;
        assert!(owner.dialogue.as_ref().unwrap().deadline.is_some());
        assert!(owner.turn.as_ref().unwrap().deadline.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn unbounded_task_keeps_stream_deadline_after_tool_withdrawal() {
        let mut owner = owner_with_pending_wait().await;
        let turn_id = owner.dialogue.as_ref().unwrap().exchange.stream_turn;
        emit(
            &mut owner,
            BrainEvent::ToolWithdrawn {
                command_id: "wait".into(),
                turn_id,
            },
        )
        .await;
        assert!(owner.active_command.is_none());
        assert!(owner.dialogue.as_ref().unwrap().deadline.is_some());
        assert!(owner.turn.as_ref().unwrap().deadline.is_none());
    }

    #[tokio::test]
    async fn task_deadlines_default_is_unbounded_with_per_response_cap() {
        let defaults = TaskDeadlines::default();
        assert!(defaults.task_end.is_none());
        assert!(defaults.responses_left.is_none());

        let (mut owner, _) = autonomous_owner();
        let task = owner.turn.as_mut().unwrap();
        assert!(task.deadline.is_none());
        assert!(task.deadlines.task_end.is_none());
        assert!(task.deadlines.responses_left.is_none());
        for _ in 0..205 {
            let before = Instant::now();
            let end = task.start_response(Duration::from_secs(5)).unwrap();
            assert!(end >= before);
            assert!(end <= Instant::now() + Duration::from_secs(5));
            assert!(task.deadlines.responses_left.is_none());
        }

        owner.finish_command();
        owner.config.max_task_responses = Some(7);
        let deadline = Instant::now() + Duration::from_secs(120);
        owner.begin_turn_until(deadline);
        let bounded = owner.turn.as_ref().unwrap();
        assert_eq!(bounded.deadline, Some(deadline));
        assert_eq!(bounded.deadlines.responses_left, Some(7));
    }

    #[tokio::test]
    async fn hidden_payloads_cost_no_reply_bytes_and_history_has_its_own_limit() {
        let (mut owner, _) = speaking_owner("", false);
        assert_eq!(owner.config.visible_reply_bytes, 32 * 1024);
        let answer = "a".repeat(3703);
        for text in [
            "<thi",
            "nk>",
            &"p".repeat(70_000),
            "</think><tool_call>",
            &"t".repeat(40_000),
            "</tool_call>",
            &answer,
        ] {
            delta(&mut owner, text).await;
        }
        let (tx, rx) = oneshot::channel();
        owner.terminal = Some(tx);
        owner.finish_command();
        assert_eq!(
            rx.await.unwrap().unwrap().text.as_deref(),
            Some(answer.as_str())
        );
        let history = &owner.context.conversation;
        assert_eq!(history.working_summary(), format!("assistant: {answer}"));
        assert!(history.summary().is_empty());
    }

    #[tokio::test]
    async fn truncation_keeps_a_utf8_prefix_and_never_fills_the_gap() {
        let (mut owner, _) = speaking_owner("", false);
        owner.config.visible_reply_bytes = 8;
        delta(&mut owner, "你好世").await;
        delta(&mut owner, "ab").await;
        assert_eq!(owner.turn.as_ref().unwrap().utterance.answer, "你好");
        let (tx, rx) = oneshot::channel();
        owner.terminal = Some(tx);
        owner.finish_command();
        assert_eq!(
            rx.await.unwrap().unwrap().text.as_deref(),
            Some("你好\n[reply truncated]")
        );
        assert_eq!(owner.context.conversation.summary(), "assistant: 你好");
    }

    #[tokio::test]
    async fn split_sentences_advance_once_and_finish_only_the_suffix() {
        let voice = Arc::new(Voice {
            stream_sentences: true,
            ..Default::default()
        });
        let (mut owner, _) = speaking_owner_with("", Arc::new(Replies), voice.clone());
        for text in [
            "Fi",
            "rst.",
            " <analysis>hidden.</analysis>Se",
            "cond.",
            " Tail",
        ] {
            delta(&mut owner, text).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(*voice.spoken.lock().unwrap(), ["First.", "Second."]);
        owner.record_outcome(CommandOutcome::Completed);
        owner.finish_command();
        owner.playback.take().unwrap().await.unwrap();
        assert_eq!(*voice.spoken.lock().unwrap(), ["First.", "Second.", "Tail"]);
    }

    #[tokio::test]
    async fn disconnected_draft_is_neither_published_nor_remembered() {
        let (mut owner, audio) = speaking_owner("", true);
        let mut events = owner.events.subscribe();
        let (tx, report) = oneshot::channel();
        owner.terminal = Some(tx);
        delta(&mut owner, "An unfinished sentence").await;
        owner.brain_event(Ok(BrainStep::Disconnected)).await;
        assert_eq!(report.await.unwrap().unwrap().text, None);
        assert!(owner.context.conversation.summary().is_empty());
        assert!(audio.playback().is_empty());
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, SessionEvent::Text(_)));
        }
    }

    #[tokio::test]
    async fn matching_finish_does_not_repeat_published_speech() {
        let voice = Arc::new(Voice {
            stream_sentences: true,
            ..Default::default()
        });
        let (mut owner, audio) = speaking_owner_with("", Arc::new(Replies), voice.clone());
        owner.models.capabilities.declared.structured_tools =
            crate::models::StructuredTools::Declared;
        let mut events = owner.events.subscribe();
        delta(&mut owner, "Ready.").await;
        tokio::task::yield_now().await;
        assert_eq!(audio.take_playback().len(), 1);
        emit(
            &mut owner,
            BrainEvent::TaskFinish(TaskFinish {
                status: FinishDisposition::Completed,
                summary: "Ready.".into(),
            }),
        )
        .await;
        owner.finish_command();
        if let Some(playback) = owner.playback.take() {
            playback.await.unwrap();
        }
        assert_eq!(*voice.spoken.lock().unwrap(), ["Ready."]);
        assert!(matches!(events.try_recv(), Ok(SessionEvent::Text(text)) if text == "Ready."));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn audio_backpressure_counts_evictions_without_waiting_for_the_brain() {
        let (mut owner, _) = speaking_owner("", false);
        let brain = owner.dialogue.as_mut().unwrap();
        let available = brain.input.capacity();
        for _ in 0..available + MAX_PENDING_AUDIO + 3 {
            brain.send_audio(vec![1]);
        }
        assert_eq!(brain.forwarding_drops, 3);
        assert_eq!(brain.pending_audio.len(), MAX_PENDING_AUDIO);
    }

    #[tokio::test]
    async fn late_tool_keeps_only_confirmed_narration_in_history_and_final_text_in_report() {
        for (precision, expected) in [
            (PlaybackPrecision::Confirmed, "assistant: First. Done"),
            (PlaybackPrecision::Unknown, "assistant: Done"),
        ] {
            let (mut owner, audio) = speaking_owner("First. Unheard.", true);
            next_reply(&mut owner).await;
            tokio::task::yield_now().await;
            assert_eq!(audio.playback().len(), 2);
            audio.set_playback_position(Some(PlaybackPosition {
                key: audio.playback_key().unwrap(),
                precision,
                samples: 600,
            }));
            owner.brain_event(Ok(BrainStep::ToolDelta)).await;
            assert!(!audio.is_playing());
            owner.respond(
                Destination {
                    tool: Some("export".into()),
                    ..Destination::new(owner.proposal_origin())
                },
                Ok(ResultMsg::StillExported { observation_id: 1 }),
            );
            next_reply(&mut owner).await;
            let (tx, rx) = oneshot::channel();
            owner.terminal = Some(tx);
            owner.finish_command();
            let report = rx.await.unwrap().unwrap();
            assert_eq!(report.text.as_deref(), Some("Done"));
            assert_eq!(owner.context.conversation.summary(), expected);
        }
    }

    #[tokio::test]
    async fn corrected_tool_batch_replaces_buffered_narration_in_report_history_and_speech() {
        use crate::models::exchange::http_reply;
        use serde_json::json;
        let (listener, brain) = http_brain().await;
        let voice = Arc::new(Voice {
            stream_sentences: true,
            ..Default::default()
        });
        let (mut owner, _) = speaking_owner_with("Inspect", brain, voice.clone());
        let (tx, mut rx) = oneshot::channel();
        owner.terminal = Some(tx);
        let server = async {
            let call = json!({"index":0,"id":"bad","function":{"name":"inspect","arguments":"{"}});
            let delta = json!({"content":"narration.","tool_calls":[call]});
            http_reply(
                &listener,
                &[
                    json!({"choices":[{"delta":{"content":"Draft "}}]}),
                    json!({"choices":[{"delta":delta,"finish_reason":"tool_calls"}]}),
                ],
            )
            .await;
            http_reply(
                &listener,
                &[json!({"choices":[{"delta":{"content":"Final answer"},"finish_reason":"stop"}]})],
            )
            .await;
        };
        let run = async {
            loop {
                let step = owner
                    .dialogue
                    .as_mut()
                    .unwrap()
                    .next_event(false, false, &owner.status)
                    .await;
                let finished =
                    matches!(step, Ok(BrainStep::Event(BrainEvent::UtteranceComplete, _)));
                owner.brain_event(step).await;
                if finished {
                    break;
                }
            }
            owner.settle_turn().await;
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, server) })
            .await
            .unwrap();
        let report = rx.try_recv().unwrap().unwrap();
        assert_eq!(report.text.as_deref(), Some("Final answer"));
        assert_eq!(
            owner.context.conversation.summary(),
            "assistant: Final answer"
        );
        owner.playback.take().unwrap().await.unwrap();
        assert_eq!(*voice.spoken.lock().unwrap(), ["Final answer"]);
    }

    #[tokio::test]
    async fn interrupted_unverified_turn_commits_only_the_heard_prefix() {
        let (mut owner, audio) = speaking_owner("First. Unheard.", true);
        owner.record_outcome(CommandOutcome::AppliedUnverified);
        next_reply(&mut owner).await;
        tokio::task::yield_now().await;
        assert_eq!(audio.playback().len(), 2);
        audio.set_playback_position(Some(PlaybackPosition {
            key: audio.playback_key().unwrap(),
            precision: PlaybackPrecision::Confirmed,
            samples: 600,
        }));
        let (tx, rx) = oneshot::channel();
        owner.terminal = Some(tx);
        owner.end_task().await.unwrap();
        let report = rx.await.unwrap().unwrap();
        assert_eq!(report.outcome, CommandOutcome::AppliedUnverified);
        assert_eq!(owner.context.conversation.summary(), "assistant: First.");
        assert_eq!(report.text, None);
        assert!(!audio.is_playing());
    }

    #[tokio::test]
    async fn paused_unverified_turn_commits_only_the_heard_prefix() {
        let (mut owner, audio) = speaking_owner("First. Unheard.", true);
        owner.record_outcome(CommandOutcome::AppliedUnverified);
        next_reply(&mut owner).await;
        tokio::task::yield_now().await;
        assert_eq!(audio.playback().len(), 2);
        audio.set_playback_position(Some(PlaybackPosition {
            key: audio.playback_key().unwrap(),
            precision: PlaybackPrecision::Confirmed,
            samples: 600,
        }));
        let (tx, rx) = oneshot::channel();
        owner.terminal = Some(tx);
        owner.interrupt(Paused).await.unwrap();
        owner.media_drain.take().unwrap().await.unwrap();
        let report = rx.await.unwrap().unwrap();
        assert_eq!(report.outcome, CommandOutcome::AppliedUnverified);
        assert_eq!(owner.context.conversation.summary(), "assistant: First.");
        assert_eq!(report.text, None);
        assert!(!audio.is_playing());
    }

    #[tokio::test]
    async fn cancelled_brain_unverified_turn_commits_only_the_heard_prefix() {
        let (mut owner, audio) = speaking_owner("First. Unheard.", true);
        owner.record_outcome(CommandOutcome::AppliedUnverified);
        next_reply(&mut owner).await;
        tokio::task::yield_now().await;
        assert_eq!(audio.playback().len(), 2);
        audio.set_playback_position(Some(PlaybackPosition {
            key: audio.playback_key().unwrap(),
            precision: PlaybackPrecision::Confirmed,
            samples: 600,
        }));
        let (tx, rx) = oneshot::channel();
        owner.terminal = Some(tx);
        owner.brain_event(Ok(BrainStep::Cancelled)).await;
        let report = rx.await.unwrap().unwrap();
        assert_eq!(report.outcome, CommandOutcome::AppliedUnverified);
        assert_eq!(owner.context.conversation.summary(), "assistant: First.");
        assert_eq!(report.text, None);
        assert!(!audio.is_playing());
    }

    async fn final_playback(stream_sentences: bool) -> (Owner, Arc<MockAudio>) {
        let (mut owner, audio) = speaking_owner("Done", stream_sentences);
        next_reply(&mut owner).await;
        let origin = owner.dialogue.as_ref().unwrap().origin();
        owner
            .brain_event(Ok(BrainStep::Event(BrainEvent::UtteranceComplete, origin)))
            .await;
        owner.settle_turn().await;
        assert_eq!(owner.status.state, Listening);
        (owner, audio)
    }

    #[tokio::test]
    async fn speech_started_preserves_submitted_playback() {
        let (mut owner, audio) = final_playback(true).await;
        owner.playback.take().unwrap().await.unwrap();
        assert!(audio.is_playing());

        owner
            .speech_event(VoiceInput::Raw(Some(Ok(SpeechEvent::SpeechStarted))))
            .await;
        assert!(audio.is_playing());
        assert!(owner.speech.is_some());
        assert_eq!(owner.status.state, Listening);
    }

    #[tokio::test]
    async fn speech_started_preserves_pending_playback_after_returning_to_listening() {
        let (mut owner, audio) = final_playback(false).await;
        assert!(owner.playback.as_mut().unwrap().now_or_never().is_none());
        assert!(audio.is_playing());

        owner
            .speech_event(VoiceInput::Raw(Some(Ok(SpeechEvent::SpeechStarted))))
            .await;
        assert!(audio.is_playing());
        assert!(owner.playback.is_some());
        assert!(owner.speech.is_some());
        assert_eq!(owner.status.state, Listening);
    }
}
