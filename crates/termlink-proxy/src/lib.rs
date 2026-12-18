//! TermLink command proxy and Codex hook handling.
//!
//! Phase 0 verified the real path: Codex `PreToolUse` hook rewrites a
//! shell command so it runs through the proxy, and `PostToolUse`
//! observes the result. Two compatibility fixes from that experiment
//! are encoded here as pure functions so they stay regression-tested:
//!
//! 1. The rewritten command must propagate the proxy exit code to the
//!    outer shell (`; exit $LASTEXITCODE`), otherwise a non-zero exit
//!    collapses to 1.
//! 2. Hook input must be decoded as UTF-8 explicitly, otherwise
//!    Japanese text in single quotes is mangled.
//!
//! M5 adds the proxy process (`runner`), hook handling (`hook`),
//! deterministic non-destructive registration (`registration`)
//! and Windows job-object containment (`job`).

pub mod core_link;
pub mod hook;
pub mod job;
pub mod json;
pub mod registration;
pub mod runner;

/// Suffix appended to a rewritten command so the outer PowerShell
/// exits with the proxy's exit code.
pub const EXIT_CODE_PROPAGATION_SUFFIX: &str = "; exit $LASTEXITCODE";

/// Append exit-code propagation to a rewritten command.
///
/// Idempotent: a command that already ends with the suffix is returned
/// unchanged.
pub fn with_exit_code_propagation(command: &str) -> String {
    let trimmed = command.trim_end();
    if trimmed.ends_with(EXIT_CODE_PROPAGATION_SUFFIX) {
        return command.to_string();
    }
    format!("{trimmed}{EXIT_CODE_PROPAGATION_SUFFIX}")
}

/// Decode hook input bytes as UTF-8.
///
/// Hook payloads are JSON encoded in UTF-8. Decoding through the
/// system code page mangles Japanese text, so this is explicit and
/// lossy only for genuinely invalid input.
pub fn decode_hook_input(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_exit_code_propagation() {
        assert_eq!(
            with_exit_code_propagation("Write-Output 'hello'"),
            "Write-Output 'hello'; exit $LASTEXITCODE"
        );
    }

    #[test]
    fn exit_code_propagation_is_idempotent() {
        let once = with_exit_code_propagation("exit 3");
        assert_eq!(with_exit_code_propagation(&once), once);
    }

    #[test]
    fn japanese_single_quotes_survive_decoding() {
        let payload = "Write-Output '日本語テスト'".as_bytes();
        assert_eq!(decode_hook_input(payload), "Write-Output '日本語テスト'");
    }
}
