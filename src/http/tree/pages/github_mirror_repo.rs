//! The page of one public repository, opened by Manage on the GitHub page. It shows the
//! mirror of the repository and the secrets set on that mirror. Each part shows its
//! current state beside the actions on it. The owner is picked from the token's account
//! and the organizations it can see. Removing the mirror deletes it on GitHub and turns
//! mirroring off for the repository, so the next push does not create it again.

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use serde::Deserialize;

use crate::auth::TwigContext;
use crate::config;
use crate::db::github_mirror::{MirrorRepoSettings, MirrorRepoStatus};
use crate::github_mirror::{self, OwnerChoices, SecretSummary, queue_after_push};
use crate::http::view::{render_error, render_layout, render_success};

use super::data::require_admin;
use super::render_tree_hub;

/// A secret's name and, when setting one, its value. Deleting reads only the name.
#[derive(Deserialize)]
pub struct SecretForm {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Deserialize)]
pub struct OwnerForm {
    #[serde(default)]
    pub owner: String,
}

/// The result of the last change to the mirror.
enum MirrorNotice {
    OwnerSaved(String),
    Removed(Option<String>),
    TurnedOn,
    Failed(String),
}

/// The result of the last change to the secrets.
enum SecretNotice {
    Saved { name: String, target: String },
    Deleted { name: String, target: String },
    Failed(String),
}

/// Everything the mirror part of step 3 shows.
struct MirrorPanel {
    namespace: String,
    repo: String,
    /// The token's account, when a token is saved.
    account: Option<String>,
    /// The owner the mirror is pushed to.
    owner: String,
    enabled: bool,
    /// The owners to choose from, when a token is saved.
    owners: Option<OwnerChoices>,
    /// The GitHub repository name, `{namespace}-{repo}-mirror`.
    mirror_name: String,
    /// The last push of the repository, if it has been mirrored.
    result: Option<MirrorRepoStatus>,
    notice: Option<MirrorNotice>,
}

/// Everything the secrets part of step 3 shows.
struct SecretsPanel {
    namespace: String,
    repo: String,
    /// `owner/name` of the GitHub repository the secrets belong to.
    target: String,
    secrets: Result<Vec<SecretSummary>, String>,
    notice: Option<SecretNotice>,
}

/// The page of one public repository, opened by Manage on the GitHub page.
#[get("/manage/github/repos/{namespace}/{repo}")]
pub async fn github_repo_page(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    let username = match require_admin(&req, &server, &auth_state).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let (namespace, repo) = path.into_inner();
    let heading = format!("{namespace}/{repo}");
    if !github_mirror::is_public_repo(server.project_root(), &namespace, &repo).await {
        let content = maud::html! {
            (render_tree_hub(server.is_test_user(&username), true, true, Some("github")))
            section class="twig-panel" {
                header class="twig-panel-head" {
                    h1 class="twig-eyebrow" { "Mirror of " (heading) }
                }
                div class="twig-panel-body" {
                    (render_error(&format!("{heading} is not a public repository, so it has no mirror.")))
                }
            }
        };
        return HttpResponse::NotFound()
            .content_type("text/html")
            .body(render_layout(&content, Some(&username), Some("GitHub Mirror")).into_string());
    }
    let mirror = load_mirror(&server, &auth_state, &namespace, &repo, None).await;
    let secrets = load_secrets(&server, &auth_state, &namespace, &repo, None).await;
    let content = maud::html! {
        (render_tree_hub(server.is_test_user(&username), true, true, Some("github")))
        section id="github-repo" class="twig-panel" aria-labelledby="github-repo-heading" {
            header class="twig-panel-head" {
                h1 class="twig-eyebrow" id="github-repo-heading" { "Mirror of " (heading) }
                p class="twig-row-meta" {
                    a href="/manage/github" { "Back to repositories" }
                    "."
                }
            }
            div class="twig-panel-body twig-stack" {
                (render_mirror(&mirror))
                (render_secrets(&secrets))
            }
        }
    };
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_layout(&content, Some(&username), Some("GitHub Mirror")).into_string())
}

/// A part of a page, split into what is true now and what can be done about it.
pub(super) fn split(state: maud::Markup, actions: maud::Markup) -> maud::Markup {
    maud::html! {
        div class="twig-split" {
            div class="twig-split-state twig-stack" {
                h3 class="twig-split-label" { "Current state" }
                (state)
            }
            div class="twig-split-actions twig-stack" {
                h3 class="twig-split-label" { "Actions" }
                (actions)
            }
        }
    }
}

#[post("/manage/github/repos/{namespace}/{repo}/owner")]
pub async fn set_github_repo_owner(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    path: web::Path<(String, String)>,
    form: web::Form<OwnerForm>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let (namespace, repo) = path.into_inner();
    if !github_mirror::is_public_repo(server.project_root(), &namespace, &repo).await {
        return HttpResponse::NotFound().finish();
    }
    let notice = match github_mirror::set_mirror_owner(
        auth_state.db(),
        server.project_root(),
        &namespace,
        &repo,
        form.owner.trim(),
    )
    .await
    {
        Ok(owner) => MirrorNotice::OwnerSaved(owner),
        Err(error) => MirrorNotice::Failed(error),
    };
    mirror_response(&server, &auth_state, &namespace, &repo, Some(notice)).await
}

/// Deletes the repository's mirror on GitHub and turns mirroring off for it.
#[post("/manage/github/repos/{namespace}/{repo}/remove")]
pub async fn remove_github_repo_mirror(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let (namespace, repo) = path.into_inner();
    if !github_mirror::is_public_repo(server.project_root(), &namespace, &repo).await {
        return HttpResponse::NotFound().finish();
    }
    let notice = match github_mirror::remove_mirror(
        server.github(),
        auth_state.db(),
        server.project_root(),
        &namespace,
        &repo,
    )
    .await
    {
        Ok(deleted) => MirrorNotice::Removed(deleted),
        Err(error) => MirrorNotice::Failed(error),
    };
    mirror_response(&server, &auth_state, &namespace, &repo, Some(notice)).await
}

/// Turns the repository's mirror back on, and mirrors it now.
#[post("/manage/github/repos/{namespace}/{repo}/turn-on")]
pub async fn turn_on_github_repo_mirror(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let (namespace, repo) = path.into_inner();
    if !github_mirror::is_public_repo(server.project_root(), &namespace, &repo).await {
        return HttpResponse::NotFound().finish();
    }
    let db = auth_state.db();
    let notice =
        match github_mirror::turn_on_mirror(db, server.project_root(), &namespace, &repo).await {
            Ok(()) => {
                queue_after_push(server.clone(), db.clone(), namespace.clone(), repo.clone());
                MirrorNotice::TurnedOn
            }
            Err(error) => MirrorNotice::Failed(error),
        };
    mirror_response(&server, &auth_state, &namespace, &repo, Some(notice)).await
}

#[post("/manage/github/repos/{namespace}/{repo}/secrets")]
pub async fn set_github_repo_secret(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    path: web::Path<(String, String)>,
    form: web::Form<SecretForm>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let (namespace, repo) = path.into_inner();
    if !github_mirror::is_public_repo(server.project_root(), &namespace, &repo).await {
        return HttpResponse::NotFound().finish();
    }
    // The value is passed on as typed, because whitespace can be part of a secret.
    let SecretForm { name, value } = form.into_inner();
    let name = name.trim().to_string();
    let notice = match github_mirror::set_mirror_secret(
        server.github(),
        auth_state.db(),
        server.project_root(),
        &namespace,
        &repo,
        &name,
        &value,
    )
    .await
    {
        Ok(target) => SecretNotice::Saved { name, target },
        Err(error) => SecretNotice::Failed(error),
    };
    secrets_response(&server, &auth_state, &namespace, &repo, Some(notice)).await
}

#[post("/manage/github/repos/{namespace}/{repo}/secrets/delete")]
pub async fn delete_github_repo_secret(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    path: web::Path<(String, String)>,
    form: web::Form<SecretForm>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let (namespace, repo) = path.into_inner();
    if !github_mirror::is_public_repo(server.project_root(), &namespace, &repo).await {
        return HttpResponse::NotFound().finish();
    }
    let name = form.into_inner().name.trim().to_string();
    let notice = match github_mirror::delete_mirror_secret(
        server.github(),
        auth_state.db(),
        server.project_root(),
        &namespace,
        &repo,
        &name,
    )
    .await
    {
        Ok(target) => SecretNotice::Deleted { name, target },
        Err(error) => SecretNotice::Failed(error),
    };
    secrets_response(&server, &auth_state, &namespace, &repo, Some(notice)).await
}

async fn load_mirror(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    namespace: &str,
    repo: &str,
    notice: Option<MirrorNotice>,
) -> MirrorPanel {
    let db = auth_state.db();
    let mut notice = notice;
    let account = match db.github_mirror_settings().await {
        Ok(settings) => settings.map(|settings| settings.login),
        Err(error) => {
            log::error!("Failed to load the GitHub mirror settings: {error}");
            notice.get_or_insert(MirrorNotice::Failed(format!(
                "Failed to read the GitHub token: {error}"
            )));
            None
        }
    };
    let owners = if account.is_some() {
        match github_mirror::owner_choices(server.github(), db).await {
            Ok(choices) => Some(choices),
            Err(error) => {
                log::error!("Failed to list GitHub mirror owners: {error}");
                None
            }
        }
    } else {
        None
    };
    let (chosen, result) =
        match github_mirror::repo_id_of(server.project_root(), namespace, repo).await {
            Ok(repo_id) => {
                let chosen = match db.github_mirror_repo_settings(&repo_id).await {
                    Ok(chosen) => chosen,
                    Err(error) => {
                        notice.get_or_insert(MirrorNotice::Failed(error));
                        MirrorRepoSettings::default()
                    }
                };
                let result = match db.github_mirror_result(&repo_id).await {
                    Ok(result) => result,
                    Err(error) => {
                        notice.get_or_insert(MirrorNotice::Failed(error));
                        None
                    }
                };
                (chosen, result)
            }
            Err(error) => {
                notice.get_or_insert(MirrorNotice::Failed(error));
                (MirrorRepoSettings::default(), None)
            }
        };
    let owner = chosen.owner.or_else(|| account.clone()).unwrap_or_default();
    MirrorPanel {
        namespace: namespace.to_string(),
        repo: repo.to_string(),
        account,
        owner,
        enabled: chosen.enabled,
        owners,
        mirror_name: github_mirror::mirror_name(namespace, repo).unwrap_or_default(),
        result,
        notice,
    }
}

async fn load_secrets(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    namespace: &str,
    repo: &str,
    notice: Option<SecretNotice>,
) -> SecretsPanel {
    let (target, secrets) = match github_mirror::list_mirror_secrets(
        server.github(),
        auth_state.db(),
        server.project_root(),
        namespace,
        repo,
    )
    .await
    {
        Ok(listed) => (listed.target, Ok(listed.secrets)),
        Err(error) => (
            github_mirror::mirror_name(namespace, repo).unwrap_or_default(),
            Err(error),
        ),
    };
    SecretsPanel {
        namespace: namespace.to_string(),
        repo: repo.to_string(),
        target,
        secrets,
        notice,
    }
}

async fn mirror_response(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    namespace: &str,
    repo: &str,
    notice: Option<MirrorNotice>,
) -> HttpResponse {
    let panel = load_mirror(server, auth_state, namespace, repo, notice).await;
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_mirror(&panel).into_string())
}

async fn secrets_response(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    namespace: &str,
    repo: &str,
    notice: Option<SecretNotice>,
) -> HttpResponse {
    let panel = load_secrets(server, auth_state, namespace, repo, notice).await;
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_secrets(&panel).into_string())
}

/// The owners to offer: the token's account first, then the organizations. The current
/// owner is kept in the list even when it is no longer offered.
pub(super) fn owner_options(choices: &OwnerChoices, current: &str) -> Vec<String> {
    let mut options = vec![choices.account.clone()];
    options.extend(
        choices
            .organizations
            .iter()
            .filter(|organization| !organization.eq_ignore_ascii_case(&choices.account))
            .cloned(),
    );
    if !current.is_empty() && !options.iter().any(|option| option == current) {
        options.push(current.to_string());
    }
    options
}

fn render_mirror(panel: &MirrorPanel) -> maud::Markup {
    let base = format!("/manage/github/repos/{}/{}", panel.namespace, panel.repo);
    let target = format!("{}/{}", panel.owner, panel.mirror_name);
    maud::html! {
        div id="github-repo-mirror" class="twig-stack" {
            h2 class="twig-subsection" { "Mirror" }
            @if let Some(notice) = &panel.notice {
                (render_mirror_notice(notice))
            }
            (split(
                maud::html! {
                    div class="twig-field" {
                        span class="twig-label" { "Status" }
                        @if panel.account.is_none() {
                            p class="twig-body twig-ink-tertiary" {
                                "No GitHub token is saved, so nothing is mirrored."
                            }
                        } @else if panel.enabled {
                            p class="twig-body twig-break" {
                                "On. Pushes are mirrored to " code class="twig-data" { (target) } "."
                            }
                        } @else {
                            p class="twig-body twig-ink-tertiary" {
                                "Off. Pushes are not mirrored, and the next push does not create a mirror."
                            }
                        }
                    }
                    @if panel.account.is_some() {
                        div class="twig-field" {
                            span class="twig-label" { "Last push" }
                            p class="twig-body twig-break" {
                                (result_text(panel.enabled, panel.result.as_ref()))
                            }
                        }
                    }
                },
                maud::html! {
                    @if panel.account.is_none() {
                        p class="twig-body-sm twig-ink-secondary" {
                            "Save a GitHub token on the GitHub page to manage this mirror."
                        }
                    }
                    @if let Some(choices) = &panel.owners {
                        form
                            class="twig-form"
                            hx-post=(format!("{base}/owner"))
                            hx-target="#github-repo-mirror"
                            hx-swap="outerHTML"
                        {
                            div class="twig-field" {
                                label class="twig-label" for="mirror-owner" { "Owner" }
                                select class="twig-input" name="owner" id="mirror-owner" {
                                    @for option in owner_options(choices, &panel.owner) {
                                        option value=(option) selected[option == panel.owner] { (option) }
                                    }
                                }
                            }
                            p class="twig-body-sm twig-ink-secondary" {
                                "Your account is the default, and the organizations are those the token can see. "
                                "Changing the owner does not move an existing mirror: the next push creates one "
                                "under the new owner."
                            }
                            @if let Some(error) = &choices.organizations_error {
                                p class="twig-body-sm twig-ink-secondary" { "The organizations could not be listed: " (error) }
                            }
                            div class="twig-form-actions" {
                                button class="twig-btn twig-btn--primary" type="submit" { "Save owner" }
                            }
                        }
                    }
                    @if panel.account.is_some() {
                        div class="twig-form-actions" {
                            @if panel.enabled {
                                form
                                    hx-post=(format!("{base}/remove"))
                                    hx-target="#github-repo-mirror"
                                    hx-swap="outerHTML"
                                    hx-confirm=(format!(
                                        "Delete {target} from GitHub and turn off mirroring of {}/{}? The GitHub repository and its history are deleted and cannot be undone.",
                                        panel.namespace, panel.repo
                                    ))
                                {
                                    button class="twig-btn twig-btn--ghost" type="submit" { "Remove mirror" }
                                }
                            } @else {
                                form
                                    hx-post=(format!("{base}/turn-on"))
                                    hx-target="#github-repo-mirror"
                                    hx-swap="outerHTML"
                                {
                                    button class="twig-btn twig-btn--primary" type="submit" { "Turn on mirroring" }
                                }
                            }
                        }
                    }
                },
            ))
        }
    }
}

/// The last push of a repository, as the admin sees it.
pub(super) fn result_text(enabled: bool, result: Option<&MirrorRepoStatus>) -> maud::Markup {
    maud::html! {
        @if !enabled {
            "Mirror is off"
        } @else {
            @match result {
                None => "Not mirrored yet",
                Some(result) if result.succeeded => {
                    "Mirrored"
                    br;
                    span class="twig-row-meta" { (result.mirrored_at) }
                }
                Some(result) => {
                    "Failed: " (result.error)
                    br;
                    span class="twig-row-meta" { (result.mirrored_at) }
                }
            }
        }
    }
}

fn render_mirror_notice(notice: &MirrorNotice) -> maud::Markup {
    match notice {
        MirrorNotice::OwnerSaved(owner) => render_success(&format!(
            "Mirrors of this repository go to {owner} from the next push. An existing mirror is not moved."
        )),
        MirrorNotice::Removed(Some(target)) => render_success(&format!(
            "Deleted {target} from GitHub and turned mirroring off. The next push will not create it again."
        )),
        MirrorNotice::Removed(None) => render_success(
            "No mirror was on GitHub. Mirroring is off, so the next push will not create one.",
        ),
        MirrorNotice::TurnedOn => {
            render_success("Mirroring is on. The repository is being mirrored now.")
        }
        MirrorNotice::Failed(error) => render_error(error),
    }
}

fn render_secrets(panel: &SecretsPanel) -> maud::Markup {
    let action = format!(
        "/manage/github/repos/{}/{}/secrets",
        panel.namespace, panel.repo
    );
    let delete_action = format!("{action}/delete");
    maud::html! {
        div id="github-repo-secrets" class="twig-stack" {
            h2 class="twig-subsection" { "Secrets on this mirror" }
            p class="twig-row-meta" {
                "GitHub Actions secrets of " code class="twig-data" { (panel.target) } ". "
                "A value is sealed to the mirror before it is sent, and is never shown again."
            }
            @if let Some(notice) = &panel.notice {
                (render_secret_notice(notice))
            }

            @match &panel.secrets {
                Err(error) => {
                    (render_error(error))
                }
                Ok(secrets) => {
                    (split(
                        maud::html! {
                            @if secrets.is_empty() {
                                p class="twig-empty-body" { "No secrets are set on this mirror." }
                            } @else {
                                div class="twig-table-scroll" {
                                    table class="twig-table" {
                                        thead {
                                            tr {
                                                th scope="col" { "Name" }
                                                th scope="col" { "Last set" }
                                            }
                                        }
                                        tbody {
                                            @for secret in secrets {
                                                tr {
                                                    td class="twig-data" { (secret.name) }
                                                    td class="twig-data" { (secret.updated_at) }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        },
                        maud::html! {
                            @if !secrets.is_empty() {
                                form
                                    class="twig-form"
                                    hx-post=(delete_action)
                                    hx-target="#github-repo-secrets"
                                    hx-swap="outerHTML"
                                    hx-confirm=(format!("Delete the chosen secret from {}?", panel.target))
                                {
                                    div class="twig-field" {
                                        label class="twig-label" for="delete-secret-name" { "Delete a secret" }
                                        select class="twig-input" name="name" id="delete-secret-name" {
                                            @for secret in secrets {
                                                option value=(secret.name) { (secret.name) }
                                            }
                                        }
                                    }
                                    div class="twig-form-actions" {
                                        button class="twig-btn twig-btn--ghost" type="submit" { "Delete secret" }
                                    }
                                }
                            }

                            form
                                class="twig-form"
                                hx-post=(action)
                                hx-target="#github-repo-secrets"
                                hx-swap="outerHTML"
                            {
                                div class="twig-field" {
                                    label class="twig-label" for="secret-name" { "Set a secret" }
                                    input
                                        class="twig-input"
                                        type="text"
                                        name="name"
                                        id="secret-name"
                                        required
                                        autocomplete="off"
                                        spellcheck="false"
                                        placeholder="DEPLOY_KEY";
                                }
                                div class="twig-field" {
                                    label class="twig-label" for="secret-value" { "Value" }
                                    input
                                        class="twig-input"
                                        type="password"
                                        name="value"
                                        id="secret-value"
                                        required
                                        autocomplete="new-password"
                                        spellcheck="false";
                                }
                                p class="twig-body-sm twig-ink-secondary" {
                                    "A name that is already set gets the new value. Names use letters, digits "
                                    "and underscores."
                                }
                                div class="twig-form-actions" {
                                    button class="twig-btn twig-btn--primary" type="submit" { "Save secret" }
                                }
                            }
                        },
                    ))
                }
            }
        }
    }
}

fn render_secret_notice(notice: &SecretNotice) -> maud::Markup {
    match notice {
        SecretNotice::Saved { name, target } => render_success(&format!(
            "Saved {name} on {target}. The value cannot be read back here."
        )),
        SecretNotice::Deleted { name, target } => {
            render_success(&format!("Deleted {name} from {target}."))
        }
        SecretNotice::Failed(error) => render_error(error),
    }
}
