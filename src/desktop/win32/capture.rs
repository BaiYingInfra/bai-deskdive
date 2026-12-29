//! Portable decisions at the Win32 observation boundary.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// WinRT TimeSpan is in 100 ns units. Round the *lower bound* up so even a
/// fractional tick before the acknowledgement cannot pass the barrier.
pub(crate) fn qpc_barrier(counter: i64, frequency: i64) -> Option<i64> {
    if counter < 0 || frequency <= 0 {
        return None;
    }
    let ticks = (counter as u128 * 10_000_000).div_ceil(frequency as u128);
    i64::try_from(ticks).ok()
}

pub(crate) fn virtual_adapter(description: &str, device_id: &str) -> bool {
    let name = description.to_ascii_lowercase();
    let id = device_id.to_ascii_lowercase();
    [
        "basic display",
        "basic render",
        "basicdisplay",
        "kvm",
        "remote display",
        "virtual display",
        "virtio",
        "qemu",
        "qxl",
        "vmware",
        "virtualbox",
        "hyper-v",
        "parallels",
    ]
    .iter()
    .any(|part| name.contains(part))
        || [
            "ven_1af4",
            "ven_1b36",
            "ven_1234&dev_1111",
            "ven_15ad",
            "ven_80ee",
        ]
        .iter()
        .any(|part| id.contains(part))
}

/// Allow only missing implementations at initialization. In particular,
/// access lost, access denied, session disconnect and unknown errors are fatal.
pub(crate) fn unsupported(hr: i32) -> bool {
    matches!(
        hr as u32,
        0x8000_4001 // E_NOTIMPL
        | 0x8000_4002 // E_NOINTERFACE
        | 0x8004_0154 // REGDB_E_CLASSNOTREG
        | 0x8007_0032 // ERROR_NOT_SUPPORTED
        | 0x887a_0004 // DXGI_ERROR_UNSUPPORTED
    )
}

pub(crate) fn protected_texture(misc: u32) -> bool {
    // D3D11_RESOURCE_MISC_RESTRICTED_CONTENT | HW_PROTECTED.
    misc & (0x1000 | 0x80000) != 0
}

/// A capture owns its free-threaded pool synchronously on the blocking
/// reader. Retirement invalidates outstanding reads without another thread
/// closing a session, or touching the independent recorder.
#[derive(Default)]
pub(crate) struct Captures {
    epoch: AtomicU64,
    active: AtomicUsize,
}

impl Captures {
    pub(crate) fn begin(&self) -> Read<'_> {
        let epoch = self.epoch.load(Ordering::Acquire);
        self.active.fetch_add(1, Ordering::AcqRel);
        Read { owner: self, epoch }
    }

    pub(crate) fn retire(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn idle(&self) -> bool {
        self.active.load(Ordering::Acquire) == 0
    }
}

pub(crate) struct Read<'a> {
    owner: &'a Captures,
    epoch: u64,
}

impl Read<'_> {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn retired(&self) -> bool {
        self.epoch() != self.owner.epoch.load(Ordering::Acquire)
    }
}

impl Drop for Read<'_> {
    fn drop(&mut self) {
        self.owner.active.fetch_sub(1, Ordering::Release);
    }
}

/// Every visible HUD must retain both its native affinity and the pixel
/// proof for this topology. WGC also needs a positive result on this output.
pub(crate) fn check_proof(
    affinity: bool,
    revision: u64,
    stamp: usize,
    tested: usize,
    required: usize,
) -> Result<(), &'static str> {
    if !affinity {
        Err("HUD capture affinity unavailable")
    } else if stamp == 0 {
        Err("HUD pixel proof missing")
    } else if stamp != revision as usize {
        Err("HUD pixel proof belongs to an earlier display layout")
    } else if tested & required != required {
        Err("HUD exclusion unverified for this WGC display")
    } else {
        Ok(())
    }
}
