//! The GitHub page for the admin. Each part shows its current state beside the actions
//! on it, from top to bottom:
//!
//! - the overview: how the mirrors stand, and the progress of the last bulk action,
//! 1. the GitHub account the mirrors are pushed with (the token),
//! 2. the public repositories, searched and shown a page at a time. Manage opens the
//!    repository's own page, where its mirror and its secrets are managed,
//! 3. the bulk actions: one owner, and one secret, for every mirror.
//!
//! The token is never rendered, and a secret value is never read back.

use std::collections::{BTreeMap, HashMap};

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use serde::Deserialize;

use crate::auth::TwigContext;
use crate::config;
use crate::db::github_mirror::MirrorRepoStatus;
use crate::github_mirror::{self, MirrorSecretResult, OwnerChoices, Progress, PublicRepo};
use crate::http::view::{render_error, render_layout, render_success};

use super::data::require_admin;
use super::github_mirror_repo::{OwnerForm, SecretForm, owner_options, result_text, split};
use super::render_tree_hub;

/// Repositories shown on one page of step 2.
const PAGE_SIZE: usize = 25;

#[derive(Deserialize)]
pub struct TokenForm {
    token: String,
}

/// The query of the page: a search and the page of results. Both fields are optional.
#[derive(Deserialize, Default)]
pub struct PageQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    page: usize,
}

/// The result of the last change in step 1.
enum AccountNotice {
    Saved { login: String },
    Removed,
    Queued(usize),
    Failed(String),
}

/// The result of setting a secret on every mirror, in step 3.
enum AllNotice {
    Set {
        name: String,
        results: Vec<MirrorSecretResult>,
        off: usize,
    },
    Failed(String),
}

/// The result of setting the owner of every mirror, in step 3.
enum AllOwnerNotice {
    Set { owner: String, changed: usize },
    Failed(String),
}

struct AccountState {
    login: Option<String>,
    notice: Option<AccountNotice>,
}

/// How the public repositories' mirrors stand, for the overview and the bulk actions.
#[derive(Default)]
struct Summary {
    /// Public repositories.
    public: usize,
    /// Repositories whose mirror is on.
    on: usize,
    /// Mirrors that are on, whose last push succeeded.
    mirrored: usize,
    /// Mirrors that are on, whose last push failed.
    failed: usize,
    /// Mirrors that are on, and have not been pushed yet.
    waiting: usize,
    /// The owner of the mirrors, with how many repositories each owner has.
    owners: Vec<(String, usize)>,
}

/// Everything the bulk actions of step 3 show.
struct BulkState {
    summary: Summary,
    has_token: bool,
    /// The owners to choose from, when a token is saved.
    owners: Option<OwnerChoices>,
    owner_notice: Option<AllOwnerNotice>,
    secret_notice: Option<AllNotice>,
}

/// One row of step 2.
struct RepoRow {
    namespace: String,
    repo: String,
    /// `owner/name` the mirror is pushed to. Empty when no token is saved.
    target: String,
    enabled: bool,
    result: Option<MirrorRepoStatus>,
}

/// Step 2: one page of the public repositories that match the search.
struct RepoList {
    query: String,
    page: usize,
    pages: usize,
    /// Repositories that match the search.
    matches: usize,
    /// Every public repository, before the search.
    total: usize,
    rows: Vec<RepoRow>,
}

#[get("/manage/github")]
pub async fn github_mirror_page(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    query: web::Query<PageQuery>,
) -> HttpResponse {
    let username = match require_admin(&req, &server, &auth_state).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let account = match load_account(&auth_state, None).await {
        Ok(account) => account,
        Err(error) => return internal(&error),
    };
    let list = match load_repo_list(&server, &auth_state, &query).await {
        Ok(list) => list,
        Err(error) => return internal(&error),
    };
    let bulk = match load_bulk(&server, &auth_state).await {
        Ok(bulk) => bulk,
        Err(error) => return internal(&error),
    };

    let content = maud::html! {
        (render_tree_hub(server.is_test_user(&username), true, true, Some("github")))
        (render_overview(&bulk.summary, account.login.as_deref()))
        (render_account(&account))
        (render_repositories(&list))
        (render_bulk(&bulk))
    };
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_layout(&content, Some(&username), Some("GitHub Mirror")).into_string())
}

/// The Mirrors page was merged into this one. Its old address leads here.
#[get("/manage/github/mirrors")]
pub async fn github_mirrors_redirect() -> HttpResponse {
    HttpResponse::Found()
        .insert_header(("Location", "/manage/github"))
        .finish()
}

/// A repository's page on the old Mirrors page leads to its own page.
#[get("/manage/github/mirrors/{namespace}/{repo}")]
pub async fn github_mirror_repo_redirect(path: web::Path<(String, String)>) -> HttpResponse {
    let (namespace, repo) = path.into_inner();
    HttpResponse::Found()
        .insert_header((
            "Location",
            format!("/manage/github/repos/{namespace}/{repo}"),
        ))
        .finish()
}

/// The progress of the bulk actions, polled while a job runs.
#[get("/manage/github/progress")]
pub async fn github_mirror_progress(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    HttpResponse::Ok()
        .content_type("text/html")
        .body(render_progress(&github_mirror::progress(), false).into_string())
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
        AccountNotice::Failed("Enter a GitHub token.".to_string())
    } else {
        match verify_and_save(&server, &auth_state, token).await {
            Ok(login) => AccountNotice::Saved { login },
            Err(error) => AccountNotice::Failed(error),
        }
    };
    account_response(&auth_state, Some(notice)).await
}

/// Queues a mirror of every public repository whose mirror is on, for repositories
/// that have not been pushed since the token was saved.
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
            Ok(count) => AccountNotice::Queued(count),
            Err(error) => AccountNotice::Failed(error),
        },
        Ok(None) => AccountNotice::Failed("Save a GitHub token before mirroring.".to_string()),
        Err(error) => {
            log::error!("Failed to load the GitHub mirror settings: {error}");
            AccountNotice::Failed("Database error".to_string())
        }
    };
    match load_account(&auth_state, Some(notice)).await {
        Ok(state) => HttpResponse::Ok().content_type("text/html").body(
            maud::html! {
                (render_account(&state))
                (render_progress(&github_mirror::progress(), true))
            }
            .into_string(),
        ),
        Err(error) => internal(&error),
    }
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
        Ok(()) => AccountNotice::Removed,
        Err(error) => {
            log::error!("Failed to remove the GitHub mirror token: {error}");
            AccountNotice::Failed("Failed to turn off mirroring.".to_string())
        }
    };
    account_response(&auth_state, Some(notice)).await
}

/// Sets one secret on every mirror that is on, from step 3. Each value is sealed to
/// each mirror's own key.
#[post("/manage/github/secrets")]
pub async fn set_github_mirror_secret_on_all(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    form: web::Form<SecretForm>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    // The value is passed on as typed, because whitespace can be part of a secret.
    let SecretForm { name, value } = form.into_inner();
    let name = name.trim().to_string();
    let notice = match github_mirror::set_secret_on_all_mirrors(
        server.github(),
        auth_state.db(),
        server.project_root(),
        &name,
        &value,
    )
    .await
    {
        Ok(done) => AllNotice::Set {
            name,
            results: done.results,
            off: done.off,
        },
        Err(error) => AllNotice::Failed(error),
    };
    match load_bulk(&server, &auth_state).await {
        Ok(mut state) => {
            state.secret_notice = Some(notice);
            HttpResponse::Ok()
                .content_type("text/html")
                .body(render_bulk_secrets(&state).into_string())
        }
        Err(error) => internal(&error),
    }
}

async fn verify_and_save(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    token: &str,
) -> Result<String, String> {
    let api = github_mirror::GitHubApi::new(&server.github().api)?;
    let login = api.login_for_token(token).await?;
    auth_state
        .db()
        .save_github_mirror_settings(token, &login)
        .await
        .map_err(|error| format!("Failed to save the token: {error}"))?;
    log::info!("GitHub mirror token saved for account '{login}'");
    Ok(login)
}

/// A page that could not be read from the database. The details are logged, not shown.
fn internal(error: &str) -> HttpResponse {
    log::error!("The GitHub page could not be loaded: {error}");
    HttpResponse::InternalServerError().finish()
}

async fn load_account(
    auth_state: &web::Data<TwigContext>,
    notice: Option<AccountNotice>,
) -> Result<AccountState, String> {
    let settings = auth_state
        .db()
        .github_mirror_settings()
        .await
        .map_err(|error| format!("Failed to load the GitHub mirror settings: {error}"))?;
    Ok(AccountState {
        login: settings.map(|settings| settings.login),
        notice,
    })
}

async fn account_response(
    auth_state: &web::Data<TwigContext>,
    notice: Option<AccountNotice>,
) -> HttpResponse {
    match load_account(auth_state, notice).await {
        Ok(state) => HttpResponse::Ok()
            .content_type("text/html")
            .body(render_account(&state).into_string()),
        Err(error) => internal(&error),
    }
}

/// Step 2: the repositories that match the search, one page of them. Each row's mirror
/// settings are read here, for the rows shown only.
async fn load_repo_list(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    query: &PageQuery,
) -> Result<RepoList, String> {
    let db = auth_state.db();
    let account = load_account(auth_state, None).await?.login;
    let repos = github_mirror::public_repositories(db, server.project_root()).await?;
    let results: HashMap<(String, String), MirrorRepoStatus> = db
        .list_github_mirror_results()
        .await?
        .into_iter()
        .map(|result| ((result.namespace.clone(), result.repo.clone()), result))
        .collect();

    let needle = query.q.trim().to_lowercase();
    let matching: Vec<PublicRepo> = repos
        .iter()
        .filter(|repo| {
            needle.is_empty()
                || format!("{}/{}", repo.namespace, repo.repo)
                    .to_lowercase()
                    .contains(&needle)
        })
        .cloned()
        .collect();
    let pages = matching.len().div_ceil(PAGE_SIZE).max(1);
    let page = query.page.clamp(1, pages);

    let mut rows = Vec::new();
    for repo in matching.iter().skip((page - 1) * PAGE_SIZE).take(PAGE_SIZE) {
        let chosen = db.github_mirror_repo_settings(&repo.repo_id).await?;
        let target = match &account {
            Some(login) => format!(
                "{}/{}",
                chosen.owner.clone().unwrap_or_else(|| login.clone()),
                github_mirror::mirror_name(&repo.namespace, &repo.repo).unwrap_or_default()
            ),
            None => String::new(),
        };
        rows.push(RepoRow {
            namespace: repo.namespace.clone(),
            repo: repo.repo.clone(),
            target,
            enabled: chosen.enabled,
            result: results
                .get(&(repo.namespace.clone(), repo.repo.clone()))
                .cloned(),
        });
    }

    Ok(RepoList {
        query: query.q.trim().to_string(),
        page,
        pages,
        matches: matching.len(),
        total: repos.len(),
        rows,
    })
}

/// How the public repositories' mirrors stand now.
async fn load_summary(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
    login: Option<&str>,
) -> Result<Summary, String> {
    let db = auth_state.db();
    let repos = github_mirror::public_repositories(db, server.project_root()).await?;
    let results: HashMap<(String, String), MirrorRepoStatus> = db
        .list_github_mirror_results()
        .await?
        .into_iter()
        .map(|result| ((result.namespace.clone(), result.repo.clone()), result))
        .collect();

    let mut summary = Summary {
        public: repos.len(),
        ..Summary::default()
    };
    let mut owners: BTreeMap<String, usize> = BTreeMap::new();
    for repo in &repos {
        let chosen = db.github_mirror_repo_settings(&repo.repo_id).await?;
        if let Some(owner) = chosen.owner.clone().or_else(|| login.map(str::to_string)) {
            *owners.entry(owner).or_default() += 1;
        }
        if !chosen.enabled {
            continue;
        }
        summary.on += 1;
        match results.get(&(repo.namespace.clone(), repo.repo.clone())) {
            None => summary.waiting += 1,
            Some(result) if result.succeeded => summary.mirrored += 1,
            Some(_) => summary.failed += 1,
        }
    }
    summary.owners = owners.into_iter().collect();
    Ok(summary)
}

/// The bulk actions of step 3: the summary, and the owners to choose from when a token
/// is saved.
async fn load_bulk(
    server: &config::Server,
    auth_state: &web::Data<TwigContext>,
) -> Result<BulkState, String> {
    let login = load_account(auth_state, None).await?.login;
    let summary = load_summary(server, auth_state, login.as_deref()).await?;
    let has_token = login.is_some();
    let owners = match login {
        Some(_) => match github_mirror::owner_choices(server.github(), auth_state.db()).await {
            Ok(choices) => Some(choices),
            Err(error) => {
                log::error!("Failed to list GitHub mirror owners: {error}");
                None
            }
        },
        None => None,
    };
    Ok(BulkState {
        summary,
        has_token,
        owners,
        owner_notice: None,
        secret_notice: None,
    })
}

/// Sets the owner of every public repository's mirror, then mirrors them to it. Mirrors
/// already on the previous owner are left in place.
#[post("/manage/github/owner")]
pub async fn set_github_mirror_owner_on_all(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    form: web::Form<OwnerForm>,
) -> HttpResponse {
    if let Err(response) = require_admin(&req, &server, &auth_state).await {
        return response;
    }
    let db = auth_state.db();
    let owner_notice =
        match github_mirror::set_owner_on_all_mirrors(db, server.project_root(), form.owner.trim())
            .await
        {
            Ok((owner, changed)) => {
                match github_mirror::queue_all(server.clone(), db.clone()).await {
                    Ok(_) => AllOwnerNotice::Set { owner, changed },
                    Err(error) => AllOwnerNotice::Failed(error),
                }
            }
            Err(error) => AllOwnerNotice::Failed(error),
        };
    match load_bulk(&server, &auth_state).await {
        Ok(mut state) => {
            state.owner_notice = Some(owner_notice);
            HttpResponse::Ok().content_type("text/html").body(
                maud::html! {
                    (render_bulk_owner(&state))
                    (render_progress(&github_mirror::progress(), true))
                }
                .into_string(),
            )
        }
        Err(error) => internal(&error),
    }
}

/// The address of the page for a search and a page of results.
fn page_href(query: &str, page: usize) -> String {
    let mut url = reqwest::Url::parse("https://twig.invalid/manage/github").expect("a fixed URL");
    {
        let mut pairs = url.query_pairs_mut();
        if !query.is_empty() {
            pairs.append_pair("q", query);
        }
        if page > 1 {
            pairs.append_pair("page", &page.to_string());
        }
    }
    match url.query().filter(|query| !query.is_empty()) {
        Some(query) => format!("/manage/github?{query}"),
        None => "/manage/github".to_string(),
    }
}

/// The progress of the bulk actions. While a job runs, it polls for the next state.
pub(super) fn render_progress(progress: &Progress, out_of_band: bool) -> maud::Markup {
    let running = progress.is_running();
    maud::html! {
        div
            id="github-progress"
            class="twig-stack twig-stack--tight"
            hx-get=[running.then_some("/manage/github/progress")]
            hx-trigger=[running.then_some("every 2s")]
            hx-swap=[running.then_some("outerHTML")]
            hx-swap-oob=[out_of_band.then_some("true")]
        {
            @if running {
                p class="twig-body-sm" {
                    "Running: " (progress.done) " of " (progress.total) " repositories done."
                }
            } @else if progress.total == 0 {
                p class="twig-body-sm twig-ink-secondary" {
                    "No bulk action has run since the server started."
                }
            } @else {
                p class="twig-body-sm" {
                    "Last bulk action finished: " (progress.done) " of " (progress.total) " repositories done."
                }
            }
            @if progress.total > 0 {
                progress class="twig-progress" max=(progress.total) value=(progress.done) aria-label="Repositories done" {}
                p class="twig-row-meta" {
                    (progress.mirrored) " mirrored, " (progress.failed) " failed, " (progress.skipped) " skipped."
                }
            }
        }
    }
}

fn render_overview(summary: &Summary, login: Option<&str>) -> maud::Markup {
    let off = summary.public - summary.on;
    let owners = summary
        .owners
        .iter()
        .map(|(owner, count)| format!("{owner} ({count})"))
        .collect::<Vec<_>>()
        .join(", ");
    maud::html! {
        section id="github-overview" class="twig-panel" aria-labelledby="github-overview-heading" {
            header class="twig-panel-head" {
                h1 class="twig-eyebrow" id="github-overview-heading" { "Current state" }
                p class="twig-row-meta" {
                    "How the public repositories are mirrored, and the progress of the last bulk action."
                }
            }
            div class="twig-panel-body twig-stack" {
                @if summary.public == 0 {
                    p class="twig-empty-body" { "There are no public repositories." }
                } @else {
                    div class="twig-field" {
                        span class="twig-label" { "Repositories" }
                        p class="twig-body" {
                            (summary.public) " public, " (summary.on) " with mirroring on, " (off) " off."
                        }
                    }
                    @if login.is_some() {
                        div class="twig-field" {
                            span class="twig-label" { "Mirrors" }
                            p class="twig-body" {
                                (summary.mirrored) " mirrored, " (summary.failed) " failed, "
                                (summary.waiting) " not mirrored yet."
                            }
                        }
                        @if !owners.is_empty() {
                            div class="twig-field" {
                                span class="twig-label" { "Owners" }
                                p class="twig-body twig-break" { (owners) }
                            }
                        }
                    } @else {
                        p class="twig-body-sm twig-ink-secondary" {
                            "Mirroring is off, because no GitHub token is saved."
                        }
                    }
                }
                (render_progress(&github_mirror::progress(), false))
            }
        }
    }
}

fn render_account(state: &AccountState) -> maud::Markup {
    let placeholder = if state.login.is_some() {
        "Enter a new token to replace the saved one"
    } else {
        "Paste a GitHub token"
    };
    maud::html! {
        section id="github-account" class="twig-panel" aria-labelledby="github-account-heading" {
            header class="twig-panel-head" {
                h1 class="twig-eyebrow" id="github-account-heading" { "1. GitHub account" }
                p class="twig-row-meta" {
                    "Mirrors are pushed with this token. After a push to Twig, a public repository "
                    "is pushed to its mirror on GitHub, named {namespace}-{repo}-mirror under the "
                    "owner chosen for it. Private repositories are never mirrored."
                }
            }
            div class="twig-panel-body twig-stack" {
                @if let Some(notice) = &state.notice {
                    (render_account_notice(notice))
                }
                (split(
                    maud::html! {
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
                    },
                    maud::html! {
                        form
                            class="twig-form"
                            hx-post="/manage/github/token"
                            hx-target="#github-account"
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
                                "The token must be able to create public repositories and push their contents, "
                                "and to manage their secrets and delete them. It is stored on this server and "
                                "is never shown again."
                            }
                            div class="twig-form-actions" {
                                button class="twig-btn twig-btn--primary" type="submit" { "Save token" }
                            }
                        }
                        @if state.login.is_some() {
                            div class="twig-form-actions" {
                                form
                                    hx-post="/manage/github/mirror-all"
                                    hx-target="#github-account"
                                    hx-swap="outerHTML"
                                {
                                    button class="twig-btn twig-btn--ghost" type="submit" { "Mirror all public repositories now" }
                                }
                                form
                                    hx-post="/manage/github/token/delete"
                                    hx-target="#github-account"
                                    hx-swap="outerHTML"
                                    hx-confirm="Turn off GitHub mirroring? The saved token will be deleted."
                                {
                                    button class="twig-btn twig-btn--ghost" type="submit" { "Turn off mirroring" }
                                }
                            }
                        }
                    },
                ))
            }
        }
    }
}

fn render_account_notice(notice: &AccountNotice) -> maud::Markup {
    match notice {
        AccountNotice::Saved { login } => render_success(&format!(
            "Token saved. Public repositories will be mirrored to GitHub as {login}."
        )),
        AccountNotice::Removed => render_success("Mirroring is off."),
        AccountNotice::Queued(0) => render_success("There are no public repositories to mirror."),
        AccountNotice::Queued(count) => render_success(&format!(
            "Mirrors of {count} public repositories are running in the background. Repositories whose mirror is off are skipped."
        )),
        AccountNotice::Failed(error) => render_error(error),
    }
}

fn render_repositories(list: &RepoList) -> maud::Markup {
    maud::html! {
        section id="github-repositories" class="twig-panel" aria-labelledby="github-repositories-heading" {
            header class="twig-panel-head" {
                h1 class="twig-eyebrow" id="github-repositories-heading" { "2. Repositories" }
                p class="twig-row-meta" {
                    "Public repositories and their mirrors. Choose Manage on one to set its owner, "
                    "turn its mirror on or off, and set its secrets."
                }
            }
            div class="twig-panel-body twig-stack" {
                (split(
                    maud::html! {
                        @if list.total == 0 {
                            p class="twig-empty-body" { "There are no public repositories." }
                        } @else if list.matches == 0 {
                            p class="twig-empty-body" { "No repository matches \"" (list.query) "\"." }
                        } @else {
                            p class="twig-row-meta" {
                                "Showing " (list.rows.len()) " of " (list.matches) " matching repositories"
                                @if list.matches != list.total { " (" (list.total) " public in all)" }
                                "."
                            }
                        }
                    },
                    maud::html! {
                        form class="twig-search" role="search" method="get" action="/manage/github" {
                            input
                                class="twig-input"
                                type="search"
                                name="q"
                                value=(list.query)
                                placeholder="Search by namespace or repository"
                                aria-label="Search repositories"
                                autocomplete="off";
                            button class="twig-btn twig-btn--ghost" type="submit" { "Search" }
                            @if !list.query.is_empty() {
                                a class="twig-btn twig-btn--ghost" href=(page_href("", 1)) { "Clear" }
                            }
                        }
                    },
                ))

                @if list.total > 0 && list.matches > 0 {
                    div class="twig-table-scroll" {
                        table class="twig-table" {
                            thead {
                                tr {
                                    th scope="col" { "Repository" }
                                    th scope="col" { "GitHub mirror" }
                                    th scope="col" { "Mirror" }
                                    th scope="col" { "Last result" }
                                    th scope="col" { "" }
                                }
                            }
                            tbody {
                                @for row in &list.rows {
                                    @let key = format!("{}/{}", row.namespace, row.repo);
                                    tr {
                                        td class="twig-data" { (key) }
                                        td class="twig-data" {
                                            @if row.target.is_empty() { "—" } @else { (row.target) }
                                        }
                                        td { (if row.enabled { "On" } else { "Off" }) }
                                        td { (result_text(row.enabled, row.result.as_ref())) }
                                        td {
                                            a class="twig-btn twig-btn--ghost"
                                                href=(format!("/manage/github/repos/{key}")) {
                                                "Manage"
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    @if list.pages > 1 {
                        nav class="twig-search" aria-label="Repository pages" {
                            @if list.page > 1 {
                                a class="twig-btn twig-btn--ghost"
                                    href=(page_href(&list.query, list.page - 1)) { "Previous" }
                            }
                            span class="twig-row-meta" { "Page " (list.page) " of " (list.pages) }
                            @if list.page < list.pages {
                                a class="twig-btn twig-btn--ghost"
                                    href=(page_href(&list.query, list.page + 1)) { "Next" }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn render_bulk(state: &BulkState) -> maud::Markup {
    maud::html! {
        section id="github-bulk" class="twig-panel" aria-labelledby="github-bulk-heading" {
            header class="twig-panel-head" {
                h1 class="twig-eyebrow" id="github-bulk-heading" { "3. Bulk actions" }
                p class="twig-row-meta" {
                    "Each action applies to every public repository at once. Private repositories are never changed."
                }
            }
            div class="twig-panel-body twig-stack" {
                (render_bulk_owner(state))
                (render_bulk_secrets(state))
            }
        }
    }
}

fn render_bulk_owner(state: &BulkState) -> maud::Markup {
    let total = state.summary.public;
    maud::html! {
        div id="github-bulk-owner" class="twig-stack" {
            h2 class="twig-subsection" { "Owner of every mirror" }
            p class="twig-row-meta" {
                "Moves every public repository to one owner: its mirror is pushed there now, and the "
                "next push uses it. Mirrors already on another owner are not deleted. Remove them on "
                "the repository's page when they are no longer wanted."
            }
            @if let Some(notice) = &state.owner_notice {
                (render_all_owner_notice(notice))
            }
            @if !state.has_token {
                p class="twig-body-sm twig-ink-secondary" {
                    "Save a GitHub token in step 1 first."
                }
            } @else if let Some(choices) = &state.owners {
                (split(
                    maud::html! {
                        div class="twig-field" {
                            span class="twig-label" { "Owners" }
                            @if state.summary.owners.is_empty() {
                                p class="twig-body twig-ink-tertiary" { "There are no public repositories." }
                            } @else {
                                ul class="twig-stack twig-stack--tight" {
                                    @for (owner, count) in &state.summary.owners {
                                        li class="twig-body-sm" {
                                            code class="twig-data" { (owner) }
                                            " owns " (count) " of " (total) " repositories"
                                        }
                                    }
                                }
                            }
                        }
                    },
                    maud::html! {
                        form
                            class="twig-form"
                            hx-post="/manage/github/owner"
                            hx-target="#github-bulk-owner"
                            hx-swap="outerHTML"
                            hx-confirm=(format!(
                                "Set the owner of all {total} public repositories to the chosen owner and mirror them there now?"
                            ))
                        {
                            div class="twig-field" {
                                label class="twig-label" for="all-owner" { "Owner" }
                                select class="twig-input" name="owner" id="all-owner" {
                                    @for option in owner_options(choices, &choices.account) {
                                        option value=(option) { (option) }
                                    }
                                }
                            }
                            @if let Some(error) = &choices.organizations_error {
                                p class="twig-body-sm twig-ink-secondary" { "The organizations could not be listed: " (error) }
                            }
                            div class="twig-form-actions" {
                                button class="twig-btn twig-btn--primary" type="submit" { "Set owner on all mirrors" }
                            }
                        }
                    },
                ))
            }
        }
    }
}

fn render_all_owner_notice(notice: &AllOwnerNotice) -> maud::Markup {
    match notice {
        AllOwnerNotice::Set { owner, changed } => render_success(&format!(
            "Owner set to {owner} on {changed} public repositories. Their mirrors are running in the background, and mirrors that are off stay off until turned on. Mirrors on the previous owners were not deleted."
        )),
        AllOwnerNotice::Failed(error) => render_error(error),
    }
}

fn render_bulk_secrets(state: &BulkState) -> maud::Markup {
    let on = state.summary.on;
    let off = state.summary.public - on;
    maud::html! {
        div id="github-bulk-secrets" class="twig-stack" {
            h2 class="twig-subsection" { "Secret on every mirror" }
            p class="twig-row-meta" {
                "Sets one secret on the mirror of every public repository whose mirror is on. Each "
                "value is sealed to that mirror's own key and is never shown again."
            }
            @if let Some(notice) = &state.secret_notice {
                (render_all_notice(notice))
            }
            @if !state.has_token {
                p class="twig-body-sm twig-ink-secondary" {
                    "Save a GitHub token in step 1 first."
                }
            } @else {
                (split(
                    maud::html! {
                        div class="twig-field" {
                            span class="twig-label" { "Mirrors" }
                            p class="twig-body" {
                                (on) " mirrors are on and will get the secret. " (off) " are off and will be skipped."
                            }
                        }
                    },
                    maud::html! {
                        @if on == 0 {
                            p class="twig-empty-body" { "No mirror is on, so there is no mirror to set a secret on." }
                        } @else {
                            form
                                class="twig-form"
                                hx-post="/manage/github/secrets"
                                hx-target="#github-bulk-secrets"
                                hx-swap="outerHTML"
                                hx-confirm=(format!("Set this secret on the {on} mirrors that are on?"))
                            {
                                div class="twig-field" {
                                    label class="twig-label" for="all-secret-name" { "Name" }
                                    input
                                        class="twig-input"
                                        type="text"
                                        name="name"
                                        id="all-secret-name"
                                        required
                                        autocomplete="off"
                                        spellcheck="false"
                                        placeholder="DEPLOY_KEY";
                                }
                                div class="twig-field" {
                                    label class="twig-label" for="all-secret-value" { "Value" }
                                    input
                                        class="twig-input"
                                        type="password"
                                        name="value"
                                        id="all-secret-value"
                                        required
                                        autocomplete="new-password"
                                        spellcheck="false";
                                }
                                p class="twig-body-sm twig-ink-secondary" {
                                    "A name that is already set on a mirror gets the new value there. Names use "
                                    "letters, digits and underscores."
                                }
                                div class="twig-form-actions" {
                                    button class="twig-btn twig-btn--primary" type="submit" { "Save on all mirrors" }
                                }
                            }
                        }
                    },
                ))
            }
        }
    }
}

fn render_all_notice(notice: &AllNotice) -> maud::Markup {
    match notice {
        AllNotice::Failed(error) => render_error(error),
        AllNotice::Set { name, results, off } => {
            let total = results.len();
            let failed: Vec<&MirrorSecretResult> = results
                .iter()
                .filter(|result| result.result.is_err())
                .collect();
            let saved = total - failed.len();
            let skipped = if *off == 0 {
                String::new()
            } else {
                format!(" {off} whose mirror is off were skipped.")
            };
            maud::html! {
                @if total == 0 {
                    (render_error(&format!("No mirror is on, so no mirror was set.{skipped}")))
                } @else if failed.is_empty() {
                    (render_success(&format!(
                        "Saved {name} on {total} mirrors.{skipped} The value cannot be read back here."
                    )))
                } @else {
                    (render_error(&format!(
                        "Saved {name} on {saved} of {total} mirrors. {} failed, listed below.{skipped}",
                        failed.len()
                    )))
                    ul class="twig-stack" {
                        @for result in &failed {
                            li class="twig-data" {
                                (result.repo.namespace) "/" (result.repo.repo) ": "
                                (result.result.as_ref().err().map_or("", String::as_str))
                            }
                        }
                    }
                }
            }
        }
    }
}
