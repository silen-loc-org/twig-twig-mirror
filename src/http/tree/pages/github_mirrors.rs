//! The Mirrors admin pages: every public repository and its mirror on GitHub, and for
//! each mirror the GitHub Actions secrets set on it. A value is sealed to the mirror's
//! key before it is sent and is never shown again, so these pages show only names.

use std::collections::HashMap;

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use serde::Deserialize;

use crate::auth::TwigContext;
use crate::config;
use crate::db::github_mirror::MirrorRepoStatus;
use crate::github_mirror::{self, SecretSummary};
use crate::http::view::{render_error, render_layout, render_success};

use super::data::require_admin;
use super::render_tree_hub;

/// A secret's name and, when setting one, its value. Deleting reads only the name.
#[derive(Deserialize)]
pub struct SecretForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
}

/// The result of the last change, shown above the secrets.
enum Notice {
    Saved { name: String, target: String },
    Deleted { name: String, target: String },
    Failed(String),
}

/// One row of the Mirrors list.
struct ListRow {
    namespace: String,
    repo: String,
    github_repo: String,
    result: Option<MirrorRepoStatus>,
}

struct ListState {
    shared_login: Option<String>,
    rows: Vec<ListRow>,
}

/// Everything the secrets page for one mirror shows.
struct SecretsPanel {
    namespace: String,
    repo: String,
    /// `owner/name` of the GitHub repository the secrets belong to.
    target: String,
    secrets: Result<Vec<SecretSummary>, String>,
    notice: Option<Notice>,
}

#[get("/manage/github/mirrors")]
pub async fn github_mirrors_page(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
) -> HttpResponse {
    let username = match require_admin(&req, &server, &auth_state).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let Ok(state) = load_list(&server, &auth_state).await else {
        return HttpResponse::InternalServerError().finish();
    };
    let content = maud::html! {
        (render_tree_hub(server.is_test_user(&username), true, true, Some("mirrors")))
        (render_list(&state))
    };
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_layout(&content, Some(&username), Some("GitHub Mirrors")).into_string())
}

#[get("/manage/github/mirrors/{namespace}/{repo}")]
pub async fn github_mirror_secrets_page(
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
    if !github_mirror::is_public_repo(server.project_root(), &namespace, &repo).await {
        return HttpResponse::NotFound().finish();
    }
    let panel = load_panel(&server, &auth_state, &namespace, &repo, None).await;
    let content = maud::html! {
        (render_tree_hub(server.is_test_user(&username), true, true, Some("mirrors")))
        (render_panel(&panel))
    };
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_layout(&content, Some(&username), Some("GitHub Mirror Secrets")).into_string())
}

#[post("/manage/github/mirrors/{namespace}/{repo}/secrets")]
pub async fn set_github_mirror_secret(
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
        &namespace,
        &repo,
        &name,
        &value,
    )
    .await
    {
        Ok(target) => Notice::Saved { name, target },
        Err(error) => Notice::Failed(error),
    };
    panel_response(&server, &auth_state, &namespace, &repo, notice).await
}

#[post("/manage/github/mirrors/{namespace}/{repo}/secrets/delete")]
pub async fn delete_github_mirror_secret(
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
        &namespace,
        &repo,
        &name,
    )
    .await
    {
        Ok(target) => Notice::Deleted { name, target },
        Err(error) => Notice::Failed(error),
    };
    panel_response(&server, &auth_state, &namespace, &repo, notice).await
}

async fn load_list(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
) -> Result<ListState, String> {
    let db = auth_state.db();
    let shared_login = db
        .github_mirror_settings()
        .await?
        .map(|settings| settings.login);
    let results: HashMap<(String, String), MirrorRepoStatus> = db
        .list_github_mirror_results()
        .await?
        .into_iter()
        .map(|result| ((result.namespace.clone(), result.repo.clone()), result))
        .collect();

    let rows = github_mirror::public_repositories(db, server.project_root())
        .await?
        .into_iter()
        .map(|repo| {
            let github_repo = github_mirror::mirror_name(&repo.namespace, &repo.repo)
                .unwrap_or_else(|error| error);
            let result = results
                .get(&(repo.namespace.clone(), repo.repo.clone()))
                .cloned();
            ListRow {
                namespace: repo.namespace,
                repo: repo.repo,
                github_repo,
                result,
            }
        })
        .collect();
    Ok(ListState { shared_login, rows })
}

/// Reads the secrets of one mirror. A failure to reach GitHub is shown on the page rather
/// than failing the request.
async fn load_panel(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    namespace: &str,
    repo: &str,
    notice: Option<Notice>,
) -> SecretsPanel {
    let (target, secrets) =
        match github_mirror::list_mirror_secrets(server.github(), auth_state.db(), namespace, repo)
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

async fn panel_response(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    namespace: &str,
    repo: &str,
    notice: Notice,
) -> HttpResponse {
    let panel = load_panel(server, auth_state, namespace, repo, Some(notice)).await;
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_panel(&panel).into_string())
}

fn repo_path(namespace: &str, repo: &str) -> String {
    format!("/manage/github/mirrors/{namespace}/{repo}")
}

fn result_text(result: Option<&MirrorRepoStatus>) -> String {
    match result {
        None => "Not mirrored yet".to_string(),
        Some(result) if result.succeeded => "Mirrored".to_string(),
        Some(result) => format!("Failed: {}", result.error),
    }
}

fn render_notice(notice: &Notice) -> maud::Markup {
    match notice {
        Notice::Saved { name, target } => render_success(&format!(
            "Saved {name} on {target}. The value cannot be read back here."
        )),
        Notice::Deleted { name, target } => {
            render_success(&format!("Deleted {name} from {target}."))
        }
        Notice::Failed(error) => render_error(error),
    }
}

fn render_list(state: &ListState) -> maud::Markup {
    maud::html! {
        section id="github-mirrors" class="twig-panel" aria-labelledby="github-mirrors-heading" {
            header class="twig-panel-head" {
                h1 class="twig-eyebrow" id="github-mirrors-heading" { "GitHub Mirrors" }
                p class="twig-row-meta" {
                    "Every public repository and its mirror on GitHub. Open a repository to manage "
                    "the GitHub Actions secrets of its mirror."
                }
                @if let Some(login) = &state.shared_login {
                    p class="twig-row-meta" { "Mirrors are pushed to GitHub as " (login) "." }
                }
            }
            div class="twig-panel-body twig-stack" {
                @if state.shared_login.is_none() {
                    p class="twig-body-sm twig-ink-secondary" {
                        "No GitHub token is saved, so nothing is mirrored and no secret can be set. "
                        a href="/manage/github" { "Save a token on the GitHub page" }
                        "."
                    }
                }
                @if state.rows.is_empty() {
                    p class="twig-empty-body" { "There are no public repositories." }
                } @else {
                    div class="twig-table-scroll" {
                        table class="twig-table" {
                            thead {
                                tr {
                                    th scope="col" { "Repository" }
                                    th scope="col" { "GitHub repository" }
                                    th scope="col" { "Last result" }
                                    th scope="col" { "When" }
                                }
                            }
                            tbody {
                                @for row in &state.rows {
                                    tr {
                                        td class="twig-data" {
                                            a href=(repo_path(&row.namespace, &row.repo)) {
                                                (row.namespace) "/" (row.repo)
                                            }
                                        }
                                        td class="twig-data" { (row.github_repo) }
                                        td { (result_text(row.result.as_ref())) }
                                        td class="twig-data" {
                                            (row.result.as_ref().map_or("—", |result| result.mirrored_at.as_str()))
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn render_panel(panel: &SecretsPanel) -> maud::Markup {
    let action = format!("{}/secrets", repo_path(&panel.namespace, &panel.repo));
    let delete_action = format!("{action}/delete");
    maud::html! {
        section id="github-mirror-secrets" class="twig-panel" aria-labelledby="github-mirror-secrets-heading" {
            header class="twig-panel-head" {
                p class="twig-row-meta" { a href="/manage/github/mirrors" { "All mirrors" } }
                h1 class="twig-eyebrow" id="github-mirror-secrets-heading" {
                    "Secrets: " (panel.namespace) "/" (panel.repo)
                }
                p class="twig-row-meta" {
                    "GitHub Actions secrets of " code class="twig-data" { (panel.target) } ". "
                    "A value is sealed to the mirror before it is sent, and is never shown again."
                }
            }
            div class="twig-panel-body twig-stack" {
                @if let Some(notice) = &panel.notice {
                    (render_notice(notice))
                }

                @match &panel.secrets {
                    Err(error) => {
                        (render_error(error))
                    }
                    Ok(secrets) => {
                        @if secrets.is_empty() {
                            p class="twig-empty-body" { "No secrets are set on this mirror." }
                        } @else {
                            div class="twig-table-scroll" {
                                table class="twig-table" {
                                    thead {
                                        tr {
                                            th scope="col" { "Name" }
                                            th scope="col" { "Last set" }
                                            th scope="col" { "Action" }
                                        }
                                    }
                                    tbody {
                                        @for secret in secrets {
                                            tr {
                                                td class="twig-data" { (secret.name) }
                                                td class="twig-data" { (secret.updated_at) }
                                                td {
                                                    form
                                                        hx-post=(delete_action)
                                                        hx-target="#github-mirror-secrets"
                                                        hx-swap="outerHTML"
                                                        hx-confirm=(format!("Delete {} from {}?", secret.name, panel.target))
                                                    {
                                                        input type="hidden" name="name" value=(secret.name);
                                                        button class="twig-btn twig-btn--ghost" type="submit" { "Delete" }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                h2 class="twig-subsection" { "Set a secret" }
                form
                    class="twig-form"
                    hx-post=(action)
                    hx-target="#github-mirror-secrets"
                    hx-swap="outerHTML"
                {
                    div class="twig-field" {
                        label class="twig-label" for="secret-name" { "Name" }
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
            }
        }
    }
}
