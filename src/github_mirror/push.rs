//! The git push that copies a repository's branches and tags to its GitHub mirror.

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use tokio::process::Command;

const PUSH_TIMEOUT: Duration = Duration::from_mins(10);
/// Longest git error kept in a message, in characters. The start of git's output names the failure.
const MAX_ERROR_CHARS: usize = 2000;

/// Pushes every branch and tag of the bare repository at `git_dir` to
/// `{git_base}/{owner}/{name}.git`, and deletes mirror refs that no longer exist
/// locally. Pull request refs are Twig's own and are never sent.
///
/// The token travels in the environment as an HTTP header, so it does not appear in
/// the process list, the remote URL, or git's own output.
pub async fn push_mirror(
    git_dir: &Path,
    git_base: &str,
    owner: &str,
    name: &str,
    token: &str,
) -> Result<(), String> {
    let git_base = git_base.trim_end_matches('/');
    let remote = format!("{git_base}/{owner}/{name}.git");
    let credentials =
        base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));

    let mut command = Command::new("git");
    command
        .arg("--git-dir")
        .arg(git_dir)
        .args(["push", "--prune", "--quiet"])
        .arg(&remote)
        .arg("+refs/heads/*:refs/heads/*")
        .arg("+refs/tags/*:refs/tags/*")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("http.{git_base}/.extraHeader"))
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("Authorization: Basic {credentials}"),
        )
        .kill_on_drop(true);

    let output = tokio::time::timeout(PUSH_TIMEOUT, command.output())
        .await
        .map_err(|_| "The push to GitHub timed out".to_string())?
        .map_err(|error| format!("Failed to run git: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    let stderr: String = stderr.chars().take(MAX_ERROR_CHARS).collect();
    Err(format!("git push to GitHub failed: {stderr}"))
}
