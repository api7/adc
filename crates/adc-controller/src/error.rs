/// Failures surfaced by `adc controller` subcommands.
#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    #[error("{0}")]
    Message(String),

    #[error("failed to render the CRD: {0}")]
    Render(#[from] serde_saphyr::SerializeError),
}

impl ControllerError {
    pub fn msg(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}
