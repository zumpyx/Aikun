use thiserror::Error;

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("upstream status {status}: {body}")]
    Upstream { status: u16, body: String },
    #[error("parse: {0}")]
    Parse(String),
    #[error("stream: {0}")]
    Stream(String),
}

pub type Result<T> = std::result::Result<T, LlmError>;
