use super::{ShellEffect, ShellError, ShellFailure::*, ShellPhase, ShellReply, WireInput};

pub(super) struct Text(pub(super) Option<Vec<u8>>);

impl Text {
    pub(super) fn advance(
        &mut self,
        input: WireInput<'_>,
        emit: &mut dyn FnMut(ShellEffect),
    ) -> Result<(), ShellError> {
        match input {
            WireInput::Started => {
                emit(ShellEffect::Status(ShellPhase::Prompting));
                if let Some(prompt) = self.0.take() {
                    emit(ShellEffect::Write(prompt));
                }
                emit(ShellEffect::CloseStdin);
            }
            WireInput::Record(bytes) => {
                let text = std::str::from_utf8(bytes).map_err(|_| ShellProtocolError)?;
                emit(ShellEffect::TextDelta(text.to_owned()));
            }
            WireInput::Exited(status) => {
                if !status.success() {
                    return Err(ShellExited.into());
                }
                emit(ShellEffect::Complete(ShellReply {
                    text: String::new(),
                    resume: None,
                }));
            }
            WireInput::Cancel | WireInput::McpBound => {}
        }
        Ok(())
    }
}
