//! Keep blocking AX calls off both the capture pool and the async executor.
use super::{CheckResult, DesktopError, protected::ProtectedEntryReason};
use crate::subprocess::{HelperKind, STATELESS_TIMEOUT};
use std::time::Duration;
use tokio::{
    sync::{Mutex, oneshot},
    time::{Instant, sleep, timeout_at},
};

// This is the escalation boundary for a supervised SemanticSnapshot / SemanticEntry
// helper if the Aqua permanent-hang test fails. No CF objects cross this boundary.
pub(crate) async fn native<T: Send + 'static>(
    slot: &'static Mutex<()>,
    kind: HelperKind,
    query: impl FnOnce() -> Result<T, DesktopError> + Send + 'static,
) -> Result<T, DesktopError> {
    let guard = slot
        .try_lock()
        .map_err(|_| DesktopError::Unavailable("AX worker busy".into()))?;
    let (reply, result) = oneshot::channel();
    std::thread::Builder::new()
        .name(format!("AX {kind:?}"))
        .spawn(move || {
            let sample = query();
            drop(guard);
            let _ = reply.send(sample);
        })
        .map_err(|e| DesktopError::Backend(e.to_string()))?;
    result
        .await
        .map_err(|_| DesktopError::Backend("AX worker stopped".into()))?
}

// A stale NSWorkspace sample may be overruled only by a timely positive
// match. A hung application retains this slot, never the capture pool.
async fn focus_sample<T: Send + 'static>(
    query: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    static FOCUS: Mutex<()> = Mutex::const_new(());
    let deadline = Instant::now() + Duration::from_millis(150);
    let task = native(&FOCUS, HelperKind::SemanticSnapshot, move || Ok(query()));
    let sample = timeout_at(deadline, task).await.ok()?.ok()??;
    (Instant::now() < deadline).then_some(sample)
}

#[cfg(test)]
pub(crate) async fn confirm_frontmost<T: Eq + Send + 'static>(
    expected: T,
    query: impl FnOnce() -> Option<T> + Send + 'static,
) -> bool {
    focus_sample(query).await == Some(expected)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hit {
    pub pid: i32,
    pub window: u32,
    pub point: (i32, i32),
}

/// Both probes share the original deadline and the same bounded worker.
/// Quartz must sample again after AX, even if the first scan matched.
pub(super) async fn confirm_hit(
    expected: Hit,
    ax: impl FnOnce() -> Option<Hit> + Send + 'static,
    quartz: impl FnOnce() -> CheckResult + Send + 'static,
) -> CheckResult {
    if expected.pid <= 0 || expected.pid as u32 == std::process::id() || expected.window == 0 {
        return CheckResult::Unavailable;
    }
    focus_sample(move || {
        if ax()? != expected {
            return Some(CheckResult::Changed);
        }
        Some(quartz())
    })
    .await
    .unwrap_or(CheckResult::Unavailable)
}

// Only root acquisition can return a retryable failure. Busy slots, worker
// errors, exclusions and a completed (even partial) traversal are terminal.
pub(crate) async fn retry_snapshot<T, F>(
    budget: Duration,
    mut attempt: impl FnMut(Instant) -> F,
) -> Result<T, DesktopError>
where
    F: Future<Output = Result<Result<T, ProtectedEntryReason>, DesktopError>>,
{
    const EARLY: Duration = Duration::from_millis(80);
    const DELAY: Duration = Duration::from_millis(20);
    let start = Instant::now();
    let deadline = start + budget.min(STATELESS_TIMEOUT);
    let timed_out = || DesktopError::Unavailable("AX snapshot timed out".into());
    let sample = timeout_at(deadline, async {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        let first = attempt(deadline).await?;
        if matches!(first, Err(ProtectedEntryReason::CannotComplete))
            && start.elapsed() <= EARLY
            && Instant::now() + DELAY < deadline
        {
            // Dropping the caller during this delay cannot launch another AX thread.
            sleep(DELAY).await;
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            attempt(deadline).await
        } else {
            Ok(first)
        }
    })
    .await
    .map_err(|_| timed_out())??;
    // Tokio may poll a simultaneously-ready result before its timer.
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    sample.map_err(|_| DesktopError::Unavailable("AX focused window unavailable".into()))
}

#[tokio::test]
async fn foreground_confirmation_is_bounded_and_does_not_replace_a_stalled_worker() {
    use CheckResult::{Changed, Matched, Unavailable};
    let pin = Hit {
        pid: std::process::id() as i32 + 1,
        window: 8,
        point: (-20, 30),
    };
    let own = Hit {
        pid: std::process::id() as i32,
        ..pin
    };
    assert_eq!(
        confirm_hit(own, || panic!("own hit"), || Matched).await,
        Unavailable
    );
    for result in [Matched, Changed, Unavailable] {
        assert_eq!(
            confirm_hit(pin, move || Some(pin), move || result).await,
            result
        );
    }
    for conflict in [
        None,
        Some(Hit {
            pid: pin.pid + 1,
            ..pin
        }),
        Some(Hit { window: 9, ..pin }),
        Some(Hit {
            point: (-19, 30),
            ..pin
        }),
    ] {
        assert_eq!(
            confirm_hit(pin, move || conflict, || panic!("AX failed")).await,
            if conflict.is_some() {
                Changed
            } else {
                Unavailable
            }
        );
    }
    assert!(confirm_frontmost(42, || Some(42)).await);
    assert!(!confirm_frontmost(42, || Some(41)).await);
    assert!(!confirm_frontmost(42, || None).await);
    let (release, blocked) = std::sync::mpsc::channel();
    let (finished, done) = oneshot::channel();
    assert_eq!(
        confirm_hit(
            pin,
            move || Some(pin),
            move || {
                let _ = blocked.recv_timeout(Duration::from_secs(2));
                let _ = finished.send(());
                Matched
            }
        )
        .await,
        Unavailable
    );
    assert!(!confirm_frontmost(42, || Some(42)).await);
    release.send(()).unwrap();
    done.await.unwrap();
}
