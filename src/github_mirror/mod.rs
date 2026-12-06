//! Mirrors public repositories to GitHub. Once a push is accepted, the server pushes
//! the repository's branches and tags to a GitHub repository named
//! `{namespace}-{repo}-mirror` under the account that owns the saved token. The
//! push runs in the background, one mirror at a time, and never delays the push
//! response. Private repositories are never mirrored. The module also sets and
//! deletes the Actions secrets of a mirror.

use std::path::Path;
use std::sync::OnceLock;

use actix_web::web;
use tokio::sync::Semaphore;

use crate::config::{self, GithubEndpoints};
use crate::db::{Database, github_mirror::MirrorSettings};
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
}

/// Lists every public repository on the server. Private repositories are left out.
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
        namespaces
            .into_iter()
            .flat_map(|(namespace, _owner)| {
                get_repos_with_info(&root, &namespace.name)
                    .into_iter()
                    .filter(|repo| !repo.is_private)
                    .map(move |repo| PublicRepo {
                        namespace: namespace.name.clone(),
                        repo: repo.name,
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|error| format!("Failed to list repositories: {error}"))
}

/// Mirrors every public repository on the server, one after another, in the
/// background. Returns how many were queued. Private repositories are left out.
pub async fn queue_all(server: web::Data<config::Server>, db: Database) -> Result<usize, String> {
    let repos = public_repositories(&db, server.project_root()).await?;

    let queued = repos.len();
    actix_web::rt::spawn(async move {
        for PublicRepo { namespace, repo } in repos {
            let Ok(_slot) = lane().acquire().await else {
                return;
            };
            mirror_and_log(&db, &server, &namespace, &repo).await;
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
    namespace: &str,
    repo: &str,
) -> Result<MirrorSecrets, String> {
    let target = MirrorTarget::load(endpoints, db, namespace, repo).await?;
    let secrets = target
        .api
        .list_secrets(&target.token, &target.owner, &target.name)
        .await?;
    Ok(MirrorSecrets {
        target: target.label(),
        secrets,
    })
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
    namespace: &str,
    repo: &str,
    secret: &str,
    value: &str,
) -> Result<String, String> {
    check_secret_name(secret)?;
    if value.is_empty() {
        return Err("Enter a value for the secret.".to_string());
    }
    let target = MirrorTarget::load(endpoints, db, namespace, repo).await?;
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
    namespace: &str,
    repo: &str,
    secret: &str,
) -> Result<String, String> {
    check_secret_name(secret)?;
    let target = MirrorTarget::load(endpoints, db, namespace, repo).await?;
    target
        .api
        .delete_secret(&target.token, &target.owner, &target.name, secret)
        .await?;
    log::info!("Deleted GitHub secret {secret} from {}", target.label());
    Ok(target.label())
}

fn check_secret_name(secret: &str) -> Result<(), String> {
    if secrets::is_secret_name(secret) {
        Ok(())
    } else {
        Err("A secret name uses only letters, digits and underscores, does not start with a digit, and does not start with GITHUB_.".to_string())
    }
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
        namespace: &str,
        repo: &str,
    ) -> Result<Self, String> {
        let settings = db
            .github_mirror_settings()
            .await
            .map_err(|error| format!("Failed to read the GitHub token: {error}"))?
            .ok_or_else(|| {
                "Save a GitHub token on the GitHub page before managing secrets.".to_string()
            })?;
        Ok(Self {
            api: GitHubApi::new(&endpoints.api)?,
            token: settings.token,
            owner: settings.login,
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

/// Mirrors one repository if it is public and a token is saved. The outcome of an
/// attempt that reached GitHub is recorded in the database for the admin page.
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

    let github_repo = match mirror_name(namespace, repo) {
        Ok(name) => name,
        Err(error) => {
            return record_failure(db, &repo_id, namespace, repo, "", error).await;
        }
    };

    let bare_path =
        match crate::git::repo::checked_namespace_path(Path::new(project_root), namespace) {
            Ok(directory) => directory.join(repo),
            Err(error) => {
                return record_failure(db, &repo_id, namespace, repo, &github_repo, error).await;
            }
        };

    match publish(endpoints, &settings, &bare_path, &github_repo).await {
        Ok(()) => {
            if let Err(error) = db
                .record_github_mirror_result(&repo_id, namespace, repo, &github_repo, true, "")
                .await
            {
                log::error!("Failed to record the GitHub mirror result: {error}");
            }
            Outcome::Mirrored { github_repo }
        }
        Err(error) => {
            let error = redact(&error, &settings.token);
            record_failure(db, &repo_id, namespace, repo, &github_repo, error).await
        }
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
    let handle = RepoHandle::open(project_root, namespace, repo)
        .map_err(|error| format!("Failed to open the repository: {error}"))?;
    let repo_id = handle
        .repo_id()
        .map_err(|error| format!("Failed to read the repository ID: {error}"))?;
    Ok(Inspection::Public { repo_id })
}

/// Makes sure the GitHub repository exists, then pushes the branches and tags.
async fn publish(
    endpoints: &GithubEndpoints,
    settings: &MirrorSettings,
    bare_path: &Path,
    github_repo: &str,
) -> Result<(), String> {
    let api = GitHubApi::new(&endpoints.api)?;
    api.ensure_repo(&settings.token, &settings.login, github_repo)
        .await?;
    push::push_mirror(
        bare_path,
        &endpoints.git,
        &settings.login,
        github_repo,
        &settings.token,
    )
    .await
}

async fn record_failure(
    db: &Database,
    repo_id: &str,
    namespace: &str,
    repo: &str,
    github_repo: &str,
    error: String,
) -> Outcome {
    if let Err(record_error) = db
        .record_github_mirror_result(repo_id, namespace, repo, github_repo, false, &error)
        .await
    {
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
