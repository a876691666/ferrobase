//! `sendmail` transport used when SMTP is disabled.
//!
//! PocketBase falls back to the local `sendmail` command when
//! `settings.smtp.enabled` is false (`core/base.go` `NewMailClient`). This port
//! mirrors that behaviour: the executable is resolved lazily on send and a
//! missing binary produces the same raw error text as Go
//! (`failed to locate a sendmail executable path`).

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::error::{JobsError, Result};
use crate::mailer::Mailer;
use crate::mailer::message::Message;
use crate::mailer::smtp::build_lettre_message;

/// Sends messages by piping a MIME body into `sendmail -i -t`.
///
/// This is PocketBase's development fallback and is intentionally only used
/// when SMTP is not enabled.
#[derive(Debug, Clone, Default)]
pub struct SendmailMailer {
    /// Optional explicit binary path; when `None` the usual locations and
    /// `$PATH` are searched.
    path: Option<PathBuf>,
}

impl SendmailMailer {
    /// Creates a mailer that resolves `sendmail` on every send.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a mailer pinned to an explicit executable path.
    ///
    /// Passing a non-existent path makes [`Mailer::send`] fail with Go's
    /// "failed to locate a sendmail executable path" error. This is primarily
    /// useful for tests and for deployments with a custom binary.
    #[must_use]
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
        }
    }

    /// Returns the executable that would be used, or `None` when unavailable.
    #[must_use]
    pub fn resolve_executable(&self) -> Option<PathBuf> {
        if let Some(path) = &self.path {
            return is_executable(path).then(|| path.clone());
        }

        for candidate in ["/usr/sbin/sendmail", "/usr/bin/sendmail"] {
            let path = PathBuf::from(candidate);
            if is_executable(&path) {
                return Some(path);
            }
        }

        find_in_path("sendmail")
    }
}

#[async_trait]
impl Mailer for SendmailMailer {
    async fn send(&self, message: &Message) -> Result<()> {
        let built = build_lettre_message(message)?;
        let executable = self.resolve_executable().ok_or_else(|| {
            JobsError::Mail("failed to locate a sendmail executable path".to_string())
        })?;

        let mut child = Command::new(&executable)
            .args(["-i", "-t"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(JobsError::mail)?;

        let Some(mut stdin) = child.stdin.take() else {
            return Err(JobsError::Mail(
                "failed to open the sendmail stdin pipe".to_string(),
            ));
        };
        stdin
            .write_all(&built.formatted())
            .await
            .map_err(JobsError::mail)?;
        drop(stdin);

        let output = child.wait_with_output().await.map_err(JobsError::mail)?;
        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        Err(JobsError::Mail(if stderr.is_empty() {
            format!("sendmail exited with {}", output.status)
        } else {
            format!("sendmail: {stderr}")
        }))
    }

    fn name(&self) -> &'static str {
        "sendmail"
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let paths: OsString = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &std::path::Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_message() -> Message {
        Message::new()
            .with_from(("Support", "support@example.com"))
            .with_to("user@example.com")
            .with_subject("Hello")
            .with_html("<p>Body</p>")
    }

    #[tokio::test]
    async fn missing_executable_matches_go_error() {
        let mailer = SendmailMailer::with_path("/definitely/not/a/sendmail/binary");
        assert!(mailer.resolve_executable().is_none());

        let error = mailer.send(&sample_message()).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "mail error: failed to locate a sendmail executable path"
        );
    }

    #[test]
    fn explicit_existing_path_is_used() {
        let executable = std::env::current_exe().expect("test executable");
        let mailer = SendmailMailer::with_path(executable.clone());
        assert_eq!(mailer.resolve_executable(), Some(executable));
        assert_eq!(mailer.name(), "sendmail");
    }
}
