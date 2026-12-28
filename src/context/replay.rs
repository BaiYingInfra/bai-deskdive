//! Admission is per wire attempt. Only complete, settled exchanges may fold.
use crate::models::{ContextCapabilities, ModelError};

pub(crate) const OVERFLOW: &str = "context_required_overflow";
pub(crate) const OBJECTIVE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_CONTEXT: usize = 16_384;
const EXACT_HIGH: usize = 131_072;
const EXACT_LOW: usize = 98_304;

pub(crate) fn overflow() -> ModelError {
    ModelError::Config(OVERFLOW.into())
}

pub(crate) fn check_objective(text: &str) -> Result<(), ModelError> {
    if text.len() > OBJECTIVE_BYTES {
        return Err(overflow());
    }
    Ok(())
}

// Estimate the encoded text, including JSON escapes and tool schemas. Non-ASCII
// bytes carry more weight. Image payloads are charged separately by resolution.
pub(crate) fn tokens(bytes: &[u8]) -> usize {
    let wide = bytes.iter().filter(|b| !b.is_ascii()).count();
    bytes.len().saturating_add(wide).div_ceil(3)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ReplaySpan {
    pub output: Option<u32>,
    pub input: usize,
    pub high: usize,
    pub low: usize,
    pub context: usize,
}

impl ReplaySpan {
    pub fn plan(
        caps: ContextCapabilities,
        thinking: u32,
        required: usize,
    ) -> Result<Self, ModelError> {
        let cap = caps.max_output_tokens.map_or(u32::MAX, |n| n.get());
        let Some(window) = caps.window_tokens else {
            // Compatibility mode preserves the codec default. Never invent a window.
            return Ok(Self {
                output: None,
                input: usize::MAX,
                high: usize::MAX,
                low: usize::MAX,
                context: MAX_CONTEXT,
            });
        };
        let w = window.get();
        let margin = w.div_ceil(32).max(256);
        let usable = w.checked_sub(margin).ok_or_else(overflow)?;
        let space = usable
            .checked_sub(u32::try_from(required).map_err(|_| overflow())?)
            .ok_or_else(overflow)?;
        let output = (w / 8)
            .clamp(1024, 4096)
            .checked_add(thinking)
            .ok_or_else(overflow)?
            .min(cap)
            .min(space);
        if output <= thinking {
            return Err(overflow());
        }
        let input = usable - output;
        let high = (w - w.div_ceil(4)).min(input);
        Ok(Self {
            output: Some(output),
            input: input as usize,
            high: high as usize,
            low: (high - high.div_ceil(4)) as usize,
            context: MAX_CONTEXT.min((w / 8) as usize),
        })
    }

    pub fn fold(self, total: usize, exact: usize, force: bool) -> bool {
        force || total >= self.high || exact >= EXACT_HIGH
    }

    /// Anti-thrashing fold decision:
    /// - Always honor explicit `force` recovery.
    /// - Never fold when folding cannot strictly shrink the prompt (`after >= total`).
    /// - Under mandatory ceiling pressure (`total > self.input` or `exact >= EXACT_HIGH`),
    ///   fold whenever anything can be reclaimed (`after < total`).
    /// - For elective soft folds (`self.high <= total <= self.input`), only fold when
    ///   reclaiming drops the post-fold prompt strictly below `self.high`, preventing
    ///   turn-by-turn thrashing when mandatory content + irreducible summary sits
    ///   between `high` and `input`.
    pub fn should_fold(
        self,
        total: usize,
        exact: usize,
        current_summary: usize,
        next_summary: usize,
        force: bool,
    ) -> bool {
        if force {
            return true;
        }
        if !self.fold(total, exact, false) {
            return false;
        }
        let after = total
            .saturating_sub(exact)
            .saturating_sub(current_summary)
            .saturating_add(next_summary);
        if after >= total {
            return false;
        }
        if total > self.input || exact >= EXACT_HIGH {
            return true;
        }
        let min_reclaim = self.high.saturating_sub(self.low) / 2;
        after <= self.low || (after < self.high && total.saturating_sub(after) >= min_reclaim)
    }

    pub fn target(self, required: usize) -> usize {
        self.low.saturating_sub(required).min(EXACT_LOW)
    }

    pub fn summary(self, text: &str, available: usize) -> &str {
        bounded_summary(text, available.min(self.context))
    }
}

pub(crate) fn bounded_summary(text: &str, mut left: usize) -> &str {
    let mut len = 0;
    for (index, line) in text.rsplit('\n').enumerate() {
        let cost = tokens(line.as_bytes()) + usize::from(index > 0);
        let Some(rest) = left.checked_sub(cost) else {
            break;
        };
        left = rest;
        len += line.len() + usize::from(index > 0);
    }
    &text[text.len() - len..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_limits_preserve_thinking_and_unknown_windows() {
        assert_eq!(bounded_summary("界\n", 32), "界\n");
        assert_eq!(bounded_summary("先\n界", 2), "界");
        let mut caps = ContextCapabilities::default();
        assert_eq!(
            ReplaySpan::plan(caps, 8192, usize::MAX).unwrap().output,
            None
        );
        caps.window_tokens = 8192.try_into().ok();
        let p = ReplaySpan::plan(caps, 0, 0).unwrap();
        assert_eq!(
            (p.output, p.input, p.high, p.low, p.context),
            (Some(1024), 6912, 6144, 4608, 1024)
        );
        assert_eq!(
            ReplaySpan::plan(caps, 1024, 6800).unwrap().output,
            Some(1136)
        );
        assert!(ReplaySpan::plan(caps, 1024, 6912).is_err());
        assert!(ReplaySpan::plan(caps, 8192, 0).is_err());
        caps.max_output_tokens = 1200.try_into().ok();
        assert_eq!(ReplaySpan::plan(caps, 1024, 0).unwrap().output, Some(1200));
        caps.window_tokens = u32::MAX.try_into().ok();
        let p = ReplaySpan::plan(caps, 0, 0).unwrap();
        assert!(p.fold(131_072, 131_072, false));
        assert_eq!(p.target(0), 98_304);

        // Anti-thrashing checks on 8192 window (input=6912, high=6144, low=4608, min_reclaim=768).
        caps.window_tokens = 8192.try_into().ok();
        caps.max_output_tokens = None;
        let p = ReplaySpan::plan(caps, 0, 0).unwrap();
        // exact == 0 and summary cannot shrink -> suppress elective fold.
        assert!(!p.should_fold(6400, 0, 800, 800, false));
        assert!(!p.should_fold(6400, 0, 800, 900, false));
        // exact == 0 and shrinking summary with reclaim >= min_reclaim -> fold.
        assert!(p.should_fold(6400, 0, 800, 0, false));
        // Small reclaim below high lacks hysteresis -> suppress elective fold.
        assert!(!p.should_fold(6400, 0, 800, 400, false));
        assert!(!p.should_fold(6200, 150, 0, 0, false));
        // Substantial reclaim dropping below high -> fold.
        assert!(p.should_fold(6900, 850, 0, 0, false));
        // Required + prefix between high and input, small exact cannot drop below high -> suppress.
        assert!(!p.should_fold(6400, 100, 800, 800, false));
        // Under input ceiling pressure with reclaimable tokens -> fold.
        assert!(p.should_fold(7000, 100, 800, 800, false));
        assert!(p.should_fold(7000, 0, 800, 500, false));
        // Still cannot fold if nothing shrinks even above input unless forced.
        assert!(!p.should_fold(7000, 0, 800, 800, false));
        assert!(p.should_fold(6400, 0, 800, 800, true));
    }
}
