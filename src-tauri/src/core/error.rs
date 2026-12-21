use serde::Serialize;
use std::fmt;

/// Structured error type for Tauri commands.
///
/// Serialized as `{"kind": "Database", "message": "..."}` so the frontend
/// can branch on `kind` while still showing a human-readable `message`.
///
/// `details` carries machine-readable specifics for the few kinds where the
/// caller has to do more than print the message. It is omitted from the wire
/// format when absent, so every existing consumer is unaffected.
#[derive(Debug, Serialize)]
pub struct AppError {
    pub kind: ErrorKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<ErrorDetails>,
}

/// The paths a deployment refused to write, because they belong to someone
/// else (#363). Nothing at them was touched. Carried only by
/// `ErrorKind::TargetConflict`, which is what says how to read them — the ways
/// out are documented once, in the `manage-skills` skill, not repeated here on
/// every error.
#[derive(Debug, Serialize)]
pub struct ErrorDetails {
    pub conflicts: Vec<TargetConflictDetail>,
    /// True ONLY when this conflict represents unpushed copy-mode edits or
    /// local-only files on a managed copy deployment that
    /// `allow_discard_unpushed_copy_edits = true` explicitly permits discarding.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discardable_copy_edits: bool,
}

#[derive(Debug, Serialize)]
pub struct TargetConflictDetail {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Database,
    Io,
    Network,
    Git,
    NotFound,
    InvalidInput,
    /// Update reporters distinguish a pin refusal internally. Tauri callers
    /// have always received an invalid_input error for this refusal.
    #[serde(rename = "invalid_input")]
    SkillPinned,
    Cancelled,
    Internal,
    /// A write was refused because the target is not ours to replace. Always
    /// carries `ErrorDetails::TargetConflict`.
    TargetConflict,
    /// An agent CLI run failed: the binary is missing, it exited non-zero,
    /// it timed out, or its output was not a usable result.
    Agent,
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl AppError {
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::NotFound,
            message: msg.into(),
            details: None,
        }
    }

    pub fn invalid_input(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::InvalidInput,
            message: msg.into(),
            details: None,
        }
    }

    #[allow(dead_code)]
    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Cancelled,
            message: msg.into(),
            details: None,
        }
    }

    /// Convert an error originating from database operations, preserving
    /// multi-level `anyhow::Error` cause chains (`{e:#}`) while scrubbing
    /// embedded URL/header credentials (`CODEX-W10-W1-10`).
    pub fn db(e: impl fmt::Display) -> Self {
        Self {
            kind: ErrorKind::Database,
            message: sanitize_error_message(e),
            details: None,
        }
    }

    /// Convert an error originating from git operations, preserving cause chains
    /// with credential redaction (`CODEX-W10-W1-10`).
    pub fn git(e: impl fmt::Display) -> Self {
        Self {
            kind: ErrorKind::Git,
            message: sanitize_error_message(e),
            details: None,
        }
    }

    /// Classify a git operation error into cancellation, network, or generic git error,
    /// inspecting the full cause chain so nested transport failures classify accurately
    /// while redacting any embedded URL credentials (`CODEX-W10-W1-10`).
    pub fn classify_git_error(e: impl fmt::Display) -> Self {
        let message = sanitize_error_message(e);
        let lower = message.to_ascii_lowercase();
        if lower.contains("cancelled") || lower.contains("canceled") {
            Self {
                kind: ErrorKind::Cancelled,
                message,
                details: None,
            }
        } else if lower.contains("connection refused")
            || lower.contains("could not resolve host")
            || lower.contains("failed to connect")
            || lower.contains("connection timed out")
            || lower.contains("network is unreachable")
        {
            Self {
                kind: ErrorKind::Network,
                message,
                details: None,
            }
        } else {
            Self {
                kind: ErrorKind::Git,
                message,
                details: None,
            }
        }
    }

    /// Convert an error originating from network operations, preserving cause chains
    /// with credential redaction.
    pub fn network(e: impl fmt::Display) -> Self {
        Self {
            kind: ErrorKind::Network,
            message: sanitize_error_message(e),
            details: None,
        }
    }

    /// Convert an error originating from IO operations, preserving cause chains
    /// with credential redaction.
    pub fn io(e: impl fmt::Display) -> Self {
        Self {
            kind: ErrorKind::Io,
            message: sanitize_error_message(e),
            details: None,
        }
    }

    /// A deployment refusal, with the paths that stopped it. Callers that
    /// drive this programmatically (the CLI, and the frontend toast) need the
    /// paths, not a sentence containing them.
    pub fn target_conflict(
        message: impl Into<String>,
        conflicts: Vec<TargetConflictDetail>,
    ) -> Self {
        Self {
            kind: ErrorKind::TargetConflict,
            message: message.into(),
            details: Some(ErrorDetails {
                conflicts,
                discardable_copy_edits: false,
            }),
        }
    }

    /// A copy-mode undeploy refusal that `allow_discard_unpushed_copy_edits = true`
    /// is explicitly permitted to override (unpushed copy edits / local-only files).
    pub fn discardable_copy_edit_conflict(
        message: impl Into<String>,
        conflicts: Vec<TargetConflictDetail>,
    ) -> Self {
        Self {
            kind: ErrorKind::TargetConflict,
            message: message.into(),
            details: Some(ErrorDetails {
                conflicts,
                discardable_copy_edits: true,
            }),
        }
    }

    pub fn is_discardable_copy_edit_conflict(&self) -> bool {
        matches!(self.kind, ErrorKind::TargetConflict)
            && self
                .details
                .as_ref()
                .is_some_and(|details| details.discardable_copy_edits)
    }

    /// An agent CLI run failed (missing binary, non-zero exit, timeout, or
    /// invalid output). The message says which, in words the user can act on.
    pub fn agent(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Agent,
            message: msg.into(),
            details: None,
        }
    }

    pub fn internal(e: impl fmt::Display) -> Self {
        Self {
            kind: ErrorKind::Internal,
            message: sanitize_error_message(e),
            details: None,
        }
    }
}

fn sanitize_error_message(e: impl fmt::Display) -> String {
    let raw = format!("{e:#}");
    crate::core::backup_health::sanitize(&raw)
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        Self {
            kind: ErrorKind::Io,
            message: e.to_string(),
            details: None,
        }
    }
}

impl From<tokio::task::JoinError> for AppError {
    fn from(e: tokio::task::JoinError) -> Self {
        Self {
            kind: ErrorKind::Internal,
            message: e.to_string(),
            details: None,
        }
    }
}

impl From<tauri::Error> for AppError {
    fn from(e: tauri::Error) -> Self {
        Self {
            kind: ErrorKind::Internal,
            message: e.to_string(),
            details: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_git_error_detects_cancelled() {
        let err = AppError::classify_git_error("Installation cancelled by user");
        assert!(matches!(err.kind, ErrorKind::Cancelled));
    }

    #[test]
    fn classify_git_error_detects_canceled_american_spelling() {
        let err = AppError::classify_git_error("Operation was canceled");
        assert!(matches!(err.kind, ErrorKind::Cancelled));
    }

    #[test]
    fn classify_git_error_regular_git_error() {
        let err = AppError::classify_git_error("Failed to push to remote");
        assert!(matches!(err.kind, ErrorKind::Git));
    }

    #[test]
    fn classify_git_error_case_insensitive() {
        let err = AppError::classify_git_error("CANCELLED by system");
        assert!(matches!(err.kind, ErrorKind::Cancelled));
    }

    #[test]
    fn classify_git_error_detects_connection_refused() {
        let err = AppError::classify_git_error("fatal: unable to access 'https://gitea.example.com/user/repo.git/': Failed to connect to gitea.example.com port 443: Connection refused");
        assert!(matches!(err.kind, ErrorKind::Network));
    }

    #[test]
    fn classify_git_error_detects_could_not_resolve_host() {
        let err = AppError::classify_git_error(
            "fatal: unable to access: Could not resolve host: example.com",
        );
        assert!(matches!(err.kind, ErrorKind::Network));
    }

    #[test]
    fn constructors_set_correct_kinds() {
        assert!(matches!(AppError::not_found("x").kind, ErrorKind::NotFound));
        assert!(matches!(
            AppError::invalid_input("x").kind,
            ErrorKind::InvalidInput
        ));
        assert!(matches!(
            AppError::cancelled("x").kind,
            ErrorKind::Cancelled
        ));
        assert!(matches!(AppError::db("x").kind, ErrorKind::Database));
        assert!(matches!(AppError::git("x").kind, ErrorKind::Git));
        assert!(matches!(AppError::network("x").kind, ErrorKind::Network));
        assert!(matches!(AppError::io("x").kind, ErrorKind::Io));
        assert!(matches!(AppError::internal("x").kind, ErrorKind::Internal));
        assert!(matches!(AppError::agent("x").kind, ErrorKind::Agent));
    }

    #[test]
    fn agent_kind_serializes_as_agent() {
        let json = serde_json::to_value(AppError::agent("claude not found")).unwrap();
        assert_eq!(json["kind"], "agent");
        assert_eq!(json["message"], "claude not found");
    }

    #[test]
    fn display_shows_message() {
        let err = AppError::not_found("Skill not found");
        assert_eq!(format!("{}", err), "Skill not found");
    }

    #[test]
    fn serializes_to_json_with_kind_and_message() {
        let err = AppError::not_found("missing");
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "not_found");
        assert_eq!(json["message"], "missing");
    }

    #[test]
    fn error_kind_serializes_snake_case() {
        let err = AppError::invalid_input("bad");
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "invalid_input");
    }

    #[test]
    fn from_io_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file gone");
        let app_err: AppError = io_err.into();
        assert!(matches!(app_err.kind, ErrorKind::Io));
        assert!(app_err.message.contains("file gone"));
    }

    #[test]
    fn preserves_full_anyhow_cause_chains_without_single_frame_duplication() {
        let chained = anyhow::anyhow!("Access is denied (os error 5)")
            .context("rename staging dir")
            .context("Failed to install into \"C:\\skills\\demo\"");
        let expected = "Failed to install into \"C:\\skills\\demo\": rename staging dir: Access is denied (os error 5)";

        assert_eq!(AppError::io(&chained).message, expected);
        assert_eq!(AppError::db(&chained).message, expected);
        assert_eq!(AppError::git(&chained).message, expected);
        assert_eq!(AppError::network(&chained).message, expected);
        assert_eq!(AppError::internal(&chained).message, expected);

        // Nested network cause inside outer anyhow context still classifies as Network.
        let nested_net = anyhow::anyhow!("Could not resolve host: github.com")
            .context("git fetch failed");
        let classified = AppError::classify_git_error(nested_net);
        assert_eq!(classified.kind, ErrorKind::Network);
        assert_eq!(
            classified.message,
            "git fetch failed: Could not resolve host: github.com"
        );

        // Single-frame error has no duplication.
        let single = anyhow::anyhow!("plain failure");
        assert_eq!(AppError::io(single).message, "plain failure");
    }

    #[test]
    fn redacts_embedded_url_credentials_across_nested_anyhow_cause_chains() {
        let secret_https = anyhow::anyhow!(
            "fatal: repository 'https://user:ghp_SuperSecretToken@github.com/org/repo.git' not found"
        )
        .context("fetch remote https://user:ghp_SuperSecretToken@github.com/org/repo.git");
        let git_err = AppError::classify_git_error(&secret_https);
        let serialized = serde_json::to_string(&git_err).unwrap();
        assert!(!serialized.contains("ghp_SuperSecretToken"), "{serialized}");
        assert!(!serialized.contains("user:"), "{serialized}");
        assert!(serialized.contains("https://github.com/org/repo.git"), "{serialized}");
        assert!(serialized.contains("not found"), "{serialized}");

        let secret_token = anyhow::anyhow!(
            "Failed to connect to http://token123@gitlab.example.com:8443/a/b.git: Connection refused"
        )
        .context("update skill");
        let net_err = AppError::classify_git_error(&secret_token);
        assert_eq!(net_err.kind, ErrorKind::Network);
        assert!(!net_err.message.contains("token123"), "{}", net_err.message);
        assert!(
            net_err
                .message
                .contains("http://gitlab.example.com:8443/a/b.git"),
            "{}",
            net_err.message
        );
        assert!(net_err.message.contains("update skill"), "{}", net_err.message);
    }
}
