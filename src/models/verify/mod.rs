//! Verification only submits visual evidence when the selected policy requires it.

use std::sync::Arc;

use futures::future::BoxFuture;

use super::{
    Check, Ctx, Decider, ModelError, OsPredicate, ProfileConfig, Verdict, Verify, decider,
    motor::cancellable,
};
use crate::{
    desktop::Rect,
    frame::{FrameGate, RoiComparison},
};

mod visual;
pub(super) use visual::Visual;

/// Evaluate explicit predicates locally before requesting visual evidence.
pub fn build(
    profile: &ProfileConfig,
    api_key: Option<&str>,
) -> Result<Arc<dyn Verify>, ModelError> {
    policy(profile, api_key, None)
}

/// Override the action's target region in virtual desktop pixels.
/// A typed predicate still takes precedence over pixel changes.
pub fn build_with_roi(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    roi: Rect,
) -> Result<Arc<dyn Verify>, ModelError> {
    policy(profile, api_key, Some(roi))
}

pub(super) fn policy(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    roi: Option<Rect>,
) -> Result<Arc<dyn Verify>, ModelError> {
    match profile.adapter.as_str() {
        "os" => Ok(Arc::new(Os(roi))),
        _ => Ok(Arc::new(Visual {
            decider: decider::bind(profile, api_key, Default::default())?,
            os_first: profile.adapter == "os_then_vlx",
            roi,
        })),
    }
}

/// Prefer local predicates and region evidence before consulting the supplied decider.
pub fn build_with_decider(decider: Arc<dyn Decider>, roi: Option<Rect>) -> Arc<dyn Verify> {
    Arc::new(Visual {
        decider,
        os_first: true,
        roi,
    })
}

pub(crate) struct Os(pub Option<Rect>);

impl Verify for Os {
    fn local_receipts(&self) -> bool {
        self.0.is_none()
    }

    fn assess(&self, ctx: Ctx, check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        let roi = self.0;
        Box::pin(async move { cancellable(&ctx, async { Ok(evaluate(&check, roi)) }).await })
    }
}

fn verdict(matches: bool, yes: &str, no: &str) -> Verdict {
    if matches {
        Verdict::Confirmed { reason: yes.into() }
    } else {
        Verdict::Contradicted { reason: no.into() }
    }
}

fn unknown() -> Verdict {
    Verdict::Uncertain {
        reason: "Insufficient local evidence".into(),
    }
}

// An automatic target region is a hint. Only a requested predicate
// (including an explicit region-change test) can settle the local check.
enum ActionOutcome {
    Predicate(Verdict),
    AppliedUnverified(RoiComparison),
}

impl ActionOutcome {
    fn verdict(self) -> Verdict {
        match self {
            Self::Predicate(verdict) => verdict,
            Self::AppliedUnverified(change) => Verdict::Uncertain {
                reason: receipt_reason(change),
            },
        }
    }
}

pub(crate) fn receipt_reason(change: RoiComparison) -> String {
    match change {
        RoiComparison::MeaningfulChange => {
            "Target pixels changed. The requested effect is unverified"
        }
        RoiComparison::Inconclusive => "Insufficient local evidence",
        _ => "No clear target change. The effect may be outside the region",
    }
    .into()
}

pub(super) fn evaluate(check: &Check, roi: Option<Rect>) -> Verdict {
    outcome(check, roi).verdict()
}

/// A visible change at an inferred target is ambiguous. Never upgrade it
/// using a second comparison of the same pixels.
pub(super) fn local_verdict(check: &Check, roi: Option<Rect>) -> Option<Verdict> {
    match outcome(check, roi) {
        ActionOutcome::Predicate(Verdict::Uncertain { .. }) => None,
        ActionOutcome::Predicate(verdict) => Some(verdict),
        result @ ActionOutcome::AppliedUnverified(RoiComparison::MeaningfulChange) => {
            Some(result.verdict())
        }
        ActionOutcome::AppliedUnverified(_) => None,
    }
}

fn outcome(check: &Check, explicit: Option<Rect>) -> ActionOutcome {
    if let Some(predicate) = &check.predicate {
        return ActionOutcome::Predicate(evaluate_predicate(check, predicate));
    }
    let change = explicit
        .or(check.target_roi)
        .map_or(RoiComparison::Inconclusive, |roi| {
            FrameGate::default().compare_roi(&check.before, &check.after, roi)
        });
    if explicit.is_some() && change != RoiComparison::Inconclusive {
        ActionOutcome::Predicate(verdict(
            change == RoiComparison::MeaningfulChange,
            "Region changed",
            "Region did not change",
        ))
    } else {
        ActionOutcome::AppliedUnverified(change)
    }
}

fn evaluate_predicate(check: &Check, predicate: &OsPredicate) -> Verdict {
    match predicate {
        OsPredicate::WindowTitleContains(needle) => {
            let Some(window) = &check.after.active_window else {
                return unknown();
            };
            if window.title.is_empty() || needle.trim().is_empty() {
                return unknown();
            }
            verdict(
                window.title.to_lowercase().contains(&needle.to_lowercase()),
                "Window title matches",
                "Window title does not match",
            )
        }
        OsPredicate::FocusChanged => {
            let (Some(before), Some(after)) =
                (&check.before.active_window, &check.after.active_window)
            else {
                return unknown();
            };
            let window = (!before.id.trim().is_empty() && !after.id.trim().is_empty())
                .then(|| before.id != after.id);
            let app = before
                .app
                .as_ref()
                .zip(after.app.as_ref())
                .filter(|(a, b)| !a.trim().is_empty() && !b.trim().is_empty())
                .map(|(a, b)| a != b && !crate::desktop::matches_app(Default::default(), a, b));
            if window.is_none() && app.is_none() {
                return unknown();
            }
            verdict(
                window == Some(true) || app == Some(true),
                "Focus changed",
                "Focus did not change",
            )
        }
        OsPredicate::ClipboardMatches {
            expected_digest,
            actual_digest,
        } => verdict(
            expected_digest == actual_digest,
            "Clipboard matches",
            "Clipboard does not match",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_status_change_is_evidence_but_does_not_prove_the_expected_effect() {
        use crate::desktop::Observation;
        use image::{Rgba, RgbaImage};
        let before = Observation {
            observation_id: 1,
            captured_at: tokio::time::Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            },
            frame: Arc::new(RgbaImage::new(1280, 720)),
            monitors: vec![],
            active_window: None,
            pointer: None,
        };
        let mut after = before.clone();
        after.observation_id = 2;
        let roi = Rect {
            x: 90,
            y: 110,
            width: 160,
            height: 120,
        };
        for x in 1120..1250 {
            Arc::make_mut(&mut after.frame).put_pixel(x, 690, Rgba([255; 4]));
        }
        let check = Check {
            before,
            after,
            target_roi: Some(roi),
            expected_effect: "Build succeeded".into(),
            stop_condition: None,
            predicate: None,
        };
        assert!(matches!(evaluate(&check, None), Verdict::Uncertain { .. }));
        // Wider progress evidence remains independent of the verdict.
        assert_eq!(
            FrameGate::default().compare_roi(&check.before, &check.after, check.before.bounds),
            RoiComparison::MeaningfulChange
        );
        assert!(matches!(
            evaluate(&check, Some(roi)),
            Verdict::Contradicted { .. }
        ));
    }

    #[test]
    fn a_dot_can_confirm_an_explicit_change_test_but_not_an_action() {
        use crate::desktop::Observation;
        use image::{Rgba, RgbaImage};
        let roi = Rect {
            x: 10,
            y: 10,
            width: 160,
            height: 120,
        };
        let check_with = |blocks: &[(u32, u32, u32, u32)]| {
            let before = Observation {
                observation_id: 1,
                captured_at: tokio::time::Instant::now(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 200,
                },
                frame: Arc::new(RgbaImage::new(200, 200)),
                monitors: vec![],
                active_window: None,
                pointer: None,
            };
            let mut after = before.clone();
            after.observation_id = 2;
            for &(x, y, w, h) in blocks {
                for row in y..y + h {
                    for col in x..x + w {
                        Arc::make_mut(&mut after.frame).put_pixel(col, row, Rgba([255; 4]));
                    }
                }
            }
            Check {
                before,
                after,
                target_roi: Some(roi),
                expected_effect: "Status dot appears".into(),
                stop_condition: None,
                predicate: None,
            }
        };
        let dot = check_with(&[(50, 40, 4, 4)]);
        assert!(matches!(
            evaluate(&dot, Some(roi)),
            Verdict::Confirmed { .. }
        ));
        assert!(matches!(evaluate(&dot, None), Verdict::Uncertain { .. }));
        let caret = check_with(&[(50, 40, 2, 16)]);
        assert!(matches!(
            evaluate(&caret, Some(roi)),
            Verdict::Contradicted { .. }
        ));
        assert!(matches!(evaluate(&caret, None), Verdict::Uncertain { .. }));
    }
}
