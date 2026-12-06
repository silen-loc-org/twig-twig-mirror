//! Mirrors public repositories to GitHub. Once a push is accepted, the server pushes
//! the repository's branches and tags to a GitHub repository named
//! `{namespace}-{repo}-mirror` under the owner the admin chose for it: the account
//! that owns the saved token, unless another account or organization was picked. The
//! push runs in the background, one mirror at a time, and never delays the push
//! response. Private repositories are never mirrored. The module also removes mirrors,
//! and sets and deletes the Actions secrets of a mirror.

use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};

use actix_web::web;
use tokio::sync::Semaphore;

use crate::config::{self, GithubEndpoints};
use crate::db::{
    Database,
    github_mirror::{MirrorAttempt, MirrorSettings},
};
use crate::git::bare::{RepoHandle, get_repos_with_info, is_repo_private};

mod api;
mod push;
mod secrets;
#[cfg(test)]
mod tests;

pub use api::{GitHubApi, SecretSummary};

/// Appended to the namespace and repository name to form the GitHub repository name.
pub const MIRROR_SUFFIX: &str = "-mirror";
/// GitHub's limit on repository names.
const GITHUB_NAME_LIMIT: usize = 100;
/// Sent when an owner name is not one GitHub accepts.
const OWNER_NAME_MESSAGE: &str =
    "Choose an account or organization name of letters, digits, hyphens, underscores and dots.";
/// Sent when a mirror is managed before a token is saved.
const NO_TOKEN_MESSAGE: &str = "Save a GitHub token on the GitHub page before managing mirrors.";

/// What one mirror attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No token is saved, so nothing is mirrored.
    NotConfigured,
    /// The repository was not mirrored, for the stated reason.
    Skipped(&'static str),
    /// The repository was pushed to this GitHub repository.
    Mirrored { github_repo: String },
    /// The attempt failed. The result is recorded for the admin page.
    Failed(String),
}

/// Mirror attempts run one at a time, so a burst of pushes does not open many
/// GitHub connections or git processes at once.
static LANE: OnceLock<Semaphore> = OnceLock::new();

fn lane() -> &'static Semaphore {
    LANE.get_or_init(|| Semaphore::new(1))
}

/// How far the bulk mirror jobs have got, shown on the GitHub page. Kept in memory, so
/// it starts again when the server restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    /// Bulk jobs still running.
    running: usize,
    /// Repositories queued by the jobs since none was running.
    pub total: usize,
    /// Repositories whose attempt has finished.
    pub done: usize,
    pub mirrored: usize,
    pub failed: usize,
    /// Repositories whose attempt was not made, such as those whose mirror is off.
    pub skipped: usize,
}

impl Progress {
    const EMPTY: Self = Self {
        running: 0,
        total: 0,
        done: 0,
        mirrored: 0,
        failed: 0,
        skipped: 0,
    };

    /// Whether a bulk job is still running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running > 0
    }

    /// Adds a job of `count` repositories. Jobs that overlap share one count, and a new
    /// count starts once none is running.
    fn start(&mut self, count: usize) {
        if self.running == 0 {
            *self = Self::EMPTY;
        }
        self.running += 1;
        self.total += count;
    }

    fn record(&mut self, outcome: &Outcome) {
        self.done += 1;
        match outcome {
            Outcome::Mirrored { .. } => self.mirrored += 1,
            Outcome::Failed(_) => self.failed += 1,
            Outcome::NotConfigured | Outcome::Skipped(_) => self.skipped += 1,
        }
    }

    fn finish(&mut self) {
        self.running = self.running.saturating_sub(1);
    }
}

static PROGRESS: Mutex<Progress> = Mutex::new(Progress::EMPTY);

fn with_progress<T>(change: impl FnOnce(&mut Progress) -> T) -> T {
    let mut progress = PROGRESS.lock().unwrap_or_else(PoisonError::into_inner);
    change(&mut progress)
}

/// The progress of the bulk mirror jobs.
pub fn progress() -> Progress {
    with_progress(|progress| progress.clone())
}

/// Marks a bulk job as finished when dropped, also when it stops early.
struct JobGuard;

impl Drop for JobGuard {
    fn drop(&mut self) {
        with_progress(Progress::finish);
    }
}

/// Starts a mirror of a repository that a push just updated. The push response does
/// not wait for it.
pub fn queue_after_push(
    server: web::Data<config::Server>,
    db: Database,
    namespace: String,
    repo: String,
) {
    actix_web::rt::spawn(async move {
        let Ok(_slot) = lane().acquire().await else {
            return;
        };
        mirror_and_log(&db, &server, &namespace, &repo).await;
    });
}

/// A public repository, which is the only kind that is mirrored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicRepo {
    pub namespace: String,
    pub repo: String,
    /// The repository's stable ID, which its mirror choices are saved under.
    pub repo_id: String,
}

/// Lists every public repository on the server. Private repositories are left out. A
/// repository whose ID cannot be read is left out too, and logged.
///
/// # Errors
///
/// Returns an error when the namespaces cannot be read from the database.
pub async fn public_repositories(
    db: &Database,
    project_root: &str,
) -> Result<Vec<PublicRepo>, String> {
    let namespaces = db.get_all_namespaces_with_owners().await?;
    let root = project_root.to_string();
    tokio::task::spawn_blocking(move || {
        let mut repos: Vec<PublicRepo> = namespaces
            .into_iter()
            .flat_map(|(namespace, _owner)| {
                get_repos_with_info(&root, &namespace.name)
                    .into_iter()
                    .filter(|repo| !repo.is_private)
                    .filter_map(
                        |repo| match repo_id_at(&root, &namespace.name, &repo.name) {
                            Ok(repo_id) => Some(PublicRepo {
                                namespace: namespace.name.clone(),
                                repo: repo.name,
                                repo_id,
                            }),
                            Err(error) => {
                                log::error!(
                                    "Skipping {}/{} in the GitHub mirror list: {error}",
                                    namespace.name,
                                    repo.name
                                );
                                None
                            }
                        },
                    )
                    .collect::<Vec<_>>()
            })
            .collect();
        repos.sort_by(|left, right| {
            (&left.namespace, &left.repo).cmp(&(&right.namespace, &right.repo))
        });
        repos
    })
    .await
    .map_err(|error| format!("Failed to list repositories: {error}"))
}

/// Mirrors every public repository on the server, one after another, in the
/// background. Returns how many were queued. Private repositories are left out, and
/// so are those whose mirror is off.
pub async fn queue_all(server: web::Data<config::Server>, db: Database) -> Result<usize, String> {
    let repos = public_repositories(&db, server.project_root()).await?;

    let queued = repos.len();
    with_progress(|progress| progress.start(queued));
    actix_web::rt::spawn(async move {
        let _job = JobGuard;
        for PublicRepo {
            namespace, repo, ..
        } in repos
        {
            let Ok(_slot) = lane().acquire().await else {
                return;
            };
            let outcome = mirror_and_log(&db, &server, &namespace, &repo).await;
            with_progress(|progress| progress.record(&outcome));
        }
    });
    Ok(queued)
}

/// Whether `namespace/repo` is a public repository on this server. A missing or
/// private repository is not.
pub async fn is_public_repo(project_root: &str, namespace: &str, repo: &str) -> bool {
    let (root, namespace, repo) = (
        project_root.to_string(),
        namespace.to_string(),
        repo.to_string(),
    );
    tokio::task::spawn_blocking(move || {
        if crate::git::reserved::validate_repo_name(&repo).is_err() {
            return false;
        }
        let exists = crate::git::repo::checked_namespace_path(Path::new(&root), &namespace)
            .is_ok_and(|directory| directory.join(&repo).is_dir());
        exists && !is_repo_private(&root, &namespace, &repo)
    })
    .await
    .unwrap_or(false)
}

/// The stable ID of an existing repository. It is created on first use.
///
/// # Errors
///
/// Returns an error when the repository does not exist or cannot be opened.
pub async fn repo_id_of(project_root: &str, namespace: &str, repo: &str) -> Result<String, String> {
    let (root, namespace, repo) = (
        project_root.to_string(),
        namespace.to_string(),
        repo.to_string(),
    );
    tokio::task::spawn_blocking(move || repo_id_at(&root, &namespace, &repo))
        .await
        .map_err(|error| format!("Failed to read the repository: {error}"))?
}

fn repo_id_at(project_root: &str, namespace: &str, repo: &str) -> Result<String, String> {
    crate::git::reserved::validate_repo_name(repo)?;
    let bare_path =
        crate::git::repo::checked_namespace_path(Path::new(project_root), namespace)?.join(repo);
    if !bare_path.is_dir() {
        return Err(format!("{namespace}/{repo} does not exist"));
    }
    RepoHandle::open(project_root, namespace, repo)
        .map_err(|error| format!("Failed to open the repository: {error}"))?
        .repo_id()
        .map_err(|error| format!("Failed to read the repository ID: {error}"))
}

/// The GitHub accounts and organizations a mirror can be pushed to.
pub struct OwnerChoices {
    /// The token's own account, which is the default.
    pub account: String,
    /// Organizations the token can see. Empty when they could not be listed.
    pub organizations: Vec<String>,
    /// Why the organizations could not be listed, when they could not.
    pub organizations_error: Option<String>,
}

/// The owners a mirror can be pushed to, with the token's account first.
///
/// # Errors
///
/// Returns an error when no token is saved or the token cannot be read. A failure to
/// list the organizations is reported in the result, so the account can still be used.
pub async fn owner_choices(
    endpoints: &GithubEndpoints,
    db: &Database,
) -> Result<OwnerChoices, String> {
    let settings = token_settings(db).await?;
    let (organizations, organizations_error) = match GitHubApi::new(&endpoints.api) {
        Ok(api) => match api.list_organizations(&settings.token).await {
            Ok(list) => (list, None),
            Err(error) => (Vec::new(), Some(redact(&error, &settings.token))),
        },
        Err(error) => (Vec::new(), Some(error)),
    };
    Ok(OwnerChoices {
        account: settings.login,
        organizations,
        organizations_error,
    })
}

/// Chooses the GitHub account or organization that a repository's mirror is pushed to.
/// The account itself is stored as the default. An existing mirror is not moved, so
/// the next push creates the mirror under the new owner.
///
/// # Errors
///
/// Returns an error when the owner name is not one GitHub accepts, or the repository
/// does not exist.
pub async fn set_mirror_owner(
    db: &Database,
    project_root: &str,
    namespace: &str,
    repo: &str,
    owner: &str,
) -> Result<String, String> {
    if !is_github_name(owner) {
        return Err(OWNER_NAME_MESSAGE.to_string());
    }
    let settings = token_settings(db).await?;
    let repo_id = repo_id_of(project_root, namespace, repo).await?;
    let owner = if owner.eq_ignore_ascii_case(&settings.login) {
        None
    } else {
        Some(owner.to_string())
    };
    let mut saved = db.github_mirror_repo_settings(&repo_id).await?;
    saved.owner.clone_from(&owner);
    db.save_github_mirror_repo_settings(&repo_id, &saved)
        .await?;
    log::info!(
        "GitHub mirror of {namespace}/{repo} now goes to {}",
        owner.as_deref().unwrap_or(&settings.login)
    );
    Ok(owner.unwrap_or(settings.login))
}

/// Chooses the owner of every public repository's mirror at once. Mirrors that are off
/// keep the owner for when they are turned on. Mirrors already on the previous owner are
/// not deleted. Returns the owner, and how many repositories were set.
///
/// # Errors
///
/// Returns an error when the owner name is not one GitHub accepts, or no token is saved.
pub async fn set_owner_on_all_mirrors(
    db: &Database,
    project_root: &str,
    owner: &str,
) -> Result<(String, usize), String> {
    if !is_github_name(owner) {
        return Err(OWNER_NAME_MESSAGE.to_string());
    }
    let settings = token_settings(db).await?;
    let chosen = if owner.eq_ignore_ascii_case(&settings.login) {
        None
    } else {
        Some(owner.to_string())
    };
    let repos = public_repositories(db, project_root).await?;
    for repo in &repos {
        let mut saved = db.github_mirror_repo_settings(&repo.repo_id).await?;
        saved.owner.clone_from(&chosen);
        db.save_github_mirror_repo_settings(&repo.repo_id, &saved)
            .await?;
    }
    log::info!(
        "GitHub mirror owner set to {} on {} repositories",
        chosen.as_deref().unwrap_or(&settings.login),
        repos.len()
    );
    Ok((chosen.unwrap_or(settings.login), repos.len()))
}

/// Turns a repository's mirror on again, after it was removed. The mirror is created on
/// the next push, or as soon as the caller queues one.
///
/// # Errors
///
/// Returns an error when no token is saved or the repository does not exist.
pub async fn turn_on_mirror(
    db: &Database,
    project_root: &str,
    namespace: &str,
    repo: &str,
) -> Result<(), String> {
    token_settings(db).await?;
    let repo_id = repo_id_of(project_root, namespace, repo).await?;
    let mut saved = db.github_mirror_repo_settings(&repo_id).await?;
    saved.enabled = true;
    db.save_github_mirror_repo_settings(&repo_id, &saved)
        .await?;
    log::info!("GitHub mirror of {namespace}/{repo} turned on");
    Ok(())
}

/// Removes a repository's mirror. The GitHub repository Twig last pushed to is deleted,
/// and mirroring of the repository is turned off, so the next push does not create the
/// mirror again. Nothing changes when GitHub refuses the deletion.
///
/// Returns `owner/name` of the deleted GitHub repository, or `None` when there was no
/// mirror on GitHub to delete.
///
/// # Errors
///
/// Returns an error when no token is saved, the repository does not exist, or GitHub
/// refuses the deletion.
pub async fn remove_mirror(
    endpoints: &GithubEndpoints,
    db: &Database,
    project_root: &str,
    namespace: &str,
    repo: &str,
) -> Result<Option<String>, String> {
    let settings = token_settings(db).await?;
    let repo_id = repo_id_of(project_root, namespace, repo).await?;
    let mut saved = db.github_mirror_repo_settings(&repo_id).await?;
    let last = db.github_mirror_result(&repo_id).await?;

    // Only the repository Twig last pushed to is deleted. Nothing else is touched, so a
    // repository that happens to share the name on GitHub is left alone when Twig did
    // not push to it.
    let deleted = match last {
        Some(last) if !last.github_repo.is_empty() => {
            let owner = if last.github_owner.is_empty() {
                settings.login.clone()
            } else {
                last.github_owner.clone()
            };
            let api = GitHubApi::new(&endpoints.api)?;
            let existed = api
                .delete_repo(&settings.token, &owner, &last.github_repo)
                .await
                .map_err(|error| redact(&error, &settings.token))?;
            existed.then(|| format!("{owner}/{}", last.github_repo))
        }
        _ => None,
    };

    saved.enabled = false;
    db.save_github_mirror_repo_settings(&repo_id, &saved)
        .await?;
    db.delete_github_mirror_result(&repo_id).await?;
    match &deleted {
        Some(github_repo) => {
            log::info!("Removed GitHub mirror {github_repo} of {namespace}/{repo}");
        }
        None => {
            log::info!("GitHub mirror of {namespace}/{repo} was turned off; none was on GitHub");
        }
    }
    Ok(deleted)
}

/// The secrets of a mirror repository, and the GitHub repository they belong to.
pub struct MirrorSecrets {
    /// `owner/name` of the GitHub repository.
    pub target: String,
    pub secrets: Vec<SecretSummary>,
}

/// Lists the Actions secret names of a repository's mirror, read with the shared token.
///
/// # Errors
///
/// Returns an error when no shared token is saved, or GitHub refuses the request.
pub async fn list_mirror_secrets(
    endpoints: &GithubEndpoints,
    db: &Database,
    project_root: &str,
    namespace: &str,
    repo: &str,
) -> Result<MirrorSecrets, String> {
    let target = MirrorTarget::load(endpoints, db, project_root, namespace, repo).await?;
    let secrets = target
        .api
        .list_secrets(&target.token, &target.owner, &target.name)
        .await?;
    Ok(MirrorSecrets {
        target: target.label(),
        secrets,
    })
}

/// The outcome of setting one secret on one public repository's mirror.
pub struct MirrorSecretResult {
    pub repo: PublicRepo,
    /// `owner/name` of the GitHub repository on success, or the reason it failed.
    pub result: Result<String, String>,
}

/// The result of setting a secret on every mirror that is on.
pub struct SecretOnAllMirrors {
    /// One result per mirror that is on, in the order the repositories are listed.
    pub results: Vec<MirrorSecretResult>,
    /// How many repositories were left out because their mirror is off.
    pub off: usize,
}

/// Creates or replaces a secret on every mirror that is on, one mirror after another.
/// Each value is sealed to that mirror's own key. A mirror that fails does not stop the
/// others, so each result is returned. Mirrors that are off are left out and counted.
///
/// The name, the value and the saved token are checked once up front, so a refusal
/// there is one error rather than one per mirror.
///
/// # Errors
///
/// Returns an error when the name or value is refused, no shared token is saved, or the
/// repositories cannot be listed. Errors for individual mirrors are in the results.
pub async fn set_secret_on_all_mirrors(
    endpoints: &GithubEndpoints,
    db: &Database,
    project_root: &str,
    secret: &str,
    value: &str,
) -> Result<SecretOnAllMirrors, String> {
    check_secret(secret, value)?;
    token_settings(db).await?;

    let mut results = Vec::new();
    let mut off = 0;
    for repo in public_repositories(db, project_root).await? {
        if !db.github_mirror_repo_settings(&repo.repo_id).await?.enabled {
            off += 1;
            continue;
        }
        let result = set_mirror_secret(
            endpoints,
            db,
            project_root,
            &repo.namespace,
            &repo.repo,
            secret,
            value,
        )
        .await;
        results.push(MirrorSecretResult { repo, result });
    }
    Ok(SecretOnAllMirrors { results, off })
}

/// Creates or replaces a secret on a repository's mirror. The value is sealed to the
/// mirror's key before it is sent, and is never logged. Returns the GitHub repository.
///
/// # Errors
///
/// Returns an error when the name or value is refused, no shared token is saved, or
/// GitHub refuses the request.
pub async fn set_mirror_secret(
    endpoints: &GithubEndpoints,
    db: &Database,
    project_root: &str,
    namespace: &str,
    repo: &str,
    secret: &str,
    value: &str,
) -> Result<String, String> {
    check_secret(secret, value)?;
    let target = MirrorTarget::load(endpoints, db, project_root, namespace, repo).await?;
    let key = target
        .api
        .public_key(&target.token, &target.owner, &target.name)
        .await?;
    let sealed = secrets::seal_secret(value, &key.key)?;
    target
        .api
        .put_secret(
            &target.token,
            &target.owner,
            &target.name,
            secret,
            &sealed,
            &key.key_id,
        )
        .await?;
    log::info!("Set GitHub secret {secret} on {}", target.label());
    Ok(target.label())
}

/// Deletes a secret from a repository's mirror. Returns the GitHub repository.
///
/// # Errors
///
/// Returns an error when the name is refused, no shared token is saved, or GitHub
/// refuses the request.
pub async fn delete_mirror_secret(
    endpoints: &GithubEndpoints,
    db: &Database,
    project_root: &str,
    namespace: &str,
    repo: &str,
    secret: &str,
) -> Result<String, String> {
    check_secret_name(secret)?;
    let target = MirrorTarget::load(endpoints, db, project_root, namespace, repo).await?;
    target
        .api
        .delete_secret(&target.token, &target.owner, &target.name, secret)
        .await?;
    log::info!("Deleted GitHub secret {secret} from {}", target.label());
    Ok(target.label())
}

fn check_secret(secret: &str, value: &str) -> Result<(), String> {
    check_secret_name(secret)?;
    if value.is_empty() {
        return Err("Enter a value for the secret.".to_string());
    }
    Ok(())
}

fn check_secret_name(secret: &str) -> Result<(), String> {
    if secrets::is_secret_name(secret) {
        Ok(())
    } else {
        Err("A secret name uses only letters, digits and underscores, does not start with a digit, and does not start with GITHUB_.".to_string())
    }
}

/// The saved token, or the message that asks for one.
async fn token_settings(db: &Database) -> Result<MirrorSettings, String> {
    db.github_mirror_settings()
        .await
        .map_err(|error| format!("Failed to read the GitHub token: {error}"))?
        .ok_or_else(|| NO_TOKEN_MESSAGE.to_string())
}

/// The GitHub repository a mirror pushes to, and the shared token that reaches it.
struct MirrorTarget {
    api: GitHubApi,
    token: String,
    owner: String,
    name: String,
}

impl MirrorTarget {
    async fn load(
        endpoints: &GithubEndpoints,
        db: &Database,
        project_root: &str,
        namespace: &str,
        repo: &str,
    ) -> Result<Self, String> {
        let settings = token_settings(db).await?;
        let repo_id = repo_id_of(project_root, namespace, repo).await?;
        let owner = db
            .github_mirror_repo_settings(&repo_id)
            .await?
            .owner
            .unwrap_or(settings.login);
        Ok(Self {
            api: GitHubApi::new(&endpoints.api)?,
            token: settings.token,
            owner,
            name: mirror_name(namespace, repo)?,
        })
    }

    fn label(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

async fn mirror_and_log(
    db: &Database,
    server: &config::Server,
    namespace: &str,
    repo: &str,
) -> Outcome {
    let outcome = mirror_repo(db, server.github(), server.project_root(), namespace, repo).await;
    match &outcome {
        Outcome::Failed(error) => {
            log::error!("GitHub mirror of {namespace}/{repo} failed: {error}");
        }
        Outcome::Mirrored { github_repo } => {
            log::info!("Mirrored {namespace}/{repo} to GitHub as {github_repo}");
        }
        Outcome::NotConfigured | Outcome::Skipped(_) => {}
    }
    outcome
}

/// Mirrors one repository if it is public, its mirror is on, and a token is saved. The
/// outcome of an attempt that reached GitHub is recorded in the database for the admin
/// page.
pub async fn mirror_repo(
    db: &Database,
    endpoints: &GithubEndpoints,
    project_root: &str,
    namespace: &str,
    repo: &str,
) -> Outcome {
    let settings = match db.github_mirror_settings().await {
        Ok(Some(settings)) => settings,
        Ok(None) => return Outcome::NotConfigured,
        Err(error) => return Outcome::Failed(format!("Failed to read the GitHub token: {error}")),
    };

    let inspection = {
        let (root, namespace_owned, repo_owned) = (
            project_root.to_string(),
            namespace.to_string(),
            repo.to_string(),
        );
        tokio::task::spawn_blocking(move || inspect(&root, &namespace_owned, &repo_owned)).await
    };
    let repo_id = match inspection {
        Ok(Ok(Inspection::Public { repo_id })) => repo_id,
        Ok(Ok(Inspection::Missing)) => return Outcome::Skipped("the repository does not exist"),
        Ok(Ok(Inspection::Private)) => return Outcome::Skipped("the repository is private"),
        Ok(Err(error)) => return Outcome::Failed(error),
        Err(error) => return Outcome::Failed(format!("Repository check failed: {error}")),
    };

    let chosen = match db.github_mirror_repo_settings(&repo_id).await {
        Ok(chosen) => chosen,
        Err(error) => {
            return Outcome::Failed(format!("Failed to read the mirror settings: {error}"));
        }
    };
    if !chosen.enabled {
        return Outcome::Skipped("mirroring is off for this repository");
    }
    let owner = chosen.owner.unwrap_or_else(|| settings.login.clone());

    let github_repo = match mirror_name(namespace, repo) {
        Ok(name) => name,
        Err(error) => {
            let attempt = attempt(&repo_id, namespace, repo, &owner, "");
            return record_failure(db, &attempt, error).await;
        }
    };
    let attempt = attempt(&repo_id, namespace, repo, &owner, &github_repo);

    let bare_path =
        match crate::git::repo::checked_namespace_path(Path::new(project_root), namespace) {
            Ok(directory) => directory.join(repo),
            Err(error) => return record_failure(db, &attempt, error).await,
        };

    match publish(endpoints, &settings, &owner, &bare_path, &github_repo).await {
        Ok(()) => {
            if let Err(error) = db.record_github_mirror_result(&attempt, true, "").await {
                log::error!("Failed to record the GitHub mirror result: {error}");
            }
            Outcome::Mirrored { github_repo }
        }
        Err(error) => {
            let error = redact(&error, &settings.token);
            record_failure(db, &attempt, error).await
        }
    }
}

fn attempt<'a>(
    repo_id: &'a str,
    namespace: &'a str,
    repo: &'a str,
    github_owner: &'a str,
    github_repo: &'a str,
) -> MirrorAttempt<'a> {
    MirrorAttempt {
        repo_id,
        namespace,
        repo,
        github_owner,
        github_repo,
    }
}

/// The GitHub repository name for a Twig repository. The namespace is included so
/// two namespaces with a repository of the same name do not share a mirror.
pub fn mirror_name(namespace: &str, repo: &str) -> Result<String, String> {
    let name = format!("{namespace}-{repo}{MIRROR_SUFFIX}");
    if name.len() > GITHUB_NAME_LIMIT {
        return Err(format!(
            "{name} is longer than GitHub's limit of {GITHUB_NAME_LIMIT} characters"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "{name} has characters GitHub does not allow in repository names"
        ));
    }
    Ok(name)
}

/// Whether `name` is a GitHub account or repository name Twig will send.
fn is_github_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= GITHUB_NAME_LIMIT
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Whether a repository is mirrored, read from disk before any network call.
enum Inspection {
    Missing,
    Private,
    Public { repo_id: String },
}

fn inspect(project_root: &str, namespace: &str, repo: &str) -> Result<Inspection, String> {
    crate::git::reserved::validate_repo_name(repo)?;
    let bare_path =
        crate::git::repo::checked_namespace_path(Path::new(project_root), namespace)?.join(repo);
    if !bare_path.is_dir() {
        return Ok(Inspection::Missing);
    }
    if is_repo_private(project_root, namespace, repo) {
        return Ok(Inspection::Private);
    }
    let repo_id = repo_id_at(project_root, namespace, repo)?;
    Ok(Inspection::Public { repo_id })
}

/// Makes sure the GitHub repository exists under `owner`, then pushes the branches and
/// tags.
async fn publish(
    endpoints: &GithubEndpoints,
    settings: &MirrorSettings,
    owner: &str,
    bare_path: &Path,
    github_repo: &str,
) -> Result<(), String> {
    let api = GitHubApi::new(&endpoints.api)?;
    api.ensure_repo(&settings.token, owner, &settings.login, github_repo)
        .await?;
    push::push_mirror(
        bare_path,
        &endpoints.git,
        owner,
        github_repo,
        &settings.token,
    )
    .await
}

async fn record_failure(db: &Database, attempt: &MirrorAttempt<'_>, error: String) -> Outcome {
    if let Err(record_error) = db.record_github_mirror_result(attempt, false, &error).await {
        log::error!("Failed to record the GitHub mirror result: {record_error}");
    }
    Outcome::Failed(error)
}

/// Removes the token from a message before it is logged or shown.
fn redact(message: &str, token: &str) -> String {
    if token.is_empty() {
        message.to_string()
    } else {
        message.replace(token, "[token]")
    }
}
