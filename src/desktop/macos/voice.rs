//! A display acknowledgement belongs to one recording start. An expired
//! request cannot acknowledge a later start or leave the display suppressed.
use std::{sync::mpsc, time::Duration};
use tokio::sync::mpsc::Sender;
use tokio_util::sync::{CancellationToken, DropGuard};

pub struct SuppressVoice {
    /// Keep the line hidden across all redraws until this token is cancelled.
    pub until_stop: CancellationToken,
    /// Send once, after the display has committed the cleared frame.
    pub displayed: mpsc::SyncSender<()>,
}

pub(crate) fn suppress(display: &Sender<SuppressVoice>, timeout: Duration) -> Option<DropGuard> {
    let (displayed, ack) = mpsc::sync_channel(1);
    let until_stop = CancellationToken::new();
    let latch = until_stop.clone().drop_guard();
    display
        .try_send(SuppressVoice {
            until_stop,
            displayed,
        })
        .ok()?;
    ack.recv_timeout(timeout).ok()?;
    Some(latch)
}
