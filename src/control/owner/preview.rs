//! Read-only speech preparation. Never publish speculative pixels as an observation.
use super::*;
use crate::desktop::{
    SemanticSnapshot,
    semantic::{self, SemanticCoordinator},
};
use xxhash_rust::xxh3::xxh3_64;

pub(super) struct Preview {
    frame_hash: u64,
    captured_at: Instant,
    tree: SemanticSnapshot,
}

pub(super) struct Reader {
    provider: Arc<SemanticCoordinator>,
    binding: SurfaceBinding,
    topology: u64,
}

impl Owner {
    pub(super) fn button_reader(&self) -> Option<Reader> {
        if !cfg!(target_os = "linux")
            || self.binding.kind != SurfaceKind::Native
            || self.config.task_kind != TaskKind::Run
            || self.protected_input
            || !self.config.privacy.is_default()
            || !self.desktop.capabilities().capture
            || !self.desktop.capabilities().input_injection
            || !self.authority.is_active()
        {
            return None;
        }
        Some(Reader {
            provider: self
                .preview_provider
                .get_or_init(|| semantic::platform(self.started).map(Arc::new))
                .clone()?,
            binding: self.binding,
            topology: self.topology,
        })
    }

    pub(super) fn speech_preview(&self) -> Option<oneshot::Receiver<Preview>> {
        if self.muted
            || self.status.state != Listening
            || self.job.is_some()
            || self.shell_selected()
        {
            return None;
        }
        let reader = self.button_reader()?;
        let desktop = self.desktop.clone();
        let request = self.config.capture.clone();
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let read = async {
                let (frame, tree) =
                    tokio::join!(desktop.observe_passive(request), reader.snapshot());
                let frame = frame.ok()?;
                let tree = tree?;
                (frame.active_window.as_ref()?.id == tree.window.id).then(|| Preview {
                    captured_at: frame.captured_at,
                    frame_hash: xxh3_64(frame.frame.as_raw()),
                    tree,
                })
            };
            tokio::select! {
                _=tx.closed()=>{},
                result=tokio::time::timeout(Duration::from_millis(400),read)=>{
                    let Ok(Some(p))=result else {return};
                    tracing::info!(target:"deskdive::control","speech_preview_ready");
                    let _=tx.send(p);
                }
            }
        });
        Some(rx)
    }
}

fn named_buttons<'a>(
    tree: &'a SemanticSnapshot,
    label: &'a str,
) -> impl Iterator<Item = &'a crate::desktop::semantic::SemanticNode> {
    tree.nodes.iter().filter(move |n| {
        matches!(n.role.as_str(), "push button" | "button")
            && n.name
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(label))
    })
}

fn unique_button(tree: &SemanticSnapshot, label: &str) -> Option<crate::desktop::Rect> {
    if tree.truncated {
        return None;
    }
    let mut buttons = named_buttons(tree, label);
    let node = buttons.next()?;
    if buttons.next().is_some() || !tree.unprotected_ids().contains(&node.id) {
        return None;
    }
    node.bounds
}

impl Reader {
    pub(super) async fn snapshot(&self) -> Option<SemanticSnapshot> {
        self.provider
            .semantic_only(
                false,
                self.binding,
                self.topology,
                &[],
                crate::host::observation::snapshot_limits(),
            )
            .await
            .ok()
            .flatten()
    }
    pub(super) async fn resolve(
        &self,
        label: &str,
        frame: &Observation,
        early: Option<Preview>,
        live: SemanticSnapshot,
    ) -> Result<Option<Update>, ControlError> {
        if named_buttons(&live, label).next().is_none() {
            return Ok(None);
        }
        self.confirm_button(label, frame, early, live)
            .await
            .map(Some)
            .ok_or_else(|| {
                ControlError::InvalidRequest("Button is ambiguous, protected or changed".into())
            })
    }

    async fn confirm_button(
        &self,
        label: &str,
        frame: &Observation,
        early: Option<Preview>,
        live: SemanticSnapshot,
    ) -> Option<Update> {
        let window = frame.active_window.as_ref()?;
        if live.window.id != window.id || live.window.id.is_empty() {
            return None;
        }
        let bounds = unique_button(&live, label)?;
        crate::models::motor::center(bounds, window.bounds?).ok()?;
        let point = crate::models::motor::center(bounds, frame.bounds).ok()?;
        let other = match early {
            Some(p)
                if p.captured_at.elapsed() < Duration::from_secs(5)
                    && p.tree.window == live.window
                    && p.tree.topology_revision == live.topology_revision
                    && p.frame_hash == xxh3_64(frame.frame.as_raw()) =>
            {
                tracing::info!(target:"deskdive::control","speech_preview_reused");
                p.tree
            }
            _ => self.snapshot().await?,
        };
        if other.window != live.window || unique_button(&other, label) != Some(bounds) {
            return None;
        }
        tracing::info!(target:"deskdive::control","semantic_button_matched");
        Some(Update::Ready(Action::Click {
            target: Target::Point(point),
            button: crate::desktop::MouseButton::Left,
            count: 1,
        }))
    }
}

#[test]
fn prop_exact_button_requires_one_complete_visible_match() {
    use crate::desktop::{Rect, semantic::SemanticNode};
    let bounds = Rect {
        x: 1,
        y: 2,
        width: 30,
        height: 25,
    };
    for count in 0..=3 {
        for mask in 0..8 {
            let sample = SemanticSnapshot {
                binding: SurfaceBindingRef {
                    surface_id: 1,
                    binding_generation: 1,
                },
                sampled_mono_us: 1,
                topology_revision: 1,
                window: WindowIdentity {
                    id: "1".into(),
                    app: None,
                    process_id: None,
                    lifetime: None,
                },
                truncated: mask & 1 != 0,
                nodes: (1..=count)
                    .map(|id| SemanticNode {
                        id,
                        parent: None,
                        role: "push button".into(),
                        name: Some("查询".into()),
                        protected: mask & 2 != 0,
                        bounds: (mask & 4 == 0).then_some(bounds),
                    })
                    .collect(),
            };
            assert_eq!(
                unique_button(&sample, "查询"),
                (count == 1 && mask == 0).then_some(bounds)
            );
            assert!(unique_button(&sample, "查").is_none());
        }
    }
}
