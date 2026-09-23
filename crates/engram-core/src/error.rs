//! Core error type.

use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("malformed {kind} id: {value:?}")]
    MalformedId { kind: &'static str, value: String },

    #[error("{enum_name} has no variant {value:?} (valid: {valid})")]
    UnknownVariant {
        enum_name: &'static str,
        value: String,
        valid: String,
    },

    #[error("timestamp out of range: {0}")]
    TimestampRange(i64),
}
