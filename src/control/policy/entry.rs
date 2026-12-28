//! Focused-entry evidence is independent of editability and target preflight.
use super::{BoundaryDecision, PolicyReason, PolicyRequest, PolicyState};
use crate::{
    control::SurfaceBindingRef,
    desktop::{EntrySource, EntryState, WindowIdentity},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryPlatform {
    MacOs,
    Windows,
    Linux,
}

impl Default for EntryPlatform {
    fn default() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

struct ProtectedTarget {
    binding: SurfaceBindingRef,
    window: Option<WindowIdentity>,
    sampled_mono_us: u64,
}

#[derive(Default)]
pub(super) struct ProtectedEntries {
    targets: Vec<ProtectedTarget>,
}

impl PolicyState {
    pub(in crate::control) fn remember_protected(
        &mut self,
        binding: SurfaceBindingRef,
        window: Option<WindowIdentity>,
        sampled_mono_us: u64,
    ) {
        let targets = &mut self.protected.targets;
        if let Some(target) = targets
            .iter_mut()
            .find(|t| t.binding == binding && t.window == window)
        {
            target.sampled_mono_us = target.sampled_mono_us.max(sampled_mono_us);
        } else {
            targets.push(ProtectedTarget {
                binding,
                window,
                sampled_mono_us,
            });
        }
    }

    pub(super) fn check_entry(
        &mut self,
        request: &PolicyRequest,
    ) -> Result<BoundaryDecision, PolicyReason> {
        use BoundaryDecision::Allow;
        use PolicyReason::ProtectedEntry;
        let entry = request.entry.as_ref();
        let sample = entry.map(|e| e.sample);
        let positive = sample.filter(|s| s.state == EntryState::Protected);
        let requires_entry = request.action.requires_entry_check();
        if !requires_entry && positive.is_none() {
            return Ok(Allow);
        }

        // Focus may have moved since the observation. Protection on either
        // window still applies. Only matching clear evidence can remove it.
        let evidence = &request.target.evidence;
        let window = match entry {
            Some(e) if positive.is_some() || e.window.is_some() => &e.window,
            _ => &evidence.foreground,
        };
        if let Some(sample) = positive {
            self.remember_protected(evidence.binding, window.clone(), sample.sampled_mono_us);
            return if requires_entry {
                Err(ProtectedEntry)
            } else {
                Ok(Allow)
            };
        }

        let targets = &mut self.protected.targets;
        let prior = targets.iter().position(|t| {
            t.binding == evidence.binding
                && (&t.window == window || t.window == evidence.foreground)
        });
        let source = match self.platform {
            EntryPlatform::MacOs => EntrySource::Ax,
            EntryPlatform::Windows => EntrySource::Uia,
            EntryPlatform::Linux => EntrySource::AtSpi,
        };
        let matching = entry.filter(|e| {
            e.sample.source == source
                && e.window == evidence.foreground
                && e.window.as_ref().is_some_and(|w| !w.id.trim().is_empty())
        });
        if let Some(clear) =
            matching.filter(|e| e.sample.state == EntryState::Clear && e.sample.reason.is_none())
        {
            if let Some(i) = prior {
                if clear.sample.sampled_mono_us <= targets[i].sampled_mono_us {
                    return Err(ProtectedEntry);
                }
                targets.swap_remove(i);
            }
            return Ok(Allow);
        }
        if prior.is_some() {
            return Err(ProtectedEntry);
        }
        Ok(Allow)
    }
}
