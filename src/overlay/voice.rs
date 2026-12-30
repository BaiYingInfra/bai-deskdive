//! Display-only input from the speech classifier. No serialization or history.
use super::Instant;
use crate::i18n::{I18nCatalog, Locale, MsgKey};
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoicePhase {
    Draft,
    Final,
    Ignored,
}

#[derive(Clone, PartialEq, Eq)]
enum VoiceText {
    Command(String),
    Listening,
    Reason(MsgKey),
}

#[derive(Clone, PartialEq, Eq)]
pub struct VoiceLine {
    pub generation: u64,
    pub revision: u64,
    pub phase: VoicePhase,
    text: VoiceText,
    pub expires_at: Instant,
}

impl std::fmt::Debug for VoiceLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceLine")
            .field("generation", &self.generation)
            .field("revision", &self.revision)
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

impl VoiceLine {
    /// Only the opt-in speech producer can classify an eligible command.
    /// Pass None while the utterance might still be literal dictation.
    pub fn draft(generation: u64, revision: u64, command: Option<&str>) -> Self {
        let text = command.map_or(VoiceText::Listening, bounded_command);
        Self::new(generation, revision, VoicePhase::Draft, text)
    }

    pub fn final_command(generation: u64, revision: u64, command: &str) -> Self {
        Self::new(
            generation,
            revision,
            VoicePhase::Final,
            bounded_command(command),
        )
    }

    pub fn ignored(generation: u64, revision: u64, reason: MsgKey) -> Self {
        Self::new(
            generation,
            revision,
            VoicePhase::Ignored,
            VoiceText::Reason(reason),
        )
    }

    fn new(generation: u64, revision: u64, phase: VoicePhase, text: VoiceText) -> Self {
        Self {
            generation,
            revision,
            phase,
            text,
            expires_at: Instant::now() + Duration::from_millis(3500),
        }
    }

    pub fn label(&self, locale: Locale) -> Option<&str> {
        match &self.text {
            VoiceText::Listening => None,
            VoiceText::Command(s) => Some(s),
            VoiceText::Reason(key) => {
                let reason = I18nCatalog::new(locale).text(*key);
                Some(
                    &reason[..reason
                        .grapheme_indices(true)
                        .nth(96)
                        .map_or(reason.len(), |(i, _)| i)],
                )
            }
        }
    }
}

fn bounded_command(command: &str) -> VoiceText {
    let mut line = String::new();
    let mut space = false;
    let start = command
        .grapheme_indices(true)
        .nth_back(95)
        .map_or(0, |(i, _)| i);
    for c in command[start..].chars() {
        if c.is_control()
            || c.is_whitespace()
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            space = !line.is_empty();
        } else {
            if space {
                line.push(' ');
                space = false;
            }
            line.push(c);
        }
    }
    if line.is_empty() {
        VoiceText::Listening
    } else {
        VoiceText::Command(line)
    }
}
