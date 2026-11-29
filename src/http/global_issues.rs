//! The global Issues page at `/issues`: issues from every repository the viewer may
//! read, newest first. It takes the same state, search, and account filters as a
//! repository's Issues tab. Visibility and every rule come from `crate::issues`.
//!
//! `/issues/new` picks the repository a new issue goes in, then hands off to that
//! repository's own New issue form, which does the opening.

use std::collections::HashMap;

use actix_web::{HttpRequest, HttpResponse, Result as AwResult, get, http::header::LOCATION, web};
use maud::{Markup, html};

use crate::{
    auth::{NamespacePermission, TwigContext, permissions},
    config,
    db::{
        Database,
        issues::{Issue, IssueFilter, IssueProgress, IssueState},
    },
    http::view::{percent_encode, render_error, render_layout},
    issues::{self, AccountFilter, Viewer, VisibleRepo},
};

/// Issues per page.
const PAGE_SIZE: u32 = 50;

#[derive(serde::Deserialize)]
pub struct GlobalIssuesQuery {
    state: Option<String>,
    view: Option<String>,
    q: Option<String>,
    author: Option<String>,
    assignee: Option<String>,
    page: Option<u32>,
}

/// The view as the visitor asked for it. Kept for the form, the links, and the pager.
struct View {
    /// `open`, `closed`, or `all`. The list uses it; the board shows every state.
    state: &'static str,
    /// The board rather than the list.
    board: bool,
    q: String,
    author: String,
    assignee: String,
    /// One-based.
    page: u32,
}

impl View {
    fn from_query(query: &GlobalIssuesQuery) -> Self {
        let trimmed =
            |value: &Option<String>| value.as_deref().unwrap_or_default().trim().to_string();
        let state = match query.state.as_deref() {
            Some("closed") => "closed",
            Some("all") => "all",
            _ => "open",
        };
        Self {
            state,
            board: query.view.as_deref() == Some("board"),
            q: trimmed(&query.q),
            author: trimmed(&query.author),
            assignee: trimmed(&query.assignee),
            page: query.page.unwrap_or(1).max(1),
        }
    }

    /// A link to `/issues` that keeps the search and account filters in place. The list
    /// link names a state and a page; the board link names neither.
    fn link(&self, board: bool, state: &str, page: u32) -> String {
        let mut pairs = vec![if board {
            ("view", "board".to_string())
        } else {
            ("state", state.to_string())
        }];
        if !self.q.is_empty() {
            pairs.push(("q", self.q.clone()));
        }
        if !self.author.is_empty() {
            pairs.push(("author", self.author.clone()));
        }
        if !self.assignee.is_empty() {
            pairs.push(("assignee", self.assignee.clone()));
        }
        if !board && page > 1 {
            pairs.push(("page", page.to_string()));
        }
        let query = pairs
            .iter()
            .map(|(key, value)| format!("{key}={}", percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        format!("/issues?{query}")
    }
}

/// A column of the board: open issues at one progress, or every closed issue.
#[derive(Clone, Copy)]
enum Column {
    Open(IssueProgress),
    Closed,
}

impl Column {
    /// The columns, left to right.
    const ALL: [Column; 4] = [
        Column::Open(IssueProgress::Todo),
        Column::Open(IssueProgress::InProgress),
        Column::Open(IssueProgress::InReview),
        Column::Closed,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Open(progress) => progress.as_str(),
            Self::Closed => "closed",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Open(progress) => progress.label(),
            Self::Closed => "Closed",
        }
    }

    /// The filter that selects this column's issues from `base`.
    fn filter(self, base: &IssueFilter) -> IssueFilter {
        match self {
            Self::Open(progress) => IssueFilter {
                state: Some(IssueState::Open),
                progress: Some(progress),
                ..base.clone()
            },
            Self::Closed => IssueFilter {
                state: Some(IssueState::Closed),
                progress: None,
                ..base.clone()
            },
        }
    }
}

/// One listed issue with the names its row shows.
struct Row {
    issue: Issue,
    namespace: String,
    repo: String,
    author: String,
}

/// What the page shows for one view. The counts are the same for both views.
struct Listing {
    open: u64,
    closed: u64,
    body: Body,
}

enum Body {
    /// One page of the list.
    List { rows: Vec<Row>, has_more: bool },
    /// Every column of the board, left to right.
    Board(Vec<BoardColumn>),
}

/// One board column: its newest issues, and how many issues it holds in all.
struct BoardColumn {
    column: Column,
    rows: Vec<Row>,
    total: u64,
}

/// The signed-in visitor.
struct Visitor {
    user_id: String,
    username: String,
    is_site_admin: bool,
}

impl Visitor {
    /// The visitor behind the request's session, or `None` for an anonymous visitor.
    async fn from_request(
        req: &HttpRequest,
        server: &config::Server,
        auth_state: &TwigContext,
    ) -> Option<Self> {
        let user_id = auth_state.user_id_from_request(req).await?;
        let user = auth_state.db().get_user_by_id(&user_id).await.ok()??;
        Some(Self {
            is_site_admin: server.is_configured_admin(&user.username),
            user_id: user.id,
            username: user.username,
        })
    }

    fn viewer(&self) -> Viewer<'_> {
        Viewer {
            user_id: &self.user_id,
            is_site_admin: self.is_site_admin,
        }
    }
}

/// `GET /issues`: the global Issues list.
#[get("/issues")]
pub async fn issues_page(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    query: web::Query<GlobalIssuesQuery>,
) -> AwResult<Markup> {
    let db = auth_state.db();
    let visitor = Visitor::from_request(&req, &server, &auth_state).await;
    let viewer = visitor.as_ref().map(Visitor::viewer);
    let view = View::from_query(&query);

    let content = match load(db, server.project_root(), viewer.as_ref(), &view).await {
        Ok(listing) => render(&view, &listing, visitor.is_some()),
        Err(error) => {
            log::error!("Failed to load the global issue list: {error}");
            render_error("Issues could not be loaded.")
        }
    };
    let username = visitor.as_ref().map(|visitor| visitor.username.as_str());
    Ok(render_layout(&content, username, Some("Issues")))
}

#[derive(serde::Deserialize)]
pub struct NewIssueQuery {
    /// `namespace/repo`, once the visitor has chosen one.
    repo: Option<String>,
}

/// `GET /issues/new`: picks the repository a new issue goes in. Naming one the viewer may
/// open an issue in sends them to that repository's New issue form.
#[get("/issues/new")]
pub async fn new_issue_page(
    req: HttpRequest,
    server: web::Data<config::Server>,
    auth_state: web::Data<TwigContext>,
    query: web::Query<NewIssueQuery>,
) -> AwResult<HttpResponse> {
    let db = auth_state.db();
    let visitor = Visitor::from_request(&req, &server, &auth_state).await;
    let chosen = query.repo.as_deref().unwrap_or_default().trim().to_string();

    let repos = match &visitor {
        Some(visitor) => openable_repos(db, server.project_root(), &visitor.viewer()).await,
        None => Ok(Vec::new()),
    };
    let page = match repos {
        Ok(repos) => {
            if let Some(repo) = repos.iter().find(|repo| full_name(repo) == chosen) {
                return Ok(HttpResponse::SeeOther()
                    .insert_header((
                        LOCATION,
                        format!("/{}/{}/issues/new", repo.namespace, repo.repo),
                    ))
                    .finish());
            }
            let refused = !chosen.is_empty();
            render_picker(visitor.is_some(), &repos, refused)
        }
        Err(error) => {
            log::error!("Failed to load the repositories for a new issue: {error}");
            render_error("Issues could not be loaded.")
        }
    };
    let username = visitor.as_ref().map(|visitor| visitor.username.as_str());
    let html = render_layout(&page, username, Some("New issue")).into_string();
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

/// The repositories the viewer may open an issue in: those they may read, in a namespace
/// where they may view. A public repository in someone else's namespace is listed on the
/// Issues page, but opening an issue there is refused, so the picker leaves it out.
async fn openable_repos(
    db: &Database,
    root: &str,
    viewer: &Viewer<'_>,
) -> Result<Vec<VisibleRepo>, String> {
    let repos = issues::visible_repos(db, root, Some(viewer))
        .await
        .map_err(|error| format!("{error:?}"))?;
    let mut may_open: HashMap<String, bool> = HashMap::new();
    let mut openable = Vec::new();
    for repo in repos {
        let allowed = if let Some(allowed) = may_open.get(&repo.namespace).copied() {
            allowed
        } else {
            let allowed = permissions::has(
                db,
                viewer.user_id,
                &repo.namespace,
                viewer.is_site_admin,
                NamespacePermission::ViewNamespace,
            )
            .await?;
            may_open.insert(repo.namespace.clone(), allowed);
            allowed
        };
        if allowed {
            openable.push(repo);
        }
    }
    openable.sort_by_key(full_name);
    Ok(openable)
}

/// A repository as the picker names it: `namespace/repo`.
fn full_name(repo: &VisibleRepo) -> String {
    format!("{}/{}", repo.namespace, repo.repo)
}

/// The page that picks a repository for a new issue. A visitor who is not signed in gets
/// a sign-in notice; one with no repository to open an issue in gets an empty state.
fn render_picker(signed_in: bool, repos: &[VisibleRepo], refused: bool) -> Markup {
    html! {
        section class="twig-pagehead" {
            h1 class="twig-section" { "New issue" }
        }
        div class="twig-stack" {
            @if !signed_in {
                div class="twig-empty" {
                    p class="twig-eyebrow" { "SIGN IN" }
                    p class="twig-empty-body" { "Sign in to open an issue." }
                }
            } @else if repos.is_empty() {
                div class="twig-empty" {
                    p class="twig-eyebrow" { "NO REPOSITORIES" }
                    p class="twig-empty-body" { "You cannot open an issue in any repository." }
                }
            } @else {
                @if refused {
                    div class="twig-notice twig-notice--danger" role="alert" {
                        p class="twig-eyebrow" { "ERROR" }
                        p class="twig-notice-body" { "Choose a repository you can open an issue in." }
                    }
                }
                form class="twig-form" method="get" action="/issues/new" {
                    label class="twig-label" for="issue-repo" { "Repository" }
                    select id="issue-repo" class="twig-input twig-input--mono" name="repo" required {
                        @for repo in repos {
                            option value=(full_name(repo)) { (full_name(repo)) }
                        }
                    }
                    div class="twig-form-actions" {
                        button type="submit" class="twig-btn twig-btn--primary" { "Continue" }
                        a class="twig-btn" href="/issues" { "Cancel" }
                    }
                }
            }
        }
    }
}

/// Loads the counts and the issues for the view, across every repository the viewer may
/// read.
async fn load(
    db: &Database,
    root: &str,
    viewer: Option<&Viewer<'_>>,
    view: &View,
) -> Result<Listing, String> {
    let repos = issues::visible_repos(db, root, viewer)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let repo_ids: Vec<String> = repos.iter().map(|repo| repo.repo_id.clone()).collect();
    let (open, closed) = db.count_issues_by_state_in_repos(&repo_ids).await?;

    let author = issues::account_filter(db, Some(&view.author))
        .await
        .map_err(|error| format!("{error:?}"))?;
    let assignee = issues::account_filter(db, Some(&view.assignee))
        .await
        .map_err(|error| format!("{error:?}"))?;

    // A name that matches no account lists nothing, rather than everything.
    let names_no_one =
        matches!(author, AccountFilter::NoOne) || matches!(assignee, AccountFilter::NoOne);
    let base = IssueFilter {
        query: (!view.q.is_empty()).then(|| view.q.clone()),
        author_user_id: only_id(author),
        assignee_user_id: only_id(assignee),
        limit: PAGE_SIZE,
        offset: 0,
        ..Default::default()
    };

    let body = if view.board {
        let mut columns = Vec::with_capacity(Column::ALL.len());
        for column in Column::ALL {
            let (rows, total) = if names_no_one {
                (Vec::new(), 0)
            } else {
                let filter = column.filter(&base);
                let (found, _) = db.list_issues_in_repos(&repo_ids, &filter).await?;
                let total = db.count_issues_in_repos(&repo_ids, &filter).await?;
                (attach_names(db, &repos, found).await, total)
            };
            columns.push(BoardColumn {
                column,
                rows,
                total,
            });
        }
        Body::Board(columns)
    } else if names_no_one {
        Body::List {
            rows: Vec::new(),
            has_more: false,
        }
    } else {
        let filter = IssueFilter {
            state: match view.state {
                "closed" => Some(IssueState::Closed),
                "all" => None,
                _ => Some(IssueState::Open),
            },
            offset: (view.page - 1).saturating_mul(PAGE_SIZE),
            ..base
        };
        let (found, has_more) = db.list_issues_in_repos(&repo_ids, &filter).await?;
        Body::List {
            rows: attach_names(db, &repos, found).await,
            has_more,
        }
    };
    Ok(Listing { open, closed, body })
}

/// The account ID an account filter names, if it names one.
fn only_id(filter: AccountFilter) -> Option<String> {
    match filter {
        AccountFilter::Only(id) => Some(id),
        AccountFilter::Anyone | AccountFilter::NoOne => None,
    }
}

/// Pairs each issue with its repository's names and its author's username. A repository
/// missing from `repos` cannot be linked, so its issue is left out.
async fn attach_names(db: &Database, repos: &[VisibleRepo], found: Vec<Issue>) -> Vec<Row> {
    let by_id: HashMap<&str, &VisibleRepo> = repos
        .iter()
        .map(|repo| (repo.repo_id.as_str(), repo))
        .collect();
    let mut authors: HashMap<String, String> = HashMap::new();
    let mut rows = Vec::with_capacity(found.len());
    for issue in found {
        let Some(repo) = by_id.get(issue.repo_id.as_str()) else {
            continue;
        };
        if !authors.contains_key(&issue.author_user_id) {
            let name = match db.get_user_by_id(&issue.author_user_id).await {
                Ok(Some(user)) => user.username,
                _ => "unknown".to_string(),
            };
            authors.insert(issue.author_user_id.clone(), name);
        }
        let author = authors[&issue.author_user_id].clone();
        rows.push(Row {
            namespace: repo.namespace.clone(),
            repo: repo.repo.clone(),
            author,
            issue,
        });
    }
    rows
}

fn render(view: &View, listing: &Listing, signed_in: bool) -> Markup {
    let state_tab = |value: &str, label: String| {
        html! {
            a class="twig-pr-filter" href=(view.link(false, value, 1))
                aria-current=[(!view.board && view.state == value).then_some("page")] {
                (label)
            }
        }
    };
    let view_tab = |board: bool, label: &str| {
        html! {
            a class="twig-pr-filter" href=(view.link(board, view.state, 1))
                aria-current=[(view.board == board).then_some("page")] {
                (label)
            }
        }
    };
    html! {
        // Marks the page as wide, so the board's columns get room. See `.twig-wide` in
        // twig.css.
        div class="twig-wide" {
        section class="twig-pagehead" {
            h1 class="twig-section" { "Issues" }
        }
        div class="twig-stack" {
            div class="twig-pr-toolbar" {
                nav class="twig-pr-filters" aria-label="Issue view" {
                    (view_tab(false, "List"))
                    (view_tab(true, "Board"))
                }
                @if !view.board {
                    nav class="twig-pr-filters" aria-label="Issue state" {
                        (state_tab("open", format!("{} Open", listing.open)))
                        (state_tab("closed", format!("{} Closed", listing.closed)))
                        (state_tab("all", "All".to_string()))
                    }
                }
                @if signed_in {
                    a class="twig-btn twig-btn--primary" href="/issues/new" { "New issue" }
                }
            }
            form class="twig-search twig-issue-filters" role="search" method="get" action="/issues" {
                @if view.board {
                    input type="hidden" name="view" value="board";
                } @else {
                    input type="hidden" name="state" value=(view.state);
                }
                label class="twig-sr" for="issue-search" { "Search issues" }
                input id="issue-search" class="twig-input" type="search" name="q" value=(view.q) placeholder="Search issues";
                label class="twig-sr" for="issue-author" { "Author" }
                input id="issue-author" class="twig-input twig-input--mono twig-input--person" type="text" name="author" value=(view.author) placeholder="Author";
                label class="twig-sr" for="issue-assignee-filter" { "Assignee" }
                input id="issue-assignee-filter" class="twig-input twig-input--mono twig-input--person" type="text" name="assignee" value=(view.assignee) placeholder="Assignee";
                button type="submit" class="twig-btn" { "Filter" }
            }
            @match &listing.body {
                Body::List { rows, has_more } => {
                    @if rows.is_empty() {
                        div class="twig-empty" {
                            p class="twig-eyebrow" { "NO ISSUES" }
                            p class="twig-empty-body" {
                                "There are no issues in this view."
                            }
                        }
                    } @else {
                        section class="twig-panel twig-panel--flush" {
                            div class="twig-panel-body" {
                                @for row in rows {
                                    (issue_row(row))
                                }
                            }
                        }
                    }
                    @if view.page > 1 || *has_more {
                        nav class="twig-cluster" aria-label="Issue pages" {
                            @if view.page > 1 {
                                a class="twig-btn twig-btn--quiet" href=(view.link(false, view.state, view.page - 1)) { "Newer" }
                            }
                            @if *has_more {
                                a class="twig-btn twig-btn--quiet" href=(view.link(false, view.state, view.page + 1)) { "Older" }
                            }
                        }
                    }
                }
                Body::Board(columns) => {
                    (render_board(columns, signed_in))
                }
            }
        }
        }
    }
}

/// The board: one column per progress, then Closed. Each column shows its newest issues,
/// and how many issues it holds in all.
///
/// A signed-in visitor can drag a card to another column; `issue-board.js` posts the drop
/// to the issue's `move` route and moves the card once the server agrees. The server
/// decides who may move what, so a refused drop puts the card back and says why.
fn render_board(columns: &[BoardColumn], signed_in: bool) -> Markup {
    html! {
        @if signed_in {
            p class="twig-hint twig-board-help" { "Drag a card to another column to move the issue, or focus it and press Alt+Left or Alt+Right." }
            p class="twig-board-status twig-hint" role="status" aria-live="polite" {}
            script src=(crate::http::assets::url("issue-board.js")) defer {}
        }
        div class="twig-board" data-board-movable=[signed_in.then_some("true")] {
            @for board_column in columns {
                @let heading = format!("board-{}", board_column.column.key());
                section class="twig-board-column" aria-labelledby=(heading) data-column=(board_column.column.key()) {
                    header class="twig-board-head" {
                        h2 class="twig-label" id=(heading) {
                            (board_column.column.label())
                            " "
                            span class="twig-board-count" data-board-count { (board_column.total) }
                        }
                    }
                    // The list is there even when empty, so a card can be dropped into it.
                    ul class="twig-board-cards" {
                        @for row in &board_column.rows {
                            @let (namespace, repo, number) = (&row.namespace, &row.repo, row.issue.number);
                            li class="twig-board-card"
                                draggable=[signed_in.then_some("true")]
                                data-move=(format!("/{namespace}/{repo}/issues/{number}/move")) {
                                (board_card(row))
                            }
                        }
                    }
                    p class="twig-hint twig-board-empty" { "No issues" }
                    @if board_column.total > board_column.rows.len() as u64 {
                        p class="twig-hint" {
                            "Showing the newest " (board_column.rows.len()) " of " (board_column.total) "."
                        }
                    }
                }
            }
        }
    }
}

/// One issue on the board: its title, and where it lives.
fn board_card(row: &Row) -> Markup {
    let issue = &row.issue;
    let (namespace, repo, number) = (&row.namespace, &row.repo, issue.number);
    html! {
        a class="twig-board-card-title" href=(format!("/{namespace}/{repo}/issues/{number}")) {
            (issue.title)
        }
        div class="twig-row-meta" {
            (namespace) "/" (repo) " #" (number) " by " (row.author)
        }
    }
}

fn issue_row(row: &Row) -> Markup {
    let issue = &row.issue;
    let (label, key) = match issue.state {
        IssueState::Open => ("Open", "open"),
        IssueState::Closed => ("Closed", "closed"),
    };
    let (namespace, repo, number) = (&row.namespace, &row.repo, issue.number);
    let opened = issue.created_at.split('T').next().unwrap_or_default();
    html! {
        div class="twig-row twig-pr-row twig-issue-row" {
            div class="twig-pr-row-title" {
                span class="twig-pr-state" data-state=(key) { (label) }
                a href=(format!("/{namespace}/{repo}/issues/{number}")) { (issue.title) }
            }
            div class="twig-row-meta" {
                a href=(format!("/{namespace}/{repo}/issues")) { (namespace) "/" (repo) }
                " #" (number) " opened " (opened) " by " (row.author)
            }
        }
    }
}
