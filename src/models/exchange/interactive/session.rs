use super::*;

impl Session {
    pub(super) async fn start(
        &mut self,
        destination: &Destination,
        prompt_epoch: EpochId,
    ) -> Result<(), ModelError> {
        let connection_id = next_connection();
        self.surface = self.snapshot().map(|s| s.surface);
        // Owner supplies the opening view. Do not race it with a passive capture.
        self.capture.started(Instant::now());
        self.epoch = Some(PromptEpoch {
            connection_id,
            prompt_epoch,
        });
        if let Destination::Brain(events) = destination {
            events
                .emit(BrainEvent::EpochStarted {
                    connection_id,
                    prompt_epoch,
                })
                .await?;
        }
        // The stream producer can run ahead of the receiver. Let Owner install
        // the new socket identity before accepting a response or an image.
        if self.owner.is_some() {
            tokio::task::yield_now().await;
            self.bind_response();
        }
        if self.latest.is_some() {
            self.pacer.request(CapturePriority::Inference);
        }
        Ok(())
    }

    pub(super) fn snapshot(&self) -> Option<ExchangeSnapshot> {
        self.owner
            .as_ref()?
            .latest()
            .filter(|s| s.admitted() && self.folded.privacy.matches(&s.handover.privacy))
    }

    // The entire socket (including encodes, JPEG aliases and pending clean
    // replacements) belongs to the admission that installed its prefix.
    // A privacy failure is terminal. Never restore a mark as on barge-in.
    pub(super) fn check_privacy(&mut self) -> Result<(), ModelError> {
        if self.owner.is_none()
            || self
                .snapshot()
                .is_some_and(|s| Some(s.surface) == self.surface)
        {
            return Ok(());
        }
        *self = Self {
            owner: self.owner.take(),
            ..Self::default()
        };
        Err(ModelError::Cancelled)
    }

    pub(super) fn bind_response(&mut self) {
        if self.active.is_none()
            && let Some(state) = self.snapshot()
            && Some(state.surface) == self.surface
            && let Some(epoch) = self.epoch
            && state.response.exchange.connection_id == epoch.connection_id
            && state.response.exchange.prompt_epoch == epoch.prompt_epoch
            && state.response.exchange.stream_turn == self.turns_ended + 1
            && state.deadline.is_some()
        {
            if self.playback.draining.is_some() {
                self.playback = Playback::default();
            }
            self.active = Some(state.response);
        }
    }

    pub(super) fn eligible(&self) -> bool {
        self.owner.is_none()
            || self.snapshot().is_some_and(|s| {
                Some(s.surface) == self.surface && self.active.as_ref() == Some(&s.response)
            })
    }

    pub(super) fn exchange(&self) -> ExchangeRef {
        if let Some(binding) = &self.active {
            return binding.exchange;
        }
        // Standalone streams have socket-local delivery receipts only.
        ExchangeRef {
            connection_id: self
                .epoch
                .map_or(crate::models::ConnectionId(0), |e| e.connection_id),
            prompt_epoch: self.epoch.map_or(EpochId::default(), |e| e.prompt_epoch),
            stream_turn: self.turns_ended + 1,
            exchange_id: 0,
        }
    }

    fn has_interruptible_output(&self) -> bool {
        self.response.busy()
            || self.active_response.is_some()
            || !self.pending.is_empty()
            || self.visual.is_some()
            || self.speaking
            || self.snapshot().is_some_and(|s| {
                s.playback.is_some() && self.playback.draining.as_ref() == Some(&s.response)
            })
    }

    pub(super) fn playback_report(&mut self, interrupted: bool) -> Option<Outbound<'_>> {
        let state = self.snapshot()?;
        if self.active.as_ref().or(self.playback.draining.as_ref()) != Some(&state.response)
            || (self.playback.draining.is_some() && state.playback.is_none())
        {
            self.playback = Playback::default();
            return None;
        }
        let key = state.playback?;
        if key.epoch != state.response.exchange.prompt_epoch {
            return None;
        }
        self.playback
            .report(self.owner.as_ref()?, key, self.capabilities, interrupted)
    }

    fn uploaded(&mut self) {
        self.usage.record_image();
        self.images += 1;
        if !self.capabilities.context_window_compression && self.images >= IMAGE_BUDGET {
            self.request_rotation(EpochRotationReason::ImageBudget);
        }
    }

    pub(super) async fn forward_ready_audio<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        connection: &mut Connection<S>,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
    ) -> Result<bool, ModelError> {
        if ctx.cancellation_token.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        // Combined frames already own their real microphone samples.
        if self.capabilities.combined_av_frames {
            return Ok(false);
        }
        // Look past replaceable successors, preserving all control edges.
        for _ in 0..MAX_COALESCED_OBSERVATIONS {
            let Some(Some(BrainInput::Audio(_) | BrainInput::Observation { .. })) =
                tokio::task::unconstrained(Pin::new(&mut *input).peek()).now_or_never()
            else {
                return Ok(false);
            };
            match input.next().await {
                Some(BrainInput::Observation {
                    observation,
                    scene_revision,
                }) => {
                    self.queue_frame(observation, scene_revision);
                }
                Some(audio @ BrainInput::Audio(_)) => {
                    self.revoke();
                    self.send_input(ctx, connection, audio).await?;
                    return Ok(true);
                }
                _ => unreachable!(),
            }
        }
        // Yield and recheck cancellation between batches of successors.
        Ok(true)
    }

    pub(super) fn measure_write(&mut self, elapsed: Duration) {
        // A write that occupies more than 100 ms competes with voice.
        // Two slow writes reduce each optional dimension to one quarter.
        if elapsed >= Duration::from_millis(100) {
            self.image_pressure = (self.image_pressure + 1).min(2);
            if self.image_pressure == 2
                && self.visual.is_none()
                && self.pending.is_empty()
                && self.latest.take().is_some()
            {
                let dropped = self.next_sequence();
                self.pacer.cancel();
                self.pacer
                    .feedback_pacing(PacingFeedback::CongestionDrop(dropped));
            }
        } else {
            self.image_pressure = self.image_pressure.saturating_sub(1);
        }
    }

    async fn flush_image<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        destination: &Destination,
        connection: &mut Connection<S>,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
    ) -> Result<bool, ModelError> {
        let mut retired = false;
        let deadline = self
            .delivery_deadline()
            .map_or(ctx.deadline, |d| d.min(ctx.deadline));
        loop {
            let watchdog = self.response.wakeup();
            let demand = self.demand_at();
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(watchdog.unwrap_or(deadline)), if watchdog.is_some() => {
                    self.response.check(destination, &mut connection.socket).await?;
                }
                // A partial write cannot be skipped or retried on this socket.
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(ModelError::Transport("frame_delivery_timeout".into()));
                }
                progress = socket_progress(&mut connection.socket) => match progress? {
                    Progress::Flushed => {
                        connection.writing_image = false;
                        return Ok(!retired);
                    }
                    Progress::Incoming(packet) => {
                        match self.handle_incoming(ctx, destination, connection, packet, true).await? {
                            Some(invalidated) => retired |= invalidated,
                            None => return Err(ModelError::Transport("WebSocket closed during image upload".into())),
                        }
                    }
                },
                // Keep one successor and up to one second of 16 kHz audio.
                Some(BrainInput::Audio(_) | BrainInput::Observation { .. }) = Pin::new(&mut *input).peek(),
                    if !retired && self.buffered_mic.len() < 16_000 => {
                    match input.next().await {
                        Some(BrainInput::Audio(pcm)) => self.buffered_mic.extend(pcm),
                        Some(BrainInput::Observation { observation, scene_revision }) => self.queue_frame(observation, scene_revision),
                        _ => unreachable!(),
                    }
                }
                _ = tokio::time::sleep_until(demand.unwrap_or(deadline)), if !retired && demand.is_some() => {
                    self.request_frame();
                    tokio::task::yield_now().await;
                }
            }
        }
    }

    fn pointing_source(&self) -> Option<&CleanSource> {
        self.baseline
            .as_ref()
            .filter(|b| b.pointable)
            .map(|b| &b.screen.source)
    }

    fn retire_pointing(&mut self) {
        if let Some(base) = &mut self.baseline {
            base.pointable = false;
        }
    }

    pub(super) async fn publish<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        destination: &Destination,
        connection: &mut Connection<S>,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
        frame: EncodedFrame,
    ) -> Result<(), ModelError> {
        self.check_privacy()?;
        let EncodedFrame {
            exchange,
            offered,
            id,
            revision,
            view,
        } = frame;
        let clear = matches!(view, Ok(View::Clear(_)));
        let mark = matches!(view, Ok(View::Mark(_)));
        if clear && self.surface != self.snapshot().map(|s| s.surface) {
            return Ok(());
        }
        if !clear
            && (exchange != self.exchange()
                || !self.eligible()
                || self
                    .visual
                    .as_ref()
                    .is_some_and(|wait| wait.offered != Some(offered))
                || (mark
                    && self
                        .pointing_source()
                        .is_none_or(|s| (s.id, s.revision) != (id, revision))))
        {
            return Ok(());
        }
        if mark && matches!(self.pointing.front(), Some((_, _, Some(_)))) {
            // Owner has already replaced this cue (including hint -> physical F8).
            // Keep both edges when a short hold has already ended.
            return Ok(());
        }
        let view = match view {
            Err(_)
                if self
                    .visual
                    .as_ref()
                    .is_some_and(|w| w.offered == Some(offered)) =>
            {
                return self
                    .resume_visual(ctx, connection, Some(RefusalCode::FrameDeliveryUnavailable))
                    .await;
            }
            other => other?,
        };
        let (kind, jpeg, unchanged) = match &view {
            View::Mark(data) => (FrameView::Decorated, data, None),
            View::Clear(data) => (FrameView::CleanPostPointing, data.as_ref(), None),
            View::Screen {
                jpeg, unchanged, ..
            } => (FrameView::Clean, jpeg.as_ref(), *unchanged),
        };
        let mut delivery = FrameDelivery::inference(
            exchange,
            offered,
            self.surface.map_or(0, |s| s.surface_id),
            id,
            kind,
        )?;
        let previous = self.baseline.as_ref().map(|b| b.delivery);
        delivery.acknowledged_baseline = unchanged;
        if unchanged.is_none() {
            let combined = self.capabilities.combined_av_frames;
            let audio = combined.then(|| std::mem::take(&mut self.buffered_mic));
            self.delivery.writing(offered);
            let deadline = self
                .delivery_deadline()
                .map_or(ctx.deadline, |d| d.min(ctx.deadline));
            let started = Instant::now();
            if (!mark && !clear)
                || (self.capabilities.max_fps.is_some() && connection.wire.pace_pointing())
            {
                self.pacer.started(started);
            }
            tokio::time::timeout_at(deadline, connection.enqueue_image(ctx, jpeg, audio))
                .await
                .map_err(|_| ModelError::Transport("frame_delivery_timeout".into()))??;
            if mark {
                // Even a partially flushed mark may reach the peer during
                // cancellation. Keep its replacement ready before polling reads.
                let base = self.baseline.as_ref().ok_or_else(invalid_response)?;
                self.marked_source = Some(Replacement {
                    id,
                    revision,
                    exchange,
                    jpeg: base.jpeg.clone(),
                });
            }
            if !self
                .flush_image(ctx, destination, connection, input)
                .await?
            {
                return Ok(());
            }
            self.check_privacy()?;
            self.measure_write(started.elapsed());
            self.delivery.flushed(offered)?;
            if !clear && (exchange != self.exchange() || !self.eligible()) {
                self.delivery.cancel();
                return Ok(());
            }
            self.uploaded();
            if combined {
                self.audio = true;
                self.awaiting_turn = true;
                self.resumed = false;
            }
        }
        if clear {
            self.marked_source = None;
            self.capture.started(Instant::now());
        }
        if !self.eligible() || exchange != self.exchange() {
            self.delivery.cancel();
            return Ok(());
        }
        if mark {
            return self.delivered(destination, delivery, None).await;
        }
        let Some(ack) = delivery.inference_ack(exchange, offered, previous) else {
            self.delivery.cancel();
            return Ok(());
        };
        // No candidate becomes reusable on encode, enqueue, or a failed
        // receipt. Recheck the binding after backpressure on the event queue.
        self.delivered(destination, delivery, Some(ack)).await?;
        self.check_privacy()?;
        if !self.eligible() || exchange != self.exchange() {
            return Ok(());
        }
        let ready = self.visual.as_ref().map_or(Ok(false), |wait| {
            wait.ready(self.active.as_ref(), revision, delivery, previous)
        });
        self.marked_source = None;
        if let View::Screen { screen, jpeg, .. } = view {
            // A fresh ID may point at the same pixels. Keep the actual
            // upload receipt as the sole base for subsequent aliases.
            let uploaded = if unchanged.is_some() {
                self.usage.record_skipped_frame();
                previous.ok_or_else(invalid_response)?
            } else {
                delivery
            };
            self.baseline = Some(Baseline {
                screen: *screen,
                delivery: uploaded,
                jpeg,
                pointable: true,
            });
            if unchanged.is_none() {
                self.pacer.feedback(FrameAck::Delivered(offered));
            }
        } else if let Some(base) = &mut self.baseline {
            base.delivery = delivery;
        }
        if let crate::frame::FrameDelivery::Unchanged {
            last_sent_observation_id,
            ..
        } = ack
        {
            self.scene.observation_id = Some(last_sent_observation_id);
        } else {
            self.scene.observation_id = Some(id);
            self.scene.revision = revision;
        }
        if self.epoch.is_none() {
            self.awaiting_turn = true;
        }
        match ready {
            Ok(false) => Ok(()),
            result => self.resume_visual(ctx, connection, result.err()).await,
        }
    }

    async fn delivered(
        &mut self,
        destination: &Destination,
        delivery: FrameDelivery,
        legacy: Option<crate::frame::FrameDelivery>,
    ) -> Result<(), ModelError> {
        self.delivery.validate(delivery)?;
        if let (Some(epoch), Destination::Brain(events)) = (self.epoch, destination) {
            if self.owner.is_some() {
                events
                    .emit(BrainEvent::FrameReceipt { epoch, delivery })
                    .await?;
            } else if let Some(delivery) = legacy {
                events
                    .emit(BrainEvent::FrameDelivery { epoch, delivery })
                    .await?;
            }
        }
        self.delivery.delivered();
        Ok(())
    }

    fn request_rotation(&mut self, reason: EpochRotationReason) {
        if let Some(PromptEpoch {
            connection_id,
            prompt_epoch,
        }) = self.epoch
        {
            let rotation = self.rotation.get_or_insert(EpochRotation {
                connection_id,
                prompt_epoch,
                reason,
            });
            if reason == EpochRotationReason::ServerGoAway && self.offer.is_none() {
                rotation.reason = reason;
            }
        }
    }

    pub(super) fn can_upload(&self) -> bool {
        self.capabilities.image_ready(self.audio, self.text_input)
    }

    pub(super) fn quiet(&self) -> bool {
        !self.awaiting_turn
            && !self.response.busy()
            && self.active_response.is_none()
            && self.visual.is_none()
            && !self.audio_pending
            && self.buffered_mic.is_empty()
            && self.pending_interrupted.is_empty()
            && self.pending.is_empty()
            && self.deferred_tools.is_empty()
            && self.delivery.idle()
            && self.pointing.is_empty()
            && (self.latest.is_none() || !self.can_upload())
    }

    pub(super) fn retiring(&self) -> bool {
        self.offer.is_some()
            && self
                .rotation
                .is_some_and(|r| r.reason == EpochRotationReason::ServerGoAway)
    }

    fn revoke(&mut self) {
        self.offer = None;
        self.granted = false;
    }

    pub(super) fn next_sequence(&mut self) -> FrameSequence {
        self.sequence += 1;
        FrameSequence {
            stream_generation: self.exchange().connection_id.0,
            sequence: self.sequence,
        }
    }

    pub(super) fn queue_frame(&mut self, observation: Observation, revision: u64) {
        if !self.capabilities.vision
            || observation.observation_id == 0
            || !self.eligible()
            || self
                .snapshot()
                .is_some_and(|s| !s.handover.privacy.admits_frame(observation.observation_id))
        {
            return;
        }
        if let Some(wait) = &self.visual {
            if !wait.target.accepts(&observation) {
                if matches!(wait.target, PostAction::After { .. }) {
                    self.capture
                        .kick(CapturePriority::VerificationOrContinuation);
                }
                return;
            }
            self.capture.cancel();
        }
        if self.capabilities.combined_av_frames {
            self.pointing.clear();
        }
        if self.latest.replace((observation, revision)).is_some() {
            let skipped = self.next_sequence();
            self.pacer
                .feedback_pacing(PacingFeedback::Coalesced(skipped));
        }
        self.pacer.request(if self.visual.is_some() {
            CapturePriority::VerificationOrContinuation
        } else {
            CapturePriority::Inference
        });
    }

    // Edges bypass the static-scene gate. Only the usual successful dispatch
    // path above can acknowledge either the mark or its clean replacement.
    pub(super) fn admit_pointing(&mut self, image_limit: Option<(u32, u32)>) {
        if self.check_privacy().is_err() {
            return;
        }
        while let Some((source, revision, position)) = self.pointing.pop_front() {
            let id = source.observation_id;
            let (exchange, cached) = match position {
                Some(_)
                    if self
                        .pointing_source()
                        .is_some_and(|s| s.matches(&source, revision)) =>
                {
                    (self.exchange(), None)
                }
                None => {
                    let Some(marked) = &self.marked_source else {
                        continue;
                    };
                    if (marked.id, marked.revision) != (id, revision) {
                        continue;
                    }
                    (marked.exchange, Some(marked.jpeg.clone()))
                }
                _ => continue,
            };
            let offered = self.next_sequence();
            self.offer_frame(
                async move {
                    let view = match cached {
                        Some(jpeg) => Ok(View::Clear(jpeg)),
                        None => BrainVisual {
                            source: &source,
                            scene_revision: revision,
                        }
                        .realtime_jpeg(image_limit, position)
                        .await
                        .map(View::Mark),
                    };
                    EncodedFrame {
                        exchange,
                        offered,
                        id,
                        revision,
                        view,
                    }
                }
                .boxed(),
            );
            break;
        }
    }

    pub(super) fn admit_latest(&mut self, image_limit: Option<(u32, u32)>) {
        let now = Instant::now();
        // Check before even computing the RGBA digest.
        if self.latest.is_none()
            || self.check_privacy().is_err()
            || self.pacer.due_at(now).is_none_or(|due| due > now)
        {
            return;
        }
        // Reserve the encoding slot now. Charge the upload clock only when
        // the write starts, even if the encoder waited for matching audio.
        self.pacer.cancel();
        if let Some((observation, revision)) = self.latest.take() {
            let offered = self.next_sequence();
            let exchange = self.exchange();
            if let Some(wait) = &mut self.visual {
                wait.offer(
                    &observation,
                    revision,
                    exchange,
                    self.surface.map_or(0, |s| s.surface_id),
                    offered,
                );
            }
            let visual = BrainVisual {
                source: &observation,
                scene_revision: revision,
            };
            let evidence = self.visual.is_some();
            let image_limit = if evidence {
                image_limit
            } else {
                media::optional_limit(
                    observation.frame.dimensions(),
                    image_limit,
                    self.image_pressure,
                )
            };
            let mut screen = Screen::new(&visual, self.surface, image_limit);
            let cached = self
                .baseline
                .as_ref()
                .filter(|base| {
                    (!evidence || !base.screen.reduced)
                        && self.scene.revision == revision
                        && base.matches(&screen, exchange, offered)
                })
                .map(|base| {
                    screen.reduced = base.screen.reduced;
                    (base.jpeg.clone(), base.delivery.frame)
                });
            let marked = self.marked_source.is_some();
            self.offer_frame(
                async move {
                    let data = match cached {
                        Some((jpeg, frame)) => Ok((jpeg, (!marked).then_some(frame))),
                        None => BrainVisual {
                            source: &observation,
                            scene_revision: revision,
                        }
                        .realtime_screen(image_limit, evidence)
                        .await
                        .and_then(|(data, reduced)| {
                            screen.reduced = reduced;
                            Baseline::cache_jpeg(data)
                        })
                        .map(|jpeg| (jpeg, None)),
                    };
                    EncodedFrame {
                        exchange,
                        offered,
                        id: observation.observation_id,
                        revision,
                        view: data.map(|(jpeg, unchanged)| View::Screen {
                            screen: Box::new(screen),
                            jpeg,
                            unchanged,
                        }),
                    }
                }
                .boxed(),
            );
        }
    }

    pub(super) async fn drain_and_admit<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
        connection: &mut Connection<S>,
        open: &mut bool,
        next_frame: Instant,
        initial_fresh: bool,
    ) -> Result<(), ModelError> {
        // The timer and queued input can become ready together. Preserve
        // FIFO order across audio and text while refreshing video and deferring
        // tool results until readable server cancellations have settled.
        let mut fresh = initial_fresh;
        loop {
            let mut drained = false;
            for _ in 0..MAX_COALESCED_OBSERVATIONS {
                if self.capabilities.combined_av_frames
                    && self.latest.is_some()
                    && matches!(
                        tokio::task::unconstrained(Pin::new(&mut *input).peek()).now_or_never(),
                        Some(Some(BrainInput::Audio(_)))
                    )
                {
                    drained = true;
                    break;
                }
                match tokio::task::unconstrained(input.next()).now_or_never() {
                    None => {
                        drained = true;
                        break;
                    }
                    Some(None) => {
                        *open = false;
                        if !fresh {
                            self.latest = None;
                        }
                        drained = true;
                        break;
                    }
                    Some(Some(BrainInput::Observation {
                        observation,
                        scene_revision,
                    })) => {
                        fresh |= observation.captured_at >= next_frame;
                        self.queue_frame(observation, scene_revision);
                    }
                    Some(Some(BrainInput::ToolResult { command_id, result })) => {
                        if self.pending.contains_key(&command_id) {
                            self.deferred_tools.push_back((command_id, result));
                        }
                        return Ok(());
                    }
                    Some(Some(other)) => self.send_input(ctx, connection, other).await?,
                }
            }
            if drained || self.visual.is_some() {
                self.admit_pointing(connection.image_limit);
                if self.delivery.idle() {
                    self.admit_latest(connection.image_limit);
                }
                return Ok(());
            }
            tokio::task::consume_budget().await;
        }
    }

    pub(super) async fn handle_input<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
        connection: &mut Connection<S>,
        open: &mut bool,
        next_frame: Option<Instant>,
        item: Option<BrainInput>,
    ) -> Result<(), ModelError> {
        if matches!(item, Some(BrainInput::Continue))
            && self
                .rotation
                .is_some_and(|r| r.reason == EpochRotationReason::ServerGoAway)
            && self.quiet()
            && !self.task_finished
        {
            // A committed rotation must not send a fresh request to the old socket.
            self.continue_after_rotation = true;
            return Ok(());
        }
        if !matches!(
            item,
            Some(BrainInput::RotateEpoch(_) | BrainInput::ToolResult { .. })
        ) {
            self.revoke();
        }
        match item {
            Some(BrainInput::Audio(pcm)) if self.capabilities.combined_av_frames => {
                // A warm turn may also enqueue its first PCM and observation
                // together. Never wait for a future capture to forward audio.
                if self.delivery.idle()
                    && self.can_upload()
                    && matches!(
                        tokio::task::unconstrained(Pin::new(&mut *input).peek()).now_or_never(),
                        Some(Some(BrainInput::Observation { .. }))
                    )
                    && let Some(BrainInput::Observation {
                        observation,
                        scene_revision,
                    }) = input.next().await
                {
                    self.bind_response();
                    self.queue_frame(observation, scene_revision);
                    self.admit_latest(connection.image_limit);
                }
                self.send_input(ctx, connection, BrainInput::Audio(pcm))
                    .await?;
            }
            Some(BrainInput::Observation {
                observation,
                scene_revision,
            }) => {
                let had_cached = self.latest.is_some();
                let captured_at = observation.captured_at;
                self.queue_frame(observation, scene_revision);
                if !self.can_upload() {
                    return Ok(());
                }
                if let Some(next_frame) = next_frame
                    && self
                        .pacer
                        .due_at(Instant::now())
                        .is_some_and(|due| Instant::now() >= due)
                    && self.delivery.idle()
                {
                    if had_cached {
                        self.drain_and_admit(
                            ctx,
                            input,
                            connection,
                            open,
                            next_frame,
                            captured_at >= next_frame,
                        )
                        .await?;
                    } else {
                        self.admit_latest(connection.image_limit);
                    }
                }
            }
            Some(BrainInput::ToolResult { command_id, result }) => {
                if self.pending.contains_key(&command_id) {
                    self.revoke();
                    self.deferred_tools.push_back((command_id, result));
                }
            }
            Some(other) => self.send_input(ctx, connection, other).await?,
            None => {
                self.latest = None;
                *open = false;
            }
        }
        Ok(())
    }

    fn stage_transcripts(&mut self) {
        if !self.transcript.is_empty() {
            self.staged
                .stage(&BrainInput::Text(std::mem::take(&mut self.transcript)));
        }
        self.staged.answer(&self.answer);
        self.answer.clear();
    }

    pub(super) async fn finish_turn(
        &mut self,
        ctx: &Ctx,
        events: &Events<BrainEvent>,
        mut terminal: BrainEvent,
    ) -> Result<(), ModelError> {
        self.check_privacy()?;
        self.task_finished = matches!(terminal, BrainEvent::TaskFinish(_));
        if let BrainEvent::TaskFinish(finish) = &terminal {
            self.answer.clear();
            StagedTurn::append_delta(&mut self.answer, &finish.summary)?;
            self.audio_pending = false;
        }
        self.speaking = false;
        self.baseline = None;
        self.response.disarm();
        self.done_while_pending = false;
        self.awaiting_turn = false;
        if self.owner.is_some()
            && !self.turn_withdrawn
            && self.eligible()
            && !self.transcript.is_empty()
        {
            let transcript = BrainEvent::InputTranscript(std::mem::take(&mut self.transcript));
            if self.active.as_ref().is_some_and(|a| a.origin.turn_id == 0) {
                terminal = transcript;
            } else {
                events.emit(transcript).await?;
            }
        }
        self.stage_transcripts();
        if std::mem::take(&mut self.turn_withdrawn) || self.owner.is_some() {
            // Transcripts and sibling results can arrive after withdrawal.
            self.staged.abort();
        } else if self.pending.is_empty() {
            // Local eviction never requires a socket rotation.
            self.staged.commit(&mut self.folded);
        }
        // A dormant connection may close before the next rotation is granted.
        if self.owner.is_none()
            && let Some(prefix) = self.prefixes.lock().unwrap().get_mut(&ctx.session_id)
        {
            Arc::make_mut(prefix).summary = self.folded.working_summary();
        }
        self.turns_ended += 1;
        if self.task_finished {
            self.malformed_calls = 0;
        }
        self.batches = ToolBatches::default();
        if self.active.is_some()
            && self.playback.received != 0
            && (self.capabilities.truncate || self.capabilities.cumulative_ack)
        {
            self.playback.draining = self.active.take();
        } else {
            self.active = None;
            self.playback = Playback::default();
        }
        self.scene = tools::Scene::default();
        self.latest = None;
        self.pacer.cancel();
        self.capture.cancel();
        events.emit(terminal).await?;
        if self.rotation.is_some() && self.owner.is_some() {
            // Let Owner publish any remaining playback before the barrier.
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    pub(super) async fn send_input<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        connection: &mut Connection<S>,
        item: BrainInput,
    ) -> Result<(), ModelError> {
        self.check_privacy()?;
        match item {
            BrainInput::FlushEpoch {
                rotation,
                replacement,
            } => {
                if self.epoch == Some(rotation.epoch()) {
                    self.revoke();
                    self.rotation = Some(rotation);
                    // Owner supplies the latest admitted handover on rotation.
                    if self.owner.is_none() {
                        self.flush_watermark = Some(self.folded.watermark());
                        self.replacement = Some(replacement);
                    }
                }
                return Ok(());
            }
            BrainInput::RotateEpoch(grant) => {
                if self.rotation == Some(grant)
                    && self.epoch == Some(grant.epoch())
                    && self.offer.is_some()
                    && self.quiet()
                {
                    self.granted = true;
                }
                return Ok(());
            }
            BrainInput::Pointing {
                epoch,
                observation,
                scene_revision,
                cue,
            } => {
                if self.epoch == Some(epoch)
                    && cue.observation_id == observation.observation_id
                    && self
                        .snapshot()
                        .is_none_or(|s| s.handover.privacy.admits_frame(observation.observation_id))
                    && (cue.point.is_none()
                        || self
                            .pointing_source()
                            .is_some_and(|s| s.matches(&observation, scene_revision)))
                    && self.can_upload()
                {
                    if self.capabilities.combined_av_frames {
                        if self.visual.is_some() {
                            return Ok(());
                        }
                        self.latest = None;
                        self.pointing.clear();
                    }
                    if let Some((last, revision, Some(point))) = self.pointing.back_mut()
                        && last.observation_id == cue.observation_id
                        && *revision == scene_revision
                        && let Some(next) = cue.point
                    {
                        *point = next;
                    } else {
                        self.pointing
                            .push_back((observation, scene_revision, cue.point));
                    }
                }
                return Ok(());
            }
            BrainInput::Observation { .. } => unreachable!("observations use the video encoder"),
            BrainInput::Continue => {
                if self.task_finished {
                    return Ok(());
                }
                if !self.pending.is_empty()
                    || self.visual.is_some()
                    || self.awaiting_turn
                    || self.response.blocks_create()
                {
                    return Err(ModelError::Protocol(
                        "No settled response to continue".into(),
                    ));
                }
                // The Owner publishes the new socket identity after EpochStarted.
                // A prior Continue can already be queued when that ACK arrives.
                if let (Some(owner), Some(epoch)) = (&self.owner, self.epoch) {
                    let ended = self.turns_ended;
                    let mut state = owner.state.clone();
                    let opening = state.borrow().clone();
                    let deadline = opening
                        .deadline
                        .ok_or(ModelError::Cancelled)?
                        .min(ctx.deadline);
                    let current = tokio::time::timeout_at(
                        deadline,
                        state.wait_for(|s| {
                            s.response.origin != opening.response.origin
                                || s.surface != opening.surface
                                || s.deadline.is_none()
                                || (s.response.exchange.connection_id == epoch.connection_id
                                    && s.response.exchange.prompt_epoch == epoch.prompt_epoch
                                    && s.response.exchange.stream_turn > ended)
                        }),
                    )
                    .await
                    .map_err(|_| ModelError::DeadlineExceeded)?
                    .map_err(|_| ModelError::Cancelled)?;
                    if current.response.origin != opening.response.origin
                        || current.surface != opening.surface
                    {
                        return Err(ModelError::Cancelled);
                    }
                }
                self.bind_response();
                if !self.eligible() {
                    return Err(ModelError::Cancelled);
                }
                let next = if self.capabilities.continuation
                    == Some(ContinuationTrigger::ResponseCreate)
                {
                    Outbound::Respond
                } else {
                    Outbound::Text(super::super::CONTINUE_PROMPT)
                };
                connection.dispatch(ctx, next).await?;
                if connection.after_screen.is_none() {
                    self.response.wait();
                }
                self.resumed = false;
            }
            BrainInput::Text(ref text) => {
                crate::context::replay::check_objective(text)?;
                self.bind_response();
                if !self.eligible() {
                    return Ok(());
                }
                if self.owner.is_none() {
                    self.staged.stage(&item);
                }
                self.malformed_calls = 0;
                self.task_finished = false;
                self.continue_after_rotation = false;
                connection.dispatch(ctx, Outbound::Text(text)).await?;
                if connection.after_screen.is_none() && !text.is_empty() {
                    self.response.wait();
                }
                self.text_input = true;
                self.resumed = false;
            }
            BrainInput::Audio(pcm) => {
                if !self.capabilities.audio_input || pcm.is_empty() {
                    return Ok(());
                }
                self.bind_response();
                if !self.eligible() {
                    return Ok(());
                }
                if self.capabilities.combined_av_frames && !self.delivery.idle() {
                    self.buffered_mic.extend(pcm);
                    return Ok(());
                }
                self.task_finished = false;
                self.continue_after_rotation = false;
                connection.dispatch(ctx, Outbound::Audio(pcm)).await?;
                self.audio = true;
                self.resumed = false;
                if self.audio_policy != AudioPolicy::Continuous {
                    self.audio_pending = true;
                    return Ok(());
                }
            }
            BrainInput::ToolResult {
                ref command_id,
                ref result,
            } => {
                // Withdrawal can cross an already queued local result.
                let Some((name, key)) = self.pending.get(command_id) else {
                    return Ok(());
                };
                if !self.eligible()
                    || key.connection_id != self.exchange().connection_id
                    || key.turn.turn_id != self.turns_ended + 1
                    || key.turn.session_id != ctx.session_id
                    || self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.origin.generation_id != key.turn.generation_id)
                {
                    return Ok(());
                }
                let is_view_tool = matches!(name.as_str(), "wait" | "inspect");
                let target = PostAction::for_result(name, result, self.scene.observation_id);
                self.batches.settle(command_id, Some(result))?;
                let mut output = result.wire_payload();
                if self.owner.is_none() {
                    self.stage_transcripts();
                    if target.is_some() {
                        // A later interruption discards drafts, never settled facts.
                        let mut settled = StagedTurn::default();
                        settled.stage(&item);
                        settled.commit(&mut self.folded);
                    } else {
                        self.staged.stage(&item);
                    }
                }
                if let Some(target) = target {
                    let state = self.snapshot();
                    let step = state
                        .as_ref()
                        .and_then(|s| s.tool.as_ref())
                        .filter(|(id, step)| {
                            id == command_id
                                && self
                                    .active
                                    .as_ref()
                                    .is_some_and(|a| a.origin == step.origin)
                        })
                        .map(|(_, step)| step.clone());
                    self.retire_pointing();
                    // An encode or audio wait from before the action cannot
                    // satisfy the new post-action barrier.
                    self.delivery.cancel();
                    self.pointing.clear();
                    self.scene.observation_id = None;
                    if self.capabilities.vision
                        && (self.owner.is_none() || step.is_some() || is_view_tool)
                    {
                        let now = Instant::now();
                        let wait_until = (now + Duration::from_secs(1))
                            .max(self.pacer.next_slot(now) + Duration::from_millis(250));
                        let deadline = state
                            .and_then(|s| s.deadline)
                            .unwrap_or(ctx.deadline)
                            .min(wait_until);
                        let hold_result = self.capabilities.continuation
                            == Some(ContinuationTrigger::ToolResponse);
                        self.visual = Some(VisualWait {
                            command_id: command_id.clone(),
                            target,
                            deadline,
                            read_only: if is_view_tool && step.is_none() {
                                self.active.clone()
                            } else {
                                None
                            },
                            expected: None,
                            step,
                            pending: None,
                            offered: None,
                            answer: hold_result.then(|| output.take()),
                        });
                        self.latest = self.latest.take().filter(|(frame, _)| {
                            self.visual
                                .as_ref()
                                .is_some_and(|wait| wait.target.accepts(frame))
                        });
                        if self.latest.is_some() {
                            self.pacer
                                .request(CapturePriority::VerificationOrContinuation);
                        } else if self
                            .visual
                            .as_ref()
                            .is_some_and(|wait| matches!(wait.target, PostAction::After { .. }))
                        {
                            self.capture
                                .kick(CapturePriority::VerificationOrContinuation);
                        } else {
                            self.capture.cancel();
                        }
                        if hold_result {
                            self.awaiting_turn = true;
                            return Ok(());
                        }
                    } else {
                        Self::delivery_failure(&mut output, RefusalCode::FrameDeliveryUnavailable);
                    }
                }
                self.answer_tool(ctx, connection, command_id, output)
                    .await?;
            }
        }
        self.awaiting_turn = true;
        Ok(())
    }

    async fn answer_tool<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        connection: &mut Connection<S>,
        id: &str,
        output: Value,
    ) -> Result<(), ModelError> {
        let Some((name, key)) = self.pending.remove(id) else {
            return Ok(());
        };
        self.done_while_pending = false;
        connection
            .dispatch(
                ctx,
                Outbound::Answers {
                    items: vec![Answer {
                        id: &key.call_id,
                        name: &name,
                        output,
                        correction: false,
                    }],
                    complete: self.pending.is_empty(),
                },
            )
            .await?;
        if self.pending.is_empty() && (connection.after_screen.is_none() || self.response.open()) {
            self.response.wait();
        }
        Ok(())
    }

    pub(super) fn delivery_failure(output: &mut Value, code: RefusalCode) {
        output["frame_delivery"] = json!(code);
        output["retryable"] = json!(false);
    }

    pub(super) async fn resume_visual<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        connection: &mut Connection<S>,
        failure: Option<RefusalCode>,
    ) -> Result<(), ModelError> {
        let Some(wait) = self.visual.take() else {
            return Ok(());
        };
        self.capture.cancel();
        if failure.is_none() {
            self.capture.started(Instant::now());
        }
        if !self.eligible() {
            self.pending.remove(&wait.command_id);
            self.invalidate();
            connection.after_screen = None;
            return Ok(());
        }
        if let Some(code) = failure {
            // Realtime already received the execution result. Keep the delivery
            // failure local rather than issuing a duplicate function output.
            tracing::warn!(
                target: "deskdive::models::exchange::interactive",
                frame_delivery = %json!(code),
                "Post-action screen unavailable"
            );
            self.scene.observation_id = None;
            self.retire_pointing();
            self.latest = None;
            self.delivery.cancel();
            self.pacer.cancel();
        }
        if let Some(mut output) = wait.answer {
            if let Some(code) = failure {
                Self::delivery_failure(&mut output, code);
            }
            self.answer_tool(ctx, connection, &wait.command_id, output)
                .await?;
        }
        Ok(())
    }

    fn remember_id<T>(ids: &mut VecDeque<T>, id: T) {
        if ids.len() == 64 {
            ids.pop_front();
        }
        ids.push_back(id);
    }

    fn ignored_response(&self, id: &str) -> bool {
        self.retired_responses
            .iter()
            .map(|(id, _)| id)
            .chain(self.pending_interrupted.iter())
            .any(|other| other == id)
    }

    pub(super) fn stale_response(&self, id: Option<&str>) -> bool {
        if self.response.superseded() || (self.active.is_some() && !self.eligible()) {
            return true;
        }
        match id {
            Some(id) => {
                self.ignored_response(id)
                    || self
                        .active_response
                        .as_deref()
                        .is_some_and(|active| active != id)
            }
            None => {
                self.interrupted
                    && !(self.audio_policy == AudioPolicy::Continuous && self.active.is_some())
            }
        }
    }

    fn account<S>(&mut self, connection: &Connection<S>, usage: &Value, active: bool) {
        if usage.is_object() {
            self.usage.record(usage);
            connection.billing.settle_usage(usage);
            if !active {
                return;
            }
            let limit = self.capabilities.live_high_water_tokens().unwrap_or(96_000);
            if crate::context::BudgetAction::live(
                self.capabilities.usage,
                usage["input_tokens"].as_u64().unwrap_or_default(),
                Some(u64::from(limit)),
            )
            .requires_socket_rotation()
            {
                self.request_rotation(EpochRotationReason::ContextBudget);
            }
        }
    }

    // Terminal usage belongs to its original response even after barge-in.
    // Only the active response can end a turn or issue new tool calls.
    fn retire<S>(
        &mut self,
        connection: &Connection<S>,
        id: Option<String>,
        usage: &Value,
        cancelled: bool,
    ) -> bool {
        let reported = super::super::usage::reported(usage);
        if let Some(ref id) = id
            && let Some((_, billed)) = self
                .retired_responses
                .iter_mut()
                .find(|(prior, _)| prior == id)
        {
            if !*billed && reported {
                *billed = true;
                self.account(connection, usage, false);
            }
            return false;
        }
        let active = !cancelled && !self.stale_response(id.as_deref());
        self.account(connection, usage, active);
        if self.response.superseded() {
            // Only the interrupted request can release the queued response.create.
            if let Some(id) = id {
                if !self.pending_interrupted.is_empty() && !self.pending_interrupted.contains(&id) {
                    Self::remember_id(&mut self.retired_responses, (id, reported));
                    return false;
                }
                self.pending_interrupted.retain(|pending| pending != &id);
                Self::remember_id(&mut self.retired_responses, (id, reported));
            } else if let Some(id) = self.pending_interrupted.pop_front() {
                Self::remember_id(&mut self.retired_responses, (id, reported));
            }
            self.response.retire(false);
            return false;
        }
        if id.is_none() && self.active.is_some() && !self.eligible() {
            return false;
        }
        if let Some(id) = id {
            let stale = self.stale_response(Some(&id));
            self.pending_interrupted.retain(|pending| pending != &id);
            Self::remember_id(&mut self.retired_responses, (id, reported));
            if stale {
                return false;
            }
            self.active_response = None;
        } else if cancelled && let Some(id) = self.pending_interrupted.pop_front() {
            Self::remember_id(&mut self.retired_responses, (id, reported));
            return false;
        } else if let Some(id) = self.active_response.take() {
            Self::remember_id(&mut self.retired_responses, (id, reported));
        }
        true
    }

    pub(super) async fn handle_incoming<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        destination: &Destination,
        connection: &mut Connection<S>,
        incoming: Option<Value>,
        can_answer: bool,
    ) -> Result<Option<bool>, ModelError> {
        let Some(packet) = incoming else {
            if self.awaiting_turn
                || !self.deferred_tools.is_empty()
                || self.active_response.is_some()
            {
                return Err(ModelError::Transport(
                    "WebSocket closed before turn completed".into(),
                ));
            }
            return Ok(None);
        };
        let mut invalidated = false;
        if self.audio_policy == AudioPolicy::Continuous {
            self.bind_response();
        }
        let events = connection
            .wire
            .decode(packet, &|id| self.resumed || self.stale_response(id))?;
        if self.resumed {
            // Only a previously unbilled, identified terminal may add usage.
            for event in events {
                if let Event::Done {
                    id: Some(id),
                    usage,
                    ..
                } = event
                    && self.retired_responses.iter().any(|(old, _)| old == &id)
                {
                    self.retire(connection, Some(id), &usage, true);
                }
            }
            return Ok(Some(false));
        }
        let awaiting_prompt_send = connection.after_screen.is_some()
            && !self.response.busy()
            && self.pending.is_empty()
            && self.visual.is_none()
            && self.deferred_tools.is_empty();
        let awaiting_continue = connection.after_screen.as_ref().is_some_and(|frame| {
            frame["realtimeInput"]["text"].as_str() == Some(super::super::CONTINUE_PROMPT)
        });
        for event in events {
            match &event {
                Event::Calls(_) if awaiting_prompt_send && !awaiting_continue => continue,
                Event::Audio { pcm, .. } if pcm.is_empty() => continue,
                Event::Text(text) | Event::Transcript(text) if text.is_empty() => continue,
                _ => {}
            }
            if matches!(
                event,
                Event::Audio { .. } | Event::Text(_) | Event::Calls(_) | Event::Interrupted
            ) {
                self.done_while_pending = false;
            }
            match event {
                Event::GoAway => self.request_rotation(EpochRotationReason::ServerGoAway),
                Event::Usage(report) => {
                    self.account(connection, &report, !self.stale_response(None))
                }
                Event::EngineTurn(id) => {
                    if self.capabilities.cumulative_ack && self.eligible() {
                        self.playback.engine_turn = Some(id);
                        self.playback.awaiting_ack = false;
                    }
                }
                Event::PlaybackAccepted(id) => {
                    if self.playback.engine_turn.as_ref() == Some(&id) {
                        self.playback.awaiting_ack = false;
                    }
                }
                Event::Progress => self.response.advance(),
                Event::Listening => {
                    if !self.response.open() && self.pending.is_empty() {
                        self.response.disarm();
                        self.awaiting_turn = false;
                    }
                }
                Event::Committed => {
                    if self.interrupted
                        && !self.transcript.is_empty()
                        && let Destination::Brain(events) = destination
                        && self.owner.is_some()
                    {
                        self.active = None;
                        events
                            .emit(BrainEvent::InputTranscript(std::mem::take(
                                &mut self.transcript,
                            )))
                            .await?;
                    }
                    if self.eligible() && self.pending.is_empty() && !self.response.superseded() {
                        self.response.wait();
                    }
                }
                Event::CallProgress(_) if !self.capabilities.tools => {
                    return Err(ModelError::Protocol(
                        "Structured tools unavailable for this session".into(),
                    ));
                }
                Event::Started(id) | Event::CallProgress(id) if self.response.superseded() => {
                    if let Some(id) = id
                        && !self.ignored_response(&id)
                    {
                        Self::remember_id(&mut self.pending_interrupted, id);
                    }
                }
                Event::CallProgress(ref id) | Event::Started(ref id) => {
                    self.bind_response();
                    if !self.eligible()
                        || id
                            .as_deref()
                            .is_some_and(|id| self.stale_response(Some(id)))
                    {
                        continue;
                    }
                    self.revoke();
                    if !self.response.open() && matches!(event, Event::Started(_)) {
                        connection.after_screen = None;
                    }
                    self.response
                        .started(matches!(event, Event::CallProgress(_)));
                    if id.is_some() {
                        self.active_response.clone_from(id);
                    }
                    self.interrupted = false;
                    self.awaiting_turn = true;
                    self.speaking = true;
                }
                Event::SpeechStopped => {
                    if self.audio_policy == AudioPolicy::Continuous && self.audio && self.eligible()
                    {
                        self.response.wait();
                    }
                    if self.audio_pending && self.visual.is_none() {
                        self.revoke();
                        connection.dispatch(ctx, Outbound::Respond).await?;
                        self.audio_pending = false;
                        self.awaiting_turn = true;
                    }
                }
                Event::SpeechStarted | Event::Interrupted
                    if (matches!(event, Event::Interrupted)
                        && matches!(destination, Destination::Brain(_)))
                        || self
                            .standalone_echo
                            .as_ref()
                            .is_none_or(PlaybackEcho::allows_activity) =>
                {
                    if let Destination::Speech(events) = destination {
                        if !self.speaking {
                            self.speaking = true;
                            events.emit(SpeechEvent::BargeIn).await?;
                        }
                        if let Some(echo) = &self.standalone_echo {
                            echo.interrupted();
                        }
                    } else if let Destination::Brain(events) = destination
                        // Explicit interruptions can follow one another before
                        // turnComplete. A VAD onset is only a hint during output.
                        && (matches!(event, Event::Interrupted)
                            || (!self.interrupted && (self.has_interruptible_output() || connection.after_screen.is_some())))
                    {
                        self.revoke();
                        if let Some(echo) = &self.standalone_echo {
                            echo.interrupted();
                        }
                        self.speaking = false;
                        self.awaiting_turn =
                            matches!(event, Event::Interrupted) && !self.task_finished;
                        // A server interruption acknowledges the old response itself.
                        if matches!(event, Event::Interrupted) {
                            self.response.retire(false);
                        }
                        self.interrupt_output(events, connection).await?;
                        invalidated = true;
                    }
                }
                Event::SpeechStarted | Event::Interrupted => {}
                Event::Transcript(text) => {
                    self.revoke();
                    match destination {
                        Destination::Brain(_) => {
                            if !self.task_finished {
                                StagedTurn::append_delta(&mut self.transcript, &text)?;
                                self.awaiting_turn = true;
                            }
                        }
                        Destination::Speech(events)
                            if self
                                .standalone_echo
                                .as_ref()
                                .is_none_or(PlaybackEcho::allows_activity) =>
                        {
                            if !self.speaking && !text.trim().is_empty() {
                                self.speaking = true;
                                events.emit(SpeechEvent::BargeIn).await?;
                            }
                            if self.speaking && !text.is_empty() {
                                self.transcript.push_str(&text);
                                events
                                    .emit(SpeechEvent::Partial(self.transcript.clone()))
                                    .await?;
                            }
                        }
                        _ => {}
                    }
                }
                Event::Transcribed(text) => {
                    if let Destination::Speech(events) = destination {
                        self.transcript = text;
                        if !self.speaking {
                            self.speaking = true;
                            events.emit(SpeechEvent::SpeechStarted).await?;
                        }
                        self.finish_utterance(events).await?;
                        self.audio_pending = false;
                        self.awaiting_turn = false;
                        self.response.disarm();
                    } else if !text.is_empty()
                        && self.interrupted
                        && self.owner.is_some()
                        && let Destination::Brain(events) = destination
                    {
                        self.active = None;
                        events.emit(BrainEvent::InputTranscript(text)).await?;
                    } else if !text.is_empty() && self.eligible() {
                        StagedTurn::append_delta(&mut self.transcript, &text)?;
                        self.response.wait();
                    }
                }
                Event::Audio { pcm, item } => {
                    if !self.capabilities.audio_output
                        || self.task_finished
                        || awaiting_prompt_send
                        || !self.eligible()
                    {
                        continue;
                    }
                    self.response.advance();
                    if self.capabilities.supports_playback_ack && self.active_response.is_some() {
                        self.playback.engine_turn.clone_from(&self.active_response);
                    }
                    self.playback.audio(item, pcm.len());
                    self.revoke();
                    self.interrupted = false;
                    self.awaiting_turn = true;
                    if let Some(echo) = &self.standalone_echo {
                        echo.speaker(&pcm);
                    }
                    match destination {
                        Destination::Brain(events) => {
                            self.speaking = true;
                            events.emit(BrainEvent::Audio(pcm)).await?;
                        }
                        Destination::Speech(events) => {
                            self.finish_utterance(events).await?;
                            events.emit(SpeechEvent::Audio(pcm)).await?;
                        }
                    }
                }
                Event::Text(text) => {
                    if self.task_finished
                        || awaiting_prompt_send
                        || (self.answer.is_empty() && text.trim().is_empty())
                    {
                        continue;
                    }
                    if let Destination::Brain(events) = destination
                        && self.eligible()
                    {
                        self.response.advance();
                        self.revoke();
                        self.interrupted = false;
                        self.awaiting_turn = true;
                        self.speaking = true;
                        StagedTurn::append_delta(&mut self.answer, &text)?;
                        events.emit(BrainEvent::TextDelta(text)).await?;
                    }
                }
                Event::Calls(calls) => {
                    if self
                        .snapshot()
                        .is_some_and(|state| state.deadline.is_none())
                    {
                        // There is no Turn to own the call, even on a warm socket.
                        return Ok(None);
                    }
                    if let Destination::Brain(events) = destination
                        && !self.interrupted
                        && self.eligible()
                    {
                        self.revoke();
                        self.awaiting_turn = true;
                        self.tool_calls(ctx, events, connection, calls).await?;
                    }
                }
                Event::Withdraw(ids) => {
                    if let Destination::Brain(events) = destination {
                        for wire_id in ids {
                            let id = self
                                .pending
                                .iter()
                                .find(|(_, (_, key))| key.call_id == wire_id)
                                .map_or(wire_id, |(local, _)| local.clone());
                            if self.visual.as_ref().is_some_and(|w| w.command_id == id) {
                                self.visual = None;
                                connection.after_screen = None;
                            }
                            let queued = self.deferred_tools.len();
                            self.deferred_tools.retain(|(cid, _)| cid != &id);
                            let pending = self.pending.remove(&id);
                            if pending.is_some() || self.deferred_tools.len() != queued {
                                self.turn_withdrawn = true;
                                self.staged.abort();
                            }
                            if let Some((_, key)) = pending {
                                let authority = key.turn;
                                self.batches.settle(&id, None)?;
                                invalidated |= authority.turn_id == self.turns_ended + 1;
                                events
                                    .emit(BrainEvent::ToolWithdrawn {
                                        command_id: id,
                                        turn_id: authority.turn_id,
                                    })
                                    .await?;
                            }
                        }
                        if self.done_while_pending && self.pending.is_empty() {
                            self.finish_turn(ctx, events, BrainEvent::UtteranceComplete)
                                .await?;
                        }
                    }
                }
                Event::Done { id, usage, status } => {
                    if !self.retire(
                        connection,
                        id,
                        &usage,
                        matches!(status, Completion::Cancelled),
                    ) {
                        continue;
                    }
                    self.response.retire(false);
                    if self.task_finished {
                        self.awaiting_turn = false;
                        self.speaking = false;
                        self.interrupted = false;
                        self.audio_pending = false;
                        self.done_while_pending = false;
                        continue;
                    }
                    if awaiting_prompt_send {
                        self.speaking = false;
                        self.interrupted = false;
                        self.audio_pending = false;
                        continue;
                    }
                    self.revoke();
                    if let Destination::Speech(events) = destination {
                        self.awaiting_turn = false;
                        self.finish_utterance(events).await?;
                        continue;
                    }
                    let Destination::Brain(events) = destination else {
                        unreachable!()
                    };
                    if let Completion::Tools(calls) = status {
                        // The response carrying a call may end before or after its
                        // result. Never finish the follow-up on this terminal.
                        self.awaiting_turn = true;
                        if !calls.is_empty() {
                            self.tool_calls(ctx, events, connection, calls).await?;
                        }
                        continue;
                    }
                    self.speaking = false;
                    // Gemini Live can end the tool request before receiving its result.
                    if matches!(status, Completion::Completed)
                        && (!self.pending.is_empty() || self.visual.is_some())
                        && can_answer
                    {
                        self.awaiting_turn = true;
                        self.audio_pending = false;
                        self.done_while_pending = true;
                        continue;
                    }
                    self.awaiting_turn = false;
                    if std::mem::take(&mut self.interrupted) {
                        continue;
                    }
                    if matches!(status, Completion::Failed) {
                        return Err(ModelError::Protocol(
                            "Realtime response did not complete".into(),
                        ));
                    }
                    self.audio_pending = false;
                    if matches!(status, Completion::Cancelled) {
                        self.interrupt_output(events, connection).await?;
                        self.interrupted = false;
                        invalidated = true;
                    } else {
                        self.finish_turn(ctx, events, BrainEvent::UtteranceComplete)
                            .await?;
                    }
                }
            }
        }
        if invalidated {
            connection.after_screen = None;
            self.revoke();
            self.invalidate();
            // Barge-in keeps this socket. Erase a visible cue without crediting
            // the retired observation to the next turn.
            self.restore_clean();
        }
        Ok(Some(invalidated))
    }
    fn invalidate(&mut self) {
        self.visual = None;
        self.pacer.cancel();
        self.capture.cancel();
        self.baseline = None;
        self.delivery.cancel();
        self.pointing.clear();
        self.latest = None;
        self.scene = tools::Scene::default();
    }

    async fn interrupt_output<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        events: &Events<BrainEvent>,
        connection: &mut Connection<S>,
    ) -> Result<(), ModelError> {
        // Sample before Owner flushes playback. Retire locally before any
        // cancellation or playback write can block on the socket.
        let report = self
            .playback_report(true)
            .map(|msg| connection.wire.encode(msg));
        let cancelled = self.active_response.take();
        if let Some(id) = &cancelled {
            Self::remember_id(&mut self.pending_interrupted, id.clone());
        }
        connection.after_screen = None;
        connection.wire.interrupted();
        let cancellation = self.capabilities.cancellation;
        self.interrupt(events, async {
            if cancellation
                && let Some(id) = cancelled
                && let Some(cancel) = connection.wire.cancel(&id)
            {
                connection.write(cancel).await?;
            }
            if let Some(report) = report {
                for frame in report.now {
                    connection.write(frame).await?;
                }
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn interrupt(
        &mut self,
        events: &Events<BrainEvent>,
        upstream: impl Future<Output = Result<(), ModelError>>,
    ) -> Result<(), ModelError> {
        if let Some(binding) = self.active.clone() {
            let mut empty = None;
            let pending = self
                .visual
                .as_mut()
                .map_or(&mut empty, |wait| &mut wait.pending);
            binding.retire(&mut self.active, pending);
        }
        self.invalidate();
        self.playback = Playback::default();
        self.response.retire(true);
        self.interrupted = true;
        self.continue_after_rotation = false;
        self.turn_withdrawn = false;
        self.staged.abort();
        self.transcript.clear();
        self.answer.clear();
        self.pending.clear();
        self.batches = ToolBatches::default();
        self.deferred_tools.clear();

        self.turns_ended += 1;
        if self.task_finished {
            self.malformed_calls = 0;
        }
        events.emit(BrainEvent::Interrupted).await?;
        // The producer runs in the output stream. Yield so Owner can consume
        // the interruption even if the following provider write never flushes.
        tokio::task::yield_now().await;
        upstream.await
    }

    async fn tool_calls<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ctx: &Ctx,
        events: &Events<BrainEvent>,
        connection: &mut Connection<S>,
        calls: Vec<ToolCall>,
    ) -> Result<(), ModelError> {
        if !self.eligible() || self.interrupted {
            return Ok(());
        }
        if !self.capabilities.tools || calls.iter().any(|c| !connection.wire.allows_tool(&c.name)) {
            return Err(ModelError::Protocol(
                "Structured tools unavailable for this session".into(),
            ));
        }
        if self.task_finished {
            return Ok(());
        }
        if calls
            .iter()
            .any(|c| c.name == crate::models::FINISH_TOOL_NAME)
        {
            let standalone = ctx.task_kind == TaskKind::Run
                && calls.len() == 1
                && self.pending.is_empty()
                && self.visual.is_none()
                && self.deferred_tools.is_empty();
            let call = calls.into_iter().next().ok_or_else(invalid_response)?;
            if !standalone || call.id.trim().is_empty() {
                return Err(invalid_response());
            }
            let finish = tools::finish(call.args?, standalone)?;
            connection.after_screen = None;
            self.response.retire(false);
            self.active_response = None;
            self.invalidate();
            return self
                .finish_turn(ctx, events, BrainEvent::TaskFinish(finish))
                .await;
        }
        // A realtime call may be repeated in the terminal response. Gemini
        // addresses independent batches and may reuse a completed id.
        let mut ids = HashSet::new();
        let standalone = calls.len() == 1 && self.pending.is_empty();
        let mut batch = Vec::with_capacity(calls.len());
        for ToolCall { id, name, args } in calls {
            if id.trim().is_empty() || name.trim().is_empty() {
                return Err(ModelError::Protocol(
                    "Live tool call requires a nonempty string id and name".into(),
                ));
            }
            let repeated = self.seen_calls.iter().any(|key| {
                key.connection_id == self.exchange().connection_id
                    && key.turn.turn_id == self.turns_ended + 1
                    && key.call_id == id
            });
            if repeated
                && (self.audio_policy != AudioPolicy::Continuous
                    || self
                        .rotation
                        .is_some_and(|r| r.reason == EpochRotationReason::ServerGoAway)
                    || self.capabilities.combined_av_frames
                    || self.capabilities.no_response_create)
            {
                continue;
            }
            if self.pending.values().any(|(_, key)| key.call_id == id) || !ids.insert(id.clone()) {
                return Err(ModelError::Protocol("Duplicate Live tool call id".into()));
            }
            let tool = if name == "observe" { "inspect" } else { &name };
            let update = if (tool == "hold" && !standalone)
                || !history::tool_allowed(tool, ctx.task_kind, self.blocks, self.still)
            {
                Err(ModelError::Protocol(
                    "The current execution mode or profile does not permit this tool".into(),
                )
                .into())
            } else {
                args.map_err(tools::ToolError::from)
                    .and_then(|args| tools::checked(self.motor, tool, args))
            };
            batch.push((id, name, update));
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.response.disarm();
        // Validate every sibling before reserving ids or advancing the scene.
        if batch.iter().any(|(_, _, update)| update.is_err()) {
            let fresh = if let Some(owner) = &self.owner {
                owner.reset_for_correction(ctx).await?;
                false
            } else {
                Recovery::schema(&mut self.malformed_calls)?
            };
            let items = batch
                .iter()
                .map(|(id, name, update)| Answer {
                    id,
                    name,
                    output: tools::correction(update, fresh),
                    correction: true,
                })
                .collect();
            connection
                .dispatch(
                    ctx,
                    Outbound::Answers {
                        items,
                        complete: true,
                    },
                )
                .await?;
            if connection.after_screen.is_none() {
                self.response.wait();
            }
            self.usage.record_retry();
            return Ok(());
        }

        // Do not let a queued motion overtake the owner's transition to a
        // review or action. Its explicit clean replacement is still eligible.
        self.retire_pointing();
        self.malformed_calls = 0;
        let mut admitted = HashMap::new();
        for (id, name, update) in batch {
            if !self.eligible()
                || self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.origin.session_id != ctx.session_id)
            {
                break;
            }
            let authority = TurnAuthority {
                turn_id: self.turns_ended + 1,
                generation_id: self
                    .active
                    .as_ref()
                    .map_or(ctx.generation_id, |a| a.origin.generation_id),
                ..TurnAuthority::first(ctx)
            };
            let key = CallKey {
                connection_id: self.exchange().connection_id,
                turn: authority,
                call_id: id,
            };
            // A settled wire id may recur on a later connection or turn. Keep
            // its new local occurrence distinct from any delayed ToolResult.
            let id = if self.epoch.is_some()
                && (self.seen_calls.len() == 64
                    || self.seen_calls.iter().any(|old| old.call_id == key.call_id))
            {
                uuid::Uuid::new_v4().to_string()
            } else {
                key.call_id.clone()
            };
            Self::remember_id(&mut self.seen_calls, key.clone());
            self.pending.insert(id.clone(), (name, key));
            let update = update.map_err(|failure| failure.error)?;
            admitted.insert(id.clone(), update.clone());
            let mut event = self.scene.event(ctx, &mut self.seq, id, update);
            // Keep the validated response generation even without a new frame.
            // Owner can then Nack tools that cannot recover the scene.
            if let Some(binding) = &self.active
                && let BrainEvent::Update { envelope, .. } = &mut event
            {
                envelope.generation_id = binding.origin.generation_id;
            }
            events.emit(event).await?;
        }
        self.batches.admit(admitted);
        Ok(())
    }
    // A reply can start playing well before turnComplete. Commit the previous
    // utterance before playback so a genuine interruption starts a fresh one.
    async fn finish_utterance(&mut self, events: &Events<SpeechEvent>) -> Result<(), ModelError> {
        if self.speaking {
            if !self.transcript.is_empty() {
                events
                    .emit(SpeechEvent::Final(std::mem::take(&mut self.transcript)))
                    .await?;
            }
            self.speaking = false;
            events.emit(SpeechEvent::SpeechEnded).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod privacy_tests {
    use super::*;
    use crate::{
        context::{SessionContext, test_stamp},
        desktop::ProtectionState,
        models::{
            CapabilityRole,
            exchange::interactive::tests::{observation, snapshot},
        },
    };

    #[tokio::test]
    async fn privacy_revocation_cancels_idle_socket_without_a_watch_refresh() {
        use crate::models::{
            exchange::interactive::tests::{accept_session, ctx, write},
            wire::realtime::OpenAiRealtime,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let profile = serde_json::from_value(json!({
            "adapter": "openai-realtime", "model": "live",
            "endpoint": format!("ws://{}", listener.local_addr().unwrap())
        }))
        .unwrap();
        let live = OpenAiRealtime::client(&profile, None, MotorMode::Direct, false).unwrap();
        let mut state = snapshot();
        let turn = state.response.origin.turn_id;
        let mut context = SessionContext::default();
        assert!(context.update_admission(
            test_stamp(state.surface.surface_id),
            ProtectionState::Ordinary,
            turn
        ));
        state.handover = Arc::new(context.handover(CapabilityRole::Brain, TaskKind::Run));
        let (_owner, mut events) = ExchangeContext::open(
            state,
            || None,
            || Brain::open(&live, ctx(), futures::stream::pending().boxed()),
        );
        let setup = async {
            let (mut peer, session) = accept_session(&listener).await;
            write(
                &mut peer,
                json!({"type":"session.updated", "session":session}),
            )
            .await;
            peer
        };
        let (epoch, mut peer) = tokio::join!(events.next(), setup);
        assert!(matches!(epoch, Some(Ok(BrainEvent::EpochStarted { .. }))));
        let pending = tokio::spawn(async move { events.next().await });
        tokio::task::yield_now().await;
        context.revoke_privacy(turn);
        let result = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Some(Err(ModelError::Cancelled))));
        assert!(!matches!(peer.next().await, Some(Ok(_))));
    }

    #[tokio::test]
    async fn privacy_revocation_drops_encodes_baselines_and_pending_clean_replacements() {
        for encoded in [false, true] {
            let mut state = snapshot();
            let exchange = state.response.exchange;
            let turn = state.response.origin.turn_id;
            let mut context = SessionContext::default();
            let mut stamp = test_stamp(state.surface.surface_id);
            assert!(context.update_admission(stamp, ProtectionState::Ordinary, turn));
            let source = ObservationRef {
                surface_id: stamp.binding.surface_id,
                observation_id: 10.try_into().unwrap(),
            };
            context.observe_screen(source, 7, None, true);
            state.handover = Arc::new(context.handover(CapabilityRole::Brain, TaskKind::Run));
            let (tx, owner) =
                ExchangeContext::open(state.clone(), || None, ExchangeContext::current);
            let mut session = Session {
                owner,
                active: Some(state.response.clone()),
                surface: Some(state.surface),
                capabilities: InteractiveCapabilities {
                    vision: true,
                    ..Default::default()
                },
                folded: context.conversation.clone(),
                replacement: Some(Arc::new(state.handover.snapshot.clone())),
                ..Default::default()
            };
            // A queued pre-admission frame must not even enter digest reuse.
            session.queue_frame(observation(9, 1), 7);
            session.queue_frame(observation(11, 1), 7);
            assert!(session.latest.is_none());
            session.queue_frame(observation(10, 2), 7);
            session.admit_latest(None);
            session.delivery.encode(false).await;
            let frame = session.delivery.take_ready(false).unwrap();
            let View::Screen { screen, jpeg, .. } = frame.view.unwrap() else {
                panic!()
            };
            let weak = Arc::downgrade(&jpeg);
            session.baseline = Some(Baseline {
                screen: *screen,
                delivery: FrameDelivery::inference(
                    exchange,
                    frame.offered,
                    source.surface_id,
                    10,
                    FrameView::Clean,
                )
                .unwrap(),
                jpeg: jpeg.clone(),
                pointable: true,
            });
            session.marked_source = Some(Replacement {
                id: 10,
                revision: 7,
                exchange,
                jpeg,
            });
            for id in [11u64, 12] {
                context.observe_screen(
                    ObservationRef {
                        observation_id: id.try_into().unwrap(),
                        ..source
                    },
                    7,
                    None,
                    true,
                );
            }
            session.queue_frame(observation(11, 3), 7);
            session.admit_latest(None);
            assert!(session.delivery.encoding());
            if encoded {
                session.delivery.encode(false).await;
                assert!(session.delivery.ready(false));
            }
            session.queue_frame(observation(12, 4), 7);
            assert!(session.latest.is_some());

            stamp.protection_revision += 1;
            context.update_admission(
                stamp,
                ProtectionState::Protected {
                    sampled_mono_us: 10,
                },
                turn,
            );
            stamp.protection_revision += 1;
            assert!(context.update_admission(stamp, ProtectionState::Ordinary, turn + 1));
            tx.send_modify(|owner| {
                owner.handover = Arc::new(context.handover(CapabilityRole::Brain, TaskKind::Run));
                owner.response.origin.turn_id += 1;
            });
            session.restore_clean();
            assert!(weak.upgrade().is_none());
            assert!(session.baseline.is_none() && session.marked_source.is_none());
            assert!(session.latest.is_none() && session.delivery.idle());
            assert!(session.replacement.is_none() && !session.eligible());
        }
    }
}
