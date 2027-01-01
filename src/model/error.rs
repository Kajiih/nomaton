use thiserror::Error;

use super::ids::StateId;

/// Pure domain validation failure produced by Layer 0 constructors and parsers.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid {kind} `{value}`: {reason}")]
pub struct ValidationError {
    /// Human-readable domain type name.
    pub kind: &'static str,
    /// Rejected raw input.
    pub value: String,
    /// Reason the value was rejected.
    pub reason: &'static str,
}

impl ValidationError {
    /// Constructs a [`ValidationError`] for `kind` and rejected `value`.
    #[must_use]
    pub fn new(kind: &'static str, value: impl Into<String>, reason: &'static str) -> Self {
        Self {
            kind,
            value: value.into(),
            reason,
        }
    }
}

/// Domain, graph, persistence, verification, and protocol errors surfaced by `nomaton`.
#[derive(Debug, Error)]
pub enum NomatonError {
    /// An identifier or value violated its structural invariant.
    #[error(transparent)]
    Validation(#[from] ValidationError),

    /// A control-flow graph structural invariant failed.
    #[error("graph invariant violated: {0}")]
    Graph(String),

    /// A registered back-edge reached its configured iteration cap.
    #[error("back-edge `{from} -> {to}` (#{edge_index}) exceeded max_iterations ({limit})")]
    BackEdgeExhausted {
        /// Source state of the back-edge.
        from: StateId,
        /// Header state targeted by the back-edge.
        to: StateId,
        /// Zero-based outgoing transition index on `from`.
        edge_index: usize,
        /// Configured iteration ceiling.
        limit: u32,
    },

    /// A generated JSON Schema violated strictness or ref-free invariants.
    #[error("schema invariant violated: {0}")]
    SchemaInvariant(String),

    /// JSON encoding or decoding failed.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// YAML decoding or configuration validation failed.
    #[error("yaml error: {0}")]
    Yaml(String),

    /// A filesystem or stream I/O operation failed.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// An effect protocol precondition failed (for example, mismatched `turn_id`).
    #[error("protocol error: {0}")]
    Protocol(String),

    /// A version-control snapshot or rollback command failed.
    #[error("vcs error: {0}")]
    Vcs(String),
}
