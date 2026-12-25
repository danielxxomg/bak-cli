//! Typed error definitions for `bak-mcp`.
//!
//! All error messages start lowercase, include operation context, and never
//! contain secrets, tokens, raw usernames, or home directory paths.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Top-level transport, runtime, and schema errors returned by `bak-mcp`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpError {
    /// Failed to build the dedicated single-threaded Tokio runtime.
    #[error("initialize mcp runtime: {context}")]
    RuntimeInit {
        /// Redacted runtime initialization failure context.
        context: String,
    },
    /// Failed to build the JSON schema for a registered MCP tool.
    #[error("build mcp tool schema for {tool}: {context}")]
    Schema {
        /// Tool name whose schema generation failed.
        tool: &'static str,
        /// Schema validation failure context.
        context: String,
    },
    /// Failed to initialize or run the MCP transport session.
    #[error("mcp transport failed: {context}")]
    Transport {
        /// Redacted transport error context.
        context: String,
    },
    /// Failed while waiting for the MCP server task to complete.
    #[error("join mcp server task: {context}")]
    TaskJoin {
        /// Redacted join error context.
        context: String,
    },
}

/// Stable machine-readable error codes matching `schemas/v1/error.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ServiceErrorCode {
    /// Live configuration changed after restore preview.
    DriftConflict,
    /// Confirmation token expired, was missing, or did not match.
    TokenExpired,
    /// Credential policy rejected the requested operation.
    CredentialPolicyBlocked,
    /// Mandatory encryption was absent for a credential-bearing operation.
    EncryptionRequired,
    /// Invalid input parameter or policy validation error.
    ValidationError,
    /// Underlying filesystem or atomic replace failure.
    IoError,
    /// Missing blob, digest mismatch, or malformed manifest.
    CasCorrupt,
    /// CAS write lock is held by another process.
    LockBusy,
    /// Required store or platform prerequisite is missing.
    EnvMissing,
    /// Operation is unsupported on this platform or disabled in current mode.
    UnsupportedOperation,
    /// Export secret scanner detected secret material.
    ScanFoundSecrets,
}

/// Structured error returned by [`crate::BakService`] matching `schemas/v1/error.schema.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[serde(deny_unknown_fields)]
#[error("{message}")]
pub struct ServiceError {
    /// Stable machine-readable wire/v1 error code.
    pub code: ServiceErrorCode,
    /// Lowercase contextual error message free of secrets and home paths.
    pub message: String,
    /// Whether callers can safely retry after refreshing state or waiting.
    pub retryable: bool,
    /// Optional remediation hint for clients.
    pub hint: Option<String>,
}

impl ServiceError {
    /// Constructs a [`ServiceError`] from its wire/v1 components.
    #[must_use]
    pub fn new(
        code: ServiceErrorCode,
        message: impl Into<String>,
        retryable: bool,
        hint: Option<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            hint,
        }
    }

    /// Creates a `VALIDATION_ERROR` service error.
    #[must_use]
    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(ServiceErrorCode::ValidationError, message, false, None)
    }

    /// Creates a retryable `DRIFT_CONFLICT` service error.
    #[must_use]
    pub fn drift_conflict(message: impl Into<String>) -> Self {
        Self::new(
            ServiceErrorCode::DriftConflict,
            message,
            true,
            Some("re-run bak_restore_preview to obtain a fresh confirm_token".to_owned()),
        )
    }

    /// Creates a retryable `TOKEN_EXPIRED` service error.
    #[must_use]
    pub fn token_expired(message: impl Into<String>) -> Self {
        Self::new(
            ServiceErrorCode::TokenExpired,
            message,
            true,
            Some("re-run bak_restore_preview to obtain a fresh confirm_token".to_owned()),
        )
    }

    /// Creates a `CREDENTIAL_POLICY_BLOCKED` service error.
    #[must_use]
    pub fn credential_policy_blocked(message: impl Into<String>) -> Self {
        Self::new(
            ServiceErrorCode::CredentialPolicyBlocked,
            message,
            false,
            None,
        )
    }

    /// Creates a retryable `LOCK_BUSY` service error.
    #[must_use]
    pub fn lock_busy(message: impl Into<String>) -> Self {
        Self::new(
            ServiceErrorCode::LockBusy,
            message,
            true,
            Some("retry after the active snapshot operation finishes".to_owned()),
        )
    }

    /// Creates an `IO_ERROR` service error.
    #[must_use]
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ServiceErrorCode::IoError, message, false, None)
    }

    /// Creates a `CAS_CORRUPT` service error.
    #[must_use]
    pub fn cas_corrupt(message: impl Into<String>) -> Self {
        Self::new(ServiceErrorCode::CasCorrupt, message, false, None)
    }

    /// Creates an `ENV_MISSING` service error.
    #[must_use]
    pub fn env_missing(message: impl Into<String>) -> Self {
        Self::new(ServiceErrorCode::EnvMissing, message, false, None)
    }

    /// Creates an `UNSUPPORTED_OPERATION` service error.
    #[must_use]
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ServiceErrorCode::UnsupportedOperation, message, false, None)
    }
}
