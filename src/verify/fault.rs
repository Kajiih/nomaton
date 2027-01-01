//! Single authoritative infrastructure-fault classifier shared across all effect failures.
//!
//! Uses structured HTTP, gRPC, and JSON status-code tokens so incidental prose
//! such as `"feature unavailable on Linux"`, `"rate_limit_config"`, or `"line 429"`
//! does not trigger false-positive infrastructure pauses.

use std::sync::LazyLock;

use regex::Regex;

use crate::ipc::{OracleExitStatus, OracleResult, OracleSpawnError};
use crate::model::{InfraFaultKind, OracleKind};

/// Classifies a provider/transport error string into an [`InfraFaultKind`].
///
/// Precedence ensures fatal authentication errors (`AuthRequired`) and explicit
/// gateway/RPC timeouts (`Timeout`, including HTTP 504) are never masked by
/// generic service-unavailability codes.
#[must_use]
pub fn classify_infra_fault(text: &str) -> Option<InfraFaultKind> {
    if regex_matches(&INFRA_AUTH_RE, text) {
        return Some(InfraFaultKind::AuthRequired);
    }
    if regex_matches(&INFRA_TIMEOUT_RE, text) {
        return Some(InfraFaultKind::Timeout);
    }
    if regex_matches(&INFRA_RATE_LIMIT_RE, text) {
        return Some(InfraFaultKind::RateLimited);
    }
    if regex_matches(&INFRA_UNAVAILABLE_RE, text) {
        return Some(InfraFaultKind::ServiceUnavailable);
    }
    if regex_matches(&INFRA_EMPTY_RE, text) {
        return Some(InfraFaultKind::EmptyResponse);
    }
    None
}

/// Returns a diagnostic detail when `result` indicates an unavailable oracle environment
/// (missing/unexecutable binary or unreachable Nix daemon socket) rather than a code failure.
#[must_use]
pub fn oracle_unavailable_detail(result: &OracleResult) -> Option<String> {
    if let OracleExitStatus::SpawnFailed {
        spawn_error: Some(spawn_error),
        ..
    } = &result.status
    {
        let reason = match spawn_error {
            OracleSpawnError::NotFound => "executable not found",
            OracleSpawnError::PermissionDenied => "permission denied executing oracle",
        };
        let detail = result.stderr.trim();
        return Some(if detail.is_empty() {
            format!("oracle `{}` unavailable ({reason})", result.command_name)
        } else {
            format!(
                "oracle `{}` unavailable ({reason}): {detail}",
                result.command_name
            )
        });
    }
    if result.kind == OracleKind::NixFlakeCheck
        && !result.status.is_success()
        && regex_matches(&NIX_DAEMON_SOCKET_RE, &result.stderr)
    {
        return Some(format!(
            "oracle `{}` unavailable (Nix daemon socket unreachable): {}",
            result.command_name,
            result.stderr.trim()
        ));
    }
    None
}

static INFRA_AUTH_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:\bUNAUTHENTICATED\b|\bHTTP(?:/\d(?:\.\d)?)?\s+401\b|\bstatus(?:_?code|Code)?["']?\s*[:=\s]+\s*401\b)"#,
    )
});
static INFRA_TIMEOUT_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:\b(?:DEADLINE_EXCEEDED|GATEWAY\s+TIMEOUT|BUDGET_EXCEEDED|504\s+GATEWAY\s+TIMEOUT)\b|\bHTTP(?:/\d(?:\.\d)?)?\s+504\b|\bstatus(?:_?code|Code)?["']?\s*[:=\s]+\s*504\b)"#,
    )
});
static INFRA_RATE_LIMIT_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:\b(?:RESOURCE_EXHAUSTED|TOO\s+MANY\s+REQUESTS|429\s+TOO\s+MANY)\b|\bHTTP(?:/\d(?:\.\d)?)?\s+429\b|\bstatus(?:_?code|Code)?["']?\s*[:=\s]+\s*429\b)"#,
    )
});
static INFRA_UNAVAILABLE_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:\b(?:SERVICE\s+UNAVAILABLE|BAD\s+GATEWAY|50[23]\s+(?:BAD\s+GATEWAY|SERVICE\s+UNAVAILABLE))\b|\bHTTP(?:/\d(?:\.\d)?)?\s+50[23]\b|\bstatus(?:_?code|Code)?["']?\s*[:=\s]+\s*50[23]\b|\b(?:status(?:_?code)?|code)["']?\s*[:=]\s*["']?UNAVAILABLE\b|\bStatusCode\.UNAVAILABLE\b|\b14\s+(?-i:UNAVAILABLE)\b)"#,
    )
});
static INFRA_EMPTY_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"(?i)\bEMPTY\s+HTTP(?:/\d(?:\.\d)?)?\s+200\b"));
static NIX_DAEMON_SOCKET_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*error:\s+cannot connect to socket at '[^']*daemon-socket[^']*'")
});

fn regex_matches(cell: &LazyLock<Result<Regex, regex::Error>>, text: &str) -> bool {
    cell.as_ref().is_ok_and(|regex| regex.is_match(text))
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("failed at line 429 in main.rs", None)]
    #[case("listening on port 5030", None)]
    #[case("feature unavailable on Linux", None)]
    #[case("rate_limit_config missing", None)]
    #[case("expected empty response in test", None)]
    #[case("HTTP 429 RESOURCE_EXHAUSTED", Some(InfraFaultKind::RateLimited))]
    #[case(r#"{"status": 429}"#, Some(InfraFaultKind::RateLimited))]
    #[case("status_code=401", Some(InfraFaultKind::AuthRequired))]
    #[case("UNAUTHENTICATED: session expired", Some(InfraFaultKind::AuthRequired))]
    #[case(
        "HTTP/2 503 Service Unavailable",
        Some(InfraFaultKind::ServiceUnavailable)
    )]
    #[case("statusCode: 502", Some(InfraFaultKind::ServiceUnavailable))]
    #[case(
        r#"{"error":{"code":503,"status":"UNAVAILABLE"}}"#,
        Some(InfraFaultKind::ServiceUnavailable)
    )]
    #[case(
        "rpc error: code = Unavailable",
        Some(InfraFaultKind::ServiceUnavailable)
    )]
    #[case("status: Unavailable", Some(InfraFaultKind::ServiceUnavailable))]
    #[case(
        r#"{"status_code": "UNAVAILABLE"}"#,
        Some(InfraFaultKind::ServiceUnavailable)
    )]
    #[case(
        "code = StatusCode.UNAVAILABLE",
        Some(InfraFaultKind::ServiceUnavailable)
    )]
    #[case(
        "14 UNAVAILABLE: upstream reset",
        Some(InfraFaultKind::ServiceUnavailable)
    )]
    #[case("14 unavailable items remaining", None)]
    #[case("HTTP/1.1 504 Gateway Timeout", Some(InfraFaultKind::Timeout))]
    #[case(
        "DEADLINE_EXCEEDED: service unavailable",
        Some(InfraFaultKind::Timeout)
    )]
    #[case("empty HTTP 200 payload", Some(InfraFaultKind::EmptyResponse))]
    fn classifies_structured_faults_without_prose_false_positives(
        #[case] input: &str,
        #[case] expected: Option<InfraFaultKind>,
    ) {
        assert_eq!(classify_infra_fault(input), expected);
    }

    #[test]
    fn oracle_unavailable_detects_spawn_errors_and_nix_daemon_socket_only() {
        let missing = OracleResult {
            command_name: String::from("pytest"),
            status: OracleExitStatus::SpawnFailed {
                message: String::from("No such file"),
                spawn_error: Some(OracleSpawnError::NotFound),
            },
            stdout: String::new(),
            stderr: String::from("No such file"),
            truncated: false,
            kind: OracleKind::Pytest,
        };
        let nix_socket = OracleResult {
            command_name: String::from("nix-flake-check"),
            status: OracleExitStatus::Exited { code: 1 },
            stdout: String::new(),
            stderr: String::from(
                "       error: cannot connect to socket at '/nix/var/nix/daemon-socket/socket': No such file or directory\n",
            ),
            truncated: false,
            kind: OracleKind::NixFlakeCheck,
        };
        let rust_unrelated = OracleResult {
            kind: OracleKind::RustTest,
            ..nix_socket.clone()
        };
        assert!(oracle_unavailable_detail(&missing).is_some());
        assert!(oracle_unavailable_detail(&nix_socket).is_some());
        assert_eq!(oracle_unavailable_detail(&rust_unrelated), None);
        assert!(!InfraFaultKind::OracleUnavailable.is_retryable());
    }
}
