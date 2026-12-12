//! Worker process error type shared across JVM helpers and launchers.

#[derive(Debug, Clone, thiserror::Error)]
pub enum WorkerError {
    #[error("{0}")]
    Setup(String),
    #[error("cannot start {java}: {message}")]
    Spawn { java: String, message: String },
    /// The process ended before answering; the message names it and includes context.
    #[error("{0}")]
    Exited(String),
    /// No answer in time.
    #[error("{0}")]
    Timeout(String),
    #[error("compile worker error ({code}): {message}")]
    Remote { code: String, message: String },
}
