use std::path::{Path, PathBuf};
use std::process::Command;

use super::push::push_mirror;
use super::*;

#[test]
fn mirror_names_carry_the_namespace_and_the_suffix() {
    assert_eq!(mirror_name("acme", "site").unwrap(), "acme-site-mirror");
    assert_eq!(
        mirror_name("my_team", "web.app").unwrap(),
        "my_team-web.app-mirror"
    );
}

#[test]
fn mirror_names_are_refused_when_github_would_refuse_them() {
    let long_repo = "a".repeat(100);
    assert!(
        mirror_name("acme", &long_repo).is_err(),
        "over 100 characters"
    );
    assert!(
        mirror_name("ácme", "site").is_err(),
        "non-ASCII letters are not valid GitHub names"
    );
    assert!(
        mirror_name("acme", "a b").is_err(),
        "spaces are not allowed"
    );
}

#[test]
fn github_names_reject_empty_and_hidden_values() {
    assert!(is_github_name("octo-cat"));
    assert!(!is_github_name(""));
    assert!(!is_github_name(".hidden"));
    assert!(!is_github_name("../escape"));
}

#[test]
fn the_token_is_removed_from_messages() {
    assert_eq!(
        redact("rejected token ghp_123 today", "ghp_123"),
        "rejected token [token] today"
    );
    assert_eq!(redact("unchanged", ""), "unchanged");
}

/// Runs `git` in `dir` with a fixed identity, and returns its trimmed stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn refs_of(bare: &Path) -> Vec<String> {
    git(bare, &["for-each-ref", "--format=%(refname)"])
        .lines()
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn push_copies_branches_and_tags_but_not_pull_refs_and_prunes_deletions() {
    let base: PathBuf =
        std::env::temp_dir().join(format!("twig-mirror-push-{}", uuid::Uuid::new_v4()));
    let source = base.join("source.git");
    let remote = base.join("remote");
    let target = remote.join("octo").join("acme-site-mirror.git");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    git(&source, &["init", "--bare", "--initial-branch", "main"]);
    git(
        target.parent().unwrap(),
        &["init", "--bare", "acme-site-mirror.git"],
    );

    let work = base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--initial-branch", "main"]);
    std::fs::write(work.join("README.md"), "hello\n").unwrap();
    git(&work, &["add", "README.md"]);
    git(&work, &["commit", "-m", "first"]);
    git(&work, &["tag", "v1"]);
    let source_path = source.to_str().unwrap();
    git(
        &work,
        &[
            "push",
            source_path,
            "HEAD:refs/heads/main",
            "HEAD:refs/heads/old",
        ],
    );
    git(&work, &["push", source_path, "refs/tags/v1"]);
    git(&work, &["push", source_path, "HEAD:refs/pull/1/head"]);

    push_mirror(
        &source,
        remote.to_str().unwrap(),
        "octo",
        "acme-site-mirror",
        "token-value",
    )
    .await
    .expect("first mirror push");

    let mirrored = refs_of(&target);
    assert!(
        mirrored.contains(&"refs/heads/main".to_string()),
        "{mirrored:?}"
    );
    assert!(
        mirrored.contains(&"refs/heads/old".to_string()),
        "{mirrored:?}"
    );
    assert!(
        mirrored.contains(&"refs/tags/v1".to_string()),
        "{mirrored:?}"
    );
    assert!(
        !mirrored.iter().any(|name| name.starts_with("refs/pull/")),
        "pull request refs are Twig's own and are never mirrored: {mirrored:?}"
    );

    git(&source, &["update-ref", "-d", "refs/heads/old"]);
    push_mirror(
        &source,
        remote.to_str().unwrap(),
        "octo",
        "acme-site-mirror",
        "token-value",
    )
    .await
    .expect("second mirror push");
    let mirrored = refs_of(&target);
    assert!(
        !mirrored.contains(&"refs/heads/old".to_string()),
        "a branch deleted in Twig is pruned from the mirror: {mirrored:?}"
    );
    assert!(mirrored.contains(&"refs/heads/main".to_string()));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn progress_counts_a_job_and_starts_again_once_it_has_ended() {
    let mut progress = Progress::EMPTY;
    progress.start(2);
    assert!(progress.is_running());
    progress.record(&Outcome::Mirrored {
        github_repo: "octo/acme-site-mirror".to_string(),
    });
    progress.record(&Outcome::Failed("boom".to_string()));
    progress.finish();

    assert!(!progress.is_running());
    assert_eq!(progress.total, 2);
    assert_eq!(progress.done, 2);
    assert_eq!(progress.mirrored, 1);
    assert_eq!(progress.failed, 1);
    assert_eq!(progress.skipped, 0);

    progress.start(3);
    assert_eq!((progress.total, progress.done, progress.failed), (3, 0, 0));
}

#[test]
fn overlapping_jobs_share_one_count_until_the_last_one_ends() {
    let mut progress = Progress::EMPTY;
    progress.start(2);
    progress.start(3);
    assert_eq!(progress.total, 5);
    progress.finish();
    assert!(progress.is_running(), "one job is still running");
    progress.record(&Outcome::Skipped("mirroring is off for this repository"));
    progress.finish();
    assert!(!progress.is_running());
    assert_eq!((progress.total, progress.done, progress.skipped), (5, 1, 1));
}
