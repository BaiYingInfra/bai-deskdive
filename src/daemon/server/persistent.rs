//! Authenticated long-lived streams use the same Owner as short-lived IPC.
use super::DaemonServer;
use crate::{
    daemon::ipc::IPC_CLIENT_TIMEOUT,
    desktop::{CheckResult, DesktopBackend, EntryState, Rect, TextEntryEvidence},
    models::FrameView,
    overlay::FrameTapState,
    surface::{
        CapturePriority, ConnectionScope, FramePacer, LocalConnection,
        frame::{FrameFormat, FrameMetadata, FrameSequence, LocalFrame},
        local::{ControllerRequest, ControllerSignal, TapStream, read_message, write_message},
        tap::{FrameTap, TapEvidence, keeps_indicator_visible},
    },
};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    time::{Instant, timeout},
};

impl DaemonServer {
    pub(crate) fn tap_enabled(&self) -> bool {
        self.0.frame_tap.enabled && self.0.desktop.is_some()
    }

    pub(super) async fn wait_for_tap_handoff(&self) -> bool {
        let mut active = self.control().active_tap.clone();
        if active.wait_for(Option::is_none).await.is_err() {
            return false;
        }
        // A timeout or revocation can disconnect the tap before capture exits.
        if let Some(desktop) = &self.0.desktop {
            desktop.wait_passive_captures_idle().await;
        }
        true
    }

    pub(crate) async fn persistent(
        self,
        scope: ConnectionScope,
        mut stream: impl AsyncRead + AsyncWrite + Unpin + Send,
    ) -> io::Result<()> {
        let connection = self
            .control()
            .connect_local(scope)
            .await
            .map_err(io::Error::other)?;
        let id = connection.binding().connection_id;
        let result = match scope {
            ConnectionScope::Controller => {
                // The registration returned here scopes subsequent ordinary IPC requests.
                let result = self.controller(&connection, &mut stream).await;
                if result.is_err() && connection.accepts(connection.binding()) {
                    let _ = connection.retire_controller(self.host()).await;
                }
                result
            }
            ConnectionScope::FrameTap => {
                let handoff = self.control().handoff_isolation();
                let result = self.share(connection.clone(), stream, handoff).await;
                connection.revoke();
                let _ = self.0.overlay.set_frame_tap(FrameTapState::Revoked).await;
                result
            }
            ConnectionScope::Adapter => unreachable!(),
        };
        self.control().disconnect_local(id).await;
        result
    }

    async fn controller(
        &self,
        connection: &LocalConnection,
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ) -> io::Result<()> {
        write_message(stream, connection.binding()).await?;
        // Before opt-in this is the original liveness-only controller. EOF
        // means unexpected loss, and it never participates in image handoff.
        let request = tokio::select! {
            biased;
            _ = connection.cancelled() => return Ok(()),
            request = read_message(stream) => request?,
        };
        if !matches!(request, ControllerRequest::Subscribe { nonce } if nonce == self.instance().nonce)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }

        // Subscribe before acknowledging negotiation. This read guard covers
        // the extra hop between a completed IPC reply and the last stdout byte.
        let _delivery = self.control().image_responses.read().await;
        let mut handoff = self.control().handoff_isolation();
        if *handoff.borrow_and_update() || !connection.accepts(connection.binding()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        write_message(stream, &ControllerSignal::Ready).await?;
        let (mut reader, mut writer) = tokio::io::split(stream);
        // Preserve a partially read Closed frame if revocation races EOF.
        let mut next = std::pin::pin!(read_message::<ControllerRequest>(&mut reader));
        tokio::select! {
            biased;
            _ = handoff.changed() => {}
            _ = connection.cancelled() => {}
            message = &mut next => return match message? {
                ControllerRequest::Closed => Ok(()),
                _ => Err(io::ErrorKind::InvalidData.into()),
            },
        }
        let ack = timeout(IPC_CLIENT_TIMEOUT, async {
            write_message(&mut writer, &ControllerSignal::Revoke).await?;
            match next.await? {
                ControllerRequest::Retired | ControllerRequest::Closed => Ok(()),
                _ => Err(io::ErrorKind::InvalidData.into()),
            }
        })
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
        if ack.is_err() && *handoff.borrow() {
            let _ = self.control().set_handoff_ready(false).await;
        }
        ack
    }

    async fn tap_evidence(
        &self,
        desktop: &dyn DesktopBackend,
        source: Rect,
        handoff: &watch::Receiver<bool>,
    ) -> io::Result<TapEvidence> {
        let overlay = &self.0.overlay;
        if *handoff.borrow() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if !matches!(
            timeout(
                crate::subprocess::STATELESS_TIMEOUT,
                desktop.text_entry_evidence()
            )
            .await,
            Ok(Ok(TextEntryEvidence::Clear))
        ) || !desktop.capabilities().capture_exclusion
            || !overlay.is_visible_surface()
            || !overlay
                .hud_diagnostics()
                .is_some_and(keeps_indicator_visible)
            || overlay.active_trusted().is_some()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let coverage = desktop.check_app_exclusion(source, &self.0.privacy.excluded_apps);
        if coverage != CheckResult::Matched || handoff.has_changed().unwrap_or(true) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(TapEvidence::check(
            source,
            CheckResult::Matched,
            EntryState::Clear,
            &self.0.privacy,
            |_, _| coverage,
        ))
    }

    async fn share(
        &self,
        connection: LocalConnection,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send,
        mut handoff: watch::Receiver<bool>,
    ) -> io::Result<()> {
        if *handoff.borrow_and_update() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let desktop = self
            .0
            .desktop
            .as_deref()
            .ok_or(io::ErrorKind::NotConnected)?;
        let overlay = &self.0.overlay;
        let binding = connection.binding();
        let tap = Arc::new(Mutex::new(FrameTap::new(Default::default())));
        let mut stream = TapStream::new(connection.clone(), stream, tap.clone())?;
        // Never reuse this connection across a handoff, even if Resume races a wakeup.
        let mut changed = handoff.clone();
        let mut stopped = std::pin::pin!(async {
            tokio::select! {
                biased;
                _ = changed.changed() => {}
                _ = connection.cancelled() => {}
            }
            connection.revoke();
            tap.lock().unwrap().revoke();
        });
        let mut pacer = FramePacer::new(self.0.frame_tap.max_fps);
        let mut request = self.0.capture.clone();
        request.max_size = Some((1920, 1080));
        let mut sequence = 0;
        loop {
            pacer.request(CapturePriority::FrameTap);
            tokio::select! {
                biased;
                _ = &mut stopped => return Ok(()),
                _ = tokio::time::sleep_until(pacer.due_at(Instant::now()).unwrap()) => {}
            }
            FramePacer::next_capture(std::slice::from_mut(&mut pacer), Instant::now());
            let mut hide_requested = false;
            let capture = async {
                hide_requested = true;
                overlay.hide_for_capture().await.map_err(io::Error::other)?;
                if handoff.has_changed().unwrap_or(true)
                    || !overlay
                        .hud_diagnostics()
                        .is_some_and(keeps_indicator_visible)
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                desktop
                    .observe_passive(request.clone())
                    .await
                    .map_err(io::Error::other)
            };
            // Revoke immediately even during restoration, then finish the same restore.
            let mut restore = std::pin::pin!(async { overlay.restore_after_capture().await });
            let frame = tokio::select! {
                biased;
                _ = &mut stopped => {
                    if hide_requested {
                        let _ = restore.await;
                    }
                    return Ok(());
                }
                result = async {
                    let sample = timeout(Duration::from_secs(1), capture).await;
                    (&mut restore).await.map_err(io::Error::other)?;
                    sample?
                } => result?,
            };
            if frame.observation_id != 0
                || !connection.accepts(binding)
                || desktop.binding().reference != binding.surface
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let send = async {
                let bounds = frame.bounds;
                let evidence = self.tap_evidence(desktop, bounds, &handoff).await?;
                if sequence == 0 {
                    {
                        let mut tap = tap.lock().unwrap();
                        tap.enable();
                        tap.subscribe(binding.clone(), evidence)
                            .map_err(io::Error::other)?;
                    }
                    overlay.bind_frame_tap(connection.clone());
                    overlay
                        .set_frame_tap(FrameTapState::Sharing)
                        .await
                        .map_err(io::Error::other)?;
                    self.control()
                        .tap_sharing(binding.connection_id)
                        .await
                        .map_err(io::Error::other)?;
                }
                sequence += 1;
                let number = FrameSequence {
                    stream_generation: binding.connection_id,
                    sequence,
                };
                let (width, height) = frame.frame.dimensions();
                let metadata = FrameMetadata {
                    binding: binding.surface,
                    frame: number,
                    bounds,
                    width,
                    height,
                    layout_revision: 1,
                    source_revision: sequence,
                    repeat_base: None,
                };
                let pixels = metadata.pixels().map_err(io::Error::other)?;
                let payload = tokio::task::spawn_blocking(move || {
                    // Pack directly into the shared RGB3 slice, even when
                    // another recipient still owns the original RGBA raster.
                    let (rgba, _) = frame.frame.as_raw().as_chunks::<4>();
                    rgba[..pixels]
                        .iter()
                        .flat_map(|&[r, g, b, _]| [r, g, b])
                        .collect::<Arc<[u8]>>()
                })
                .await?;
                let frame = LocalFrame {
                    format: FrameFormat::Rgb3,
                    payload,
                    metadata,
                };
                let evidence = self.tap_evidence(desktop, bounds, &handoff).await?;
                tap.lock()
                    .unwrap()
                    .enqueue(frame, FrameView::Clean, evidence)
                    .map_err(io::Error::other)?;
                let evidence = self.tap_evidence(desktop, bounds, &handoff).await?;
                let mut delivery = std::pin::pin!(stream.deliver(evidence));
                loop {
                    tokio::select! {
                        biased;
                        result = &mut delivery => break result,
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {
                            self.tap_evidence(desktop, bounds, &handoff).await?;
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                _ = &mut stopped => return Ok(()),
                result = send => {
                    if let Some(ack) = result? { pacer.feedback(ack); }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::AppConfig,
        control::start_control,
        desktop::FakeDesktop,
        models::routing::build_models,
        overlay::{
            CaptureStrategy, FakeOverlay, Overlay, OverlayError, OverlayEvent, PresentationSlot,
            Scene,
        },
        telemetry::JsonlLedger,
    };
    use futures::{future::BoxFuture, stream::BoxStream};
    use tokio::io::{AsyncReadExt, duplex};

    #[derive(Default)]
    struct Hud(FakeOverlay);

    impl Overlay for Hud {
        fn presentation_slot(&self) -> &PresentationSlot {
            self.0.presentation_slot()
        }
        fn is_visible_surface(&self) -> bool {
            self.0.is_visible_surface()
        }
        fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
            Some((1., CaptureStrategy::Native))
        }
        fn set_frame_tap(&self, _: FrameTapState) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }
        fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.0.present(scene)
        }
        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            self.0.events()
        }
        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.0.hide_for_capture()
        }
        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.0.restore_after_capture()
        }
    }

    #[tokio::test]
    async fn handoff_revokes_a_stalled_tap_and_refuses_new_frames() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = AppConfig::default();
        app.frame_tap.enabled = true;
        let desktop = Arc::new(FakeDesktop::new());
        let hud = Arc::new(Hud::default());
        let control = start_control(
            (&app).into(),
            desktop.clone(),
            hud.clone(),
            None,
            build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let server = DaemonServer::new_with_options(
            control,
            hud.clone(),
            dir.path().join("config.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
            None,
            None,
            None,
            Some(desktop.clone()),
        )
        .unwrap();
        let (isolate, handoff) = watch::channel(false);
        let connection = server
            .control()
            .connect_local(ConnectionScope::FrameTap)
            .await
            .unwrap();
        let (stream, mut peer) = duplex(1);
        let mut sharing = std::pin::pin!(server.share(connection.clone(), stream, handoff.clone()));
        // Leave a write pending with no receiver capacity or acknowledgement.
        tokio::select! {
            result = &mut sharing => panic!("premature disconnect: {result:?}"),
            byte = timeout(Duration::from_secs(3), peer.read_u8()) => { byte.unwrap().unwrap(); }
        }
        isolate.send_replace(true);
        timeout(Duration::from_millis(500), &mut sharing)
            .await
            .unwrap()
            .unwrap();
        assert!(!connection.accepts(connection.binding()));
        assert!(!hud.0.is_hidden());
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        let source = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let denied = server
            .tap_evidence(desktop.as_ref(), source, &isolate.subscribe())
            .await;
        assert_eq!(
            denied.err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        server
            .control()
            .disconnect_local(connection.binding().connection_id)
            .await;

        let connection = server
            .control()
            .connect_local(ConnectionScope::FrameTap)
            .await
            .unwrap();
        let (stream, mut peer) = duplex(1);
        let err = server.share(connection, stream, handoff).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        server.control().stop().await.unwrap();
    }
}
