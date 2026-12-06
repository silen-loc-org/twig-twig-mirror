//! The admin page for the GitHub mirror: saving the token, turning mirroring off,
//! and reading the last result for each repository. The token is never rendered,
//! so the page cannot reveal it after it is saved.

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use serde::Deserialize;

use crate::auth::TwigContext;
use crate::config;
use crate::db::github_mirror::MirrorRepoStatus;
use crate::github_mirror::{self, GitHubApi};
use crate::http::view::{render_error, render_layout, render_success};

use super::data::require_admin;
use super::render_tree_hub;

#[derive(Deserialize)]
pub struct TokenForm {
    token: String,
}

/// The result of the last save or removal, shown above the form.
enum Notice {
    Saved { login: String },
    Removed,
    Queued(usize),
    Failed(String),
}

struct PanelState {
    login: Option<String>,
    repos: Vec<MirrorRepoStatus>,
    notice: Option<Notice>,
}

#[get("/manage/github")]
pub async fn github_mirror_page(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
) -> HttpResponse {
    let username = match require_admin(&req, &server, &auth_state).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let Ok(state) = load_state(&auth_state, None).await else {
        return HttpResponse::InternalServerError().finish();
    };
    let content = maud::html! {
        (render_tree_hub(server.is_test_user(&username), true, true, Some("github")))
        (render_panel(&state))
    };
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_layout(&content, Some(&username), Some("GitHub Mirror")).into_string())
}

#[post("/manage/github/token")]
pub async fn save_github_mirror_token(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    form: web::Form<TokenForm>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let token = form.token.trim();
    let notice = if token.is_empty() {
        Notice::Failed("Enter a GitHub token.".to_string())
    } else {
        match verify_and_save(&server, &auth_state, token).await {
            Ok(login) => Notice::Saved { login },
            Err(error) => Notice::Failed(error),
        }
    };
    panel_response(&auth_state, notice).await
}

/// Queues a mirror of every public repository, for repositories that have not been
/// pushed since the token was saved.
#[post("/manage/github/mirror-all")]
pub async fn mirror_all_github_repos(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let db = auth_state.db();
    let notice = match db.github_mirror_settings().await {
        Ok(Some(_)) => match github_mirror::queue_all(server.clone(), db.clone()).await {
            Ok(count) => Notice::Queued(count),
            Err(error) => Notice::Failed(error),
        },
        Ok(None) => Notice::Failed("Save a GitHub token before mirroring.".to_string()),
        Err(error) => {
            log::error!("Failed to load the GitHub mirror settings: {error}");
            Notice::Failed("Database error".to_string())
        }
    };
    panel_response(&auth_state, notice).await
}

#[post("/manage/github/token/delete")]
pub async fn remove_github_mirror_token(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let notice = match auth_state.db().delete_github_mirror_settings().await {
        Ok(()) => Notice::Removed,
        Err(error) => {
            log::error!("Failed to remove the GitHub mirror token: {error}");
            Notice::Failed("Failed to turn off mirroring.".to_string())
        }
    };
    panel_response(&auth_state, notice).await
}

/// Checks the token with GitHub, then saves it with the account it belongs to. A
/// token GitHub rejects is not saved.
async fn verify_and_save(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    token: &str,
) -> Result<String, String> {
    let api = GitHubApi::new(&server.github().api)?;
    let login = api.login_for_token(token).await?;
    auth_state
        .db()
        .save_github_mirror_settings(token, &login)
        .await
        .map_err(|error| format!("Failed to save the token: {error}"))?;
    log::info!("GitHub mirror token saved for account '{login}'");
    Ok(login)
}

async fn load_state(
    auth_state: &web::Data<TwigContext>,
    notice: Option<Notice>,
) -> Result<PanelState, String> {
    let db = auth_state.db();
    let settings = db.github_mirror_settings().await.inspect_err(|error| {
        log::error!("Failed to load the GitHub mirror settings: {error}");
    })?;
    let repos = db.list_github_mirror_results().await.inspect_err(|error| {
        log::error!("Failed to load GitHub mirror results: {error}");
    })?;
    Ok(PanelState {
        login: settings.map(|settings| settings.login),
        repos,
        notice,
    })
}

async fn panel_response(auth_state: &web::Data<TwigContext>, notice: Notice) -> HttpResponse {
    match load_state(auth_state, Some(notice)).await {
        Ok(state) => HttpResponse::Ok()
            .content_type("text/html")
            .body(render_panel(&state).into_string()),
        Err(_) => HttpResponse::InternalServerError().finish(),
    }
}

fn render_panel(state: &PanelState) -> maud::Markup {
    let placeholder = if state.login.is_some() {
        "Enter a new token to replace the saved one"
    } else {
        "Paste a GitHub token"
    };
    maud::html! {
        section id="github-mirror" class="twig-panel" aria-labelledby="github-mirror-heading" {
            header class="twig-panel-head" {
                h1 class="twig-eyebrow" id="github-mirror-heading" { "GitHub Mirror" }
                p class="twig-row-meta" {
                    "After each push to Twig, public repositories are pushed to GitHub as "
                    "{namespace}-{repo}-mirror. Private repositories are never mirrored."
                }
            }
            div class="twig-panel-body twig-stack" {
                @if let Some(notice) = &state.notice {
                    (render_notice(notice))
                }

                div class="twig-field" {
                    span class="twig-label" { "Status" }
                    @match &state.login {
                        Some(login) => {
                            p class="twig-body twig-break" { "Mirroring is on, as " (login) "." }
                        }
                        None => {
                            p class="twig-body twig-ink-tertiary" { "Off. Save a token to start mirroring." }
                        }
                    }
                }

                form
                    class="twig-form"
                    hx-post="/manage/github/token"
                    hx-target="#github-mirror"
                    hx-swap="outerHTML"
                {
                    div class="twig-field" {
                        label class="twig-label" for="github-token" { "GitHub token" }
                        input
                            class="twig-input"
                            type="password"
                            name="token"
                            id="github-token"
                            required
                            autocomplete="off"
                            spellcheck="false"
                            placeholder=(placeholder);
                    }
                    p class="twig-body-sm twig-ink-secondary" {
                        "The token must be able to create public repositories and push their contents. "
                        "It is stored on this server and is never shown again."
                    }
                    div class="twig-form-actions" {
                        button class="twig-btn twig-btn--primary" type="submit" { "Save token" }
                    }
                }

                @if state.login.is_some() {
                    form
                        hx-post="/manage/github/mirror-all"
                        hx-target="#github-mirror"
                        hx-swap="outerHTML"
                    {
                        button class="twig-btn twig-btn--ghost" type="submit" { "Mirror all public repositories now" }
                    }
                    form
                        hx-post="/manage/github/token/delete"
                        hx-target="#github-mirror"
                        hx-swap="outerHTML"
                        hx-confirm="Turn off GitHub mirroring? The saved token will be deleted."
                    {
                        button class="twig-btn twig-btn--ghost" type="submit" { "Turn off mirroring" }
                    }
                }

                (render_results(&state.repos))
            }
        }
    }
}

fn render_notice(notice: &Notice) -> maud::Markup {
    match notice {
        Notice::Saved { login } => render_success(&format!(
            "Token saved. Public repositories will be mirrored to GitHub as {login}."
        )),
        Notice::Removed => render_success("Mirroring is off."),
        Notice::Queued(0) => render_success("There are no public repositories to mirror."),
        Notice::Queued(count) => render_success(&format!(
            "Mirroring {count} public repositories in the background. Refresh this page to see each result."
        )),
        Notice::Failed(error) => render_error(error),
    }
}

fn render_results(repos: &[MirrorRepoStatus]) -> maud::Markup {
    maud::html! {
        h2 class="twig-subsection" { "Last mirror result" }
        @if repos.is_empty() {
            p class="twig-empty-body" { "No repository has been mirrored yet." }
        } @else {
            div class="twig-table-scroll" {
                table class="twig-table" {
                    thead {
                        tr {
                            th scope="col" { "Repository" }
                            th scope="col" { "GitHub repository" }
                            th scope="col" { "Result" }
                            th scope="col" { "When" }
                        }
                    }
                    tbody {
                        @for repo in repos {
                            tr {
                                td class="twig-data" { (repo.namespace) "/" (repo.repo) }
                                td class="twig-data" {
                                    @if repo.github_repo.is_empty() { "—" } @else { (repo.github_repo) }
                                }
                                td class="twig-data" {
                                    @if repo.succeeded {
                                        "Mirrored"
                                    } @else {
                                        "Failed: " (repo.error)
                                    }
                                }
                                td class="twig-data" { (repo.mirrored_at) }
                            }
                        }
                    }
                }
            }
        }
    }
}
