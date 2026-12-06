use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actix_web::{HttpRequest, HttpResponse, HttpServer};
use base64::Engine;
use dryoc::classic::crypto_box::{PublicKey, SecretKey, crypto_box_keypair, crypto_box_seal_open};
use dryoc::constants::CRYPTO_BOX_SEALBYTES;
use serde_json::json;

use super::*;

use super::repo_access_and_routes::init_private_repo;
use super::repo_git_http::start_network_git_server_for_config;
use crate::config::GithubEndpoints;
use crate::github_mirror::{
    Outcome, delete_mirror_secret, list_mirror_secrets, mirror_repo, queue_all, set_mirror_secret,
};

/// Stands in for the parts of the GitHub REST API the mirror uses. Repositories live
/// as bare directories under `root/{owner}/{name}.git`, which is also where the mirror
/// pushes to, so the tests can read what arrived.
#[derive(Clone)]
struct FakeGithub {
    root: PathBuf,
    token: String,
    secrets: FakeSecrets,
}

/// The key the fake publishes for secrets, and the secrets it has stored sealed to that
/// key, as GitHub keeps them. The tests hold the secret half to open what was sent.
#[derive(Clone)]
struct FakeSecrets {
    public_key: PublicKey,
    secret_key: SecretKey,
    /// Keyed by `owner/name/SECRET`.
    stored: Arc<Mutex<BTreeMap<String, String>>>,
}

impl FakeSecrets {
    /// The value stored under `owner/name` and `secret`, opened with the fake's key.
    fn open(&self, repo: &str, secret: &str) -> Option<String> {
        let sealed = self
            .stored
            .lock()
            .unwrap()
            .get(&format!("{repo}/{secret}"))
            .cloned()?;
        let ciphertext = base64::engine::general_purpose::STANDARD
            .decode(sealed)
            .unwrap();
        let mut message = vec![0; ciphertext.len() - CRYPTO_BOX_SEALBYTES];
        crypto_box_seal_open(
            &mut message,
            &ciphertext,
            &self.public_key,
            &self.secret_key,
        )
        .expect("the value was sealed to the fake's key");
        Some(String::from_utf8(message).unwrap())
    }
}

fn is_authorized(req: &HttpRequest, token: &str) -> bool {
    req.headers()
        .get("Authorization")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == format!("Bearer {token}"))
}

async fn fake_account(req: HttpRequest, github: web::Data<FakeGithub>) -> HttpResponse {
    if !is_authorized(&req, &github.token) {
        return HttpResponse::Unauthorized().json(json!({"message": "Bad credentials"}));
    }
    HttpResponse::Ok().json(json!({"login": "octo"}))
}

async fn fake_get_repo(
    req: HttpRequest,
    github: web::Data<FakeGithub>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    if !is_authorized(&req, &github.token) {
        return HttpResponse::Unauthorized().json(json!({"message": "Bad credentials"}));
    }
    let (owner, name) = path.into_inner();
    if github.root.join(owner).join(format!("{name}.git")).is_dir() {
        HttpResponse::Ok().json(json!({"name": name}))
    } else {
        HttpResponse::NotFound().json(json!({"message": "Not Found"}))
    }
}

async fn fake_create_repo(
    req: HttpRequest,
    github: web::Data<FakeGithub>,
    body: web::Json<serde_json::Value>,
) -> HttpResponse {
    if !is_authorized(&req, &github.token) {
        return HttpResponse::Unauthorized().json(json!({"message": "Bad credentials"}));
    }
    let name = body["name"].as_str().unwrap_or_default().to_string();
    if body["private"] != json!(false) {
        return HttpResponse::UnprocessableEntity()
            .json(json!({"message": "mirrors must be public"}));
    }
    let directory = github.root.join("octo").join(format!("{name}.git"));
    std::fs::create_dir_all(&directory).unwrap();
    let status = Command::new("git")
        .args(["init", "--bare", "--quiet"])
        .arg(&directory)
        .status()
        .unwrap();
    assert!(status.success(), "fake GitHub could not create {name}");
    HttpResponse::Created().json(json!({"name": name}))
}

fn repo_exists(github: &FakeGithub, owner: &str, name: &str) -> bool {
    github.root.join(owner).join(format!("{name}.git")).is_dir()
}

async fn fake_list_secrets(
    req: HttpRequest,
    github: web::Data<FakeGithub>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    if !is_authorized(&req, &github.token) {
        return HttpResponse::Unauthorized().json(json!({"message": "Bad credentials"}));
    }
    let (owner, name) = path.into_inner();
    if !repo_exists(&github, &owner, &name) {
        return HttpResponse::NotFound().json(json!({"message": "Not Found"}));
    }
    let prefix = format!("{owner}/{name}/");
    let secrets: Vec<_> = github
        .secrets
        .stored
        .lock()
        .unwrap()
        .keys()
        .filter_map(|key| key.strip_prefix(&prefix))
        .map(|secret| json!({"name": secret, "updated_at": "2026-12-06T00:00:00Z"}))
        .collect();
    HttpResponse::Ok().json(json!({"total_count": secrets.len(), "secrets": secrets}))
}

async fn fake_public_key(
    req: HttpRequest,
    github: web::Data<FakeGithub>,
    path: web::Path<(String, String)>,
) -> HttpResponse {
    if !is_authorized(&req, &github.token) {
        return HttpResponse::Unauthorized().json(json!({"message": "Bad credentials"}));
    }
    let (owner, name) = path.into_inner();
    if !repo_exists(&github, &owner, &name) {
        return HttpResponse::NotFound().json(json!({"message": "Not Found"}));
    }
    HttpResponse::Ok().json(json!({
        "key_id": "fake-key-1",
        "key": base64::engine::general_purpose::STANDARD.encode(github.secrets.public_key),
    }))
}

async fn fake_put_secret(
    req: HttpRequest,
    github: web::Data<FakeGithub>,
    path: web::Path<(String, String, String)>,
    body: web::Json<serde_json::Value>,
) -> HttpResponse {
    if !is_authorized(&req, &github.token) {
        return HttpResponse::Unauthorized().json(json!({"message": "Bad credentials"}));
    }
    let (owner, name, secret) = path.into_inner();
    if !repo_exists(&github, &owner, &name) {
        return HttpResponse::NotFound().json(json!({"message": "Not Found"}));
    }
    if body["key_id"] != json!("fake-key-1") {
        return HttpResponse::UnprocessableEntity().json(json!({"message": "unknown key_id"}));
    }
    let Some(encrypted) = body["encrypted_value"].as_str() else {
        return HttpResponse::UnprocessableEntity()
            .json(json!({"message": "encrypted_value is required"}));
    };
    github
        .secrets
        .stored
        .lock()
        .unwrap()
        .insert(format!("{owner}/{name}/{secret}"), encrypted.to_string());
    HttpResponse::Created().finish()
}

async fn fake_delete_secret(
    req: HttpRequest,
    github: web::Data<FakeGithub>,
    path: web::Path<(String, String, String)>,
) -> HttpResponse {
    if !is_authorized(&req, &github.token) {
        return HttpResponse::Unauthorized().json(json!({"message": "Bad credentials"}));
    }
    let (owner, name, secret) = path.into_inner();
    if !repo_exists(&github, &owner, &name) {
        return HttpResponse::NotFound().json(json!({"message": "Not Found"}));
    }
    let removed = github
        .secrets
        .stored
        .lock()
        .unwrap()
        .remove(&format!("{owner}/{name}/{secret}"));
    if removed.is_some() {
        HttpResponse::NoContent().finish()
    } else {
        HttpResponse::NotFound().json(json!({"message": "Not Found"}))
    }
}

/// Serves the fake API on an ephemeral port. It returns the base URL and the secrets the
/// fake holds.
async fn start_fake_github_with_secrets(root: PathBuf, token: &str) -> (String, FakeSecrets) {
    let (public_key, secret_key) = crypto_box_keypair();
    let secrets = FakeSecrets {
        public_key,
        secret_key,
        stored: Arc::default(),
    };
    let state = FakeGithub {
        root,
        token: token.to_string(),
        secrets: secrets.clone(),
    };
    let server = HttpServer::new(move || {
        App::new()
            .app_data(web::Data::new(state.clone()))
            .route("/user", web::get().to(fake_account))
            .route("/repos/{owner}/{name}", web::get().to(fake_get_repo))
            .route("/user/repos", web::post().to(fake_create_repo))
            .route(
                "/repos/{owner}/{name}/actions/secrets",
                web::get().to(fake_list_secrets),
            )
            .route(
                "/repos/{owner}/{name}/actions/secrets/public-key",
                web::get().to(fake_public_key),
            )
            .service(
                web::resource("/repos/{owner}/{name}/actions/secrets/{secret}")
                    .route(web::put().to(fake_put_secret))
                    .route(web::delete().to(fake_delete_secret)),
            )
    })
    .workers(1)
    .bind(("127.0.0.1", 0))
    .expect("bind fake GitHub");
    let address = server.addrs()[0];
    actix_web::rt::spawn(server.run());
    (format!("http://{address}"), secrets)
}

/// Serves the fake API on an ephemeral port and returns its base URL.
async fn start_fake_github(root: PathBuf, token: &str) -> String {
    start_fake_github_with_secrets(root, token).await.0
}

/// Runs `git` against a bare repository and returns the trimmed stdout, or `None` when
/// the ref does not exist.
fn read_ref(git_dir: &Path, refname: &str) -> Option<String> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "--verify", "--quiet", refname])
        .output()
        .unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Creates a public repository with one commit on `main` and returns that commit.
fn init_public_repo(path: &Path) -> String {
    std::fs::create_dir_all(path).unwrap();
    crate::git::repo::bare_init(path, "main", "Test", "test@example.com").unwrap();
    let sh = xshell::Shell::new().unwrap();
    let _dir = sh.push_dir(path);
    let blob = xshell::cmd!(sh, "git hash-object -w --stdin")
        .stdin("hello\n")
        .read()
        .unwrap();
    let tree = xshell::cmd!(sh, "git mktree")
        .stdin(format!("100644 blob {blob}\tREADME.md\n"))
        .read()
        .unwrap();
    let commit = xshell::cmd!(sh, "git commit-tree {tree} -m init")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .read()
        .unwrap();
    xshell::cmd!(sh, "git update-ref refs/heads/main {commit}")
        .run()
        .unwrap();
    commit
}

fn config_for(root: &Path, github_api: String, github_git: &Path) -> config::Server {
    config::Server::new(
        ("127.0.0.1".to_string(), 0),
        "debug".to_string(),
        root.to_string_lossy().into_owned(),
        root.with_extension("db").to_string_lossy().into_owned(),
        "test-key".to_string(),
        true,
    )
    .with_github_endpoints(GithubEndpoints {
        api: github_api,
        git: github_git.to_string_lossy().into_owned(),
    })
}

#[actix_web::test]
async fn a_push_to_a_public_repository_is_mirrored_to_github_in_the_background() {
    let root = std::env::temp_dir().join(format!("test_twig_github_push_{}", uuid::Uuid::new_v4()));
    let github_root = root.with_extension("github");
    std::fs::create_dir_all(&github_root).unwrap();
    let api = start_fake_github(github_root.clone(), "good-token").await;
    let config = config_for(&root, api, &github_root);
    let repository = root.join("public/example");
    std::fs::create_dir_all(&repository).unwrap();
    crate::git::repo::bare_init(&repository, "main", "Test", "test@example.com").unwrap();

    let (address, server_handle, db, database_path) = start_network_git_server_for_config(
        config,
        crate::http::body::RequestBodyLimits::default(),
    )
    .await;
    let owner = crate::auth::create_user(
        "mirror-owner".to_string(),
        "mirror-owner@example.com".to_string(),
        "owner-password",
    )
    .unwrap();
    db.create_user(&owner).await.unwrap();
    let namespace = crate::auth::create_namespace("public".to_string(), owner.id.clone());
    db.create_namespace(&namespace).await.unwrap();
    db.save_github_mirror_settings("good-token", "octo")
        .await
        .unwrap();

    let working_copy = root.with_extension("working-copy");
    let clone_url = format!("http://{address}/public/example.git");
    let push_url = format!("http://mirror-owner:owner-password@{address}/public/example.git");
    let working_path = working_copy.to_string_lossy().into_owned();
    let pushed_head = tokio::task::spawn_blocking(move || {
        let run = |args: &[&str]| {
            let output = Command::new("git").args(args).output().unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        // Clone over HTTP, as a user would, so the commit goes on top of the seed commit.
        run(&["clone", "--quiet", &clone_url, &working_path]);
        run(&["-C", &working_path, "config", "user.name", "Twig test"]);
        run(&[
            "-C",
            &working_path,
            "config",
            "user.email",
            "twig-test@example.com",
        ]);
        std::fs::write(
            std::path::Path::new(&working_path).join("new-file.txt"),
            "mirrored\n",
        )
        .unwrap();
        run(&["-C", &working_path, "add", "new-file.txt"]);
        run(&["-C", &working_path, "commit", "-m", "to be mirrored"]);
        run(&["-C", &working_path, "push", &push_url, "main"]);
        run(&["-C", &working_path, "rev-parse", "HEAD"])
    })
    .await
    .expect("join push");

    // The push response does not wait for the mirror, so poll for its result.
    let mirror = github_root.join("octo").join("public-example-mirror.git");
    let mut mirrored_head = None;
    for _ in 0..300 {
        mirrored_head = read_ref(&mirror, "refs/heads/main");
        if mirrored_head.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(mirrored_head.as_deref(), Some(pushed_head.as_str()));

    let mut results = Vec::new();
    for _ in 0..300 {
        results = db.list_github_mirror_results().await.unwrap();
        if !results.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].github_repo, "public-example-mirror");
    assert!(results[0].succeeded, "{results:?}");

    server_handle.stop(true).await;
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&github_root);
    let _ = std::fs::remove_file(database_path);
}

#[actix_web::test]
async fn mirror_pushes_only_public_repositories_and_records_each_result() {
    let root = std::env::temp_dir().join(format!(
        "test_twig_github_outcomes_{}",
        uuid::Uuid::new_v4()
    ));
    let github_root = root.with_extension("github");
    std::fs::create_dir_all(&github_root).unwrap();
    let api = start_fake_github(github_root.clone(), "good-token").await;
    let config = config_for(&root, api, &github_root);
    let endpoints = config.github().clone();
    let db = crate::db::Database::new(config.db_path());
    db.init_tables().await.unwrap();
    db.save_github_mirror_settings("good-token", "octo")
        .await
        .unwrap();
    let root_str = root.to_string_lossy().into_owned();

    let public_commit = init_public_repo(&root.join("acme").join("site"));
    init_private_repo(&root.join("acme").join("secret"));

    let mirrored = mirror_repo(&db, &endpoints, &root_str, "acme", "site").await;
    assert_eq!(
        mirrored,
        Outcome::Mirrored {
            github_repo: "acme-site-mirror".to_string()
        }
    );
    assert_eq!(
        read_ref(
            &github_root.join("octo/acme-site-mirror.git"),
            "refs/heads/main"
        )
        .as_deref(),
        Some(public_commit.as_str())
    );

    assert_eq!(
        mirror_repo(&db, &endpoints, &root_str, "acme", "secret").await,
        Outcome::Skipped("the repository is private")
    );
    assert!(
        !github_root.join("octo/acme-secret-mirror.git").exists(),
        "a private repository must never reach GitHub"
    );

    assert_eq!(
        mirror_repo(&db, &endpoints, &root_str, "acme", "missing").await,
        Outcome::Skipped("the repository does not exist")
    );

    // A token GitHub rejects fails the mirror, the failure is recorded, and the token is
    // not part of the recorded message.
    db.save_github_mirror_settings("revoked-token", "octo")
        .await
        .unwrap();
    let failed = mirror_repo(&db, &endpoints, &root_str, "acme", "site").await;
    let Outcome::Failed(error) = failed else {
        panic!("a rejected token must fail the mirror, got {failed:?}");
    };
    assert!(error.contains("401"), "{error}");
    assert!(!error.contains("revoked-token"), "{error}");
    let results = db.list_github_mirror_results().await.unwrap();
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(!results[0].succeeded, "{results:?}");
    assert!(results[0].error.contains("401"), "{results:?}");

    db.delete_github_mirror_settings().await.unwrap();
    assert_eq!(
        mirror_repo(&db, &endpoints, &root_str, "acme", "site").await,
        Outcome::NotConfigured,
        "with no token saved, nothing is mirrored"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&github_root);
    let _ = std::fs::remove_file(root.with_extension("db"));
}

#[actix_web::test]
async fn mirror_all_queues_only_the_public_repositories_in_the_background() {
    let root = std::env::temp_dir().join(format!("test_twig_github_all_{}", uuid::Uuid::new_v4()));
    let github_root = root.with_extension("github");
    std::fs::create_dir_all(&github_root).unwrap();
    let api = start_fake_github(github_root.clone(), "good-token").await;
    let config = config_for(&root, api, &github_root);
    let db = crate::db::Database::new(config.db_path());
    db.init_tables().await.unwrap();
    db.save_github_mirror_settings("good-token", "octo")
        .await
        .unwrap();

    let owner = crate::auth::create_user(
        "all-owner".to_string(),
        "all-owner@example.com".to_string(),
        "password123",
    )
    .unwrap();
    db.create_user(&owner).await.unwrap();
    let namespace = crate::auth::create_namespace("acme".to_string(), owner.id.clone());
    db.create_namespace(&namespace).await.unwrap();

    let public_commit = init_public_repo(&root.join("acme").join("site"));
    init_private_repo(&root.join("acme").join("secret"));

    let queued = queue_all(web::Data::new(config.clone()), db.clone())
        .await
        .unwrap();
    assert_eq!(queued, 1, "the private repository is not queued");

    let mut results = Vec::new();
    for _ in 0..300 {
        results = db.list_github_mirror_results().await.unwrap();
        if !results.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].namespace, "acme");
    assert_eq!(results[0].repo, "site");
    assert!(results[0].succeeded, "{results:?}");
    assert_eq!(
        read_ref(
            &github_root.join("octo/acme-site-mirror.git"),
            "refs/heads/main"
        )
        .as_deref(),
        Some(public_commit.as_str())
    );
    assert!(!github_root.join("octo/acme-secret-mirror.git").exists());

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&github_root);
    let _ = std::fs::remove_file(root.with_extension("db"));
}

async fn page_app(
    config: config::Server,
    auth_state: web::Data<auth::TwigContext>,
) -> impl actix_web::dev::Service<
    actix_http::Request,
    Response = actix_web::dev::ServiceResponse,
    Error = actix_web::Error,
> {
    test::init_service(
        App::new()
            .app_data(web::Data::new(config))
            .app_data(auth_state.clone())
            .wrap(actix_identity::IdentityMiddleware::default())
            .wrap(crate::auth::session_store::middleware(
                auth_state.db().clone(),
                actix_web::cookie::Key::generate(),
            ))
            .configure(crate::http::routes::configure_routes),
    )
    .await
}

async fn send(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse,
        Error = actix_web::Error,
    >,
    request: actix_http::Request,
) -> (StatusCode, String) {
    let response = test::call_service(app, request).await;
    let status = response.status();
    let body = test::read_body(response).await;
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn form_post(uri: &str, session: Option<&str>, token: &str) -> actix_http::Request {
    let mut request = test::TestRequest::post()
        .uri(uri)
        .insert_header(("Content-Type", "application/x-www-form-urlencoded"))
        .set_payload(format!("token={token}"));
    if let Some(session) = session {
        request = request.cookie(actix_web::cookie::Cookie::new("session", session));
    }
    request.to_request()
}

fn get_with(uri: &str, session: Option<&str>) -> actix_http::Request {
    let mut request = test::TestRequest::get().uri(uri);
    if let Some(session) = session {
        request = request.cookie(actix_web::cookie::Cookie::new("session", session));
    }
    request.to_request()
}

#[actix_web::test]
async fn github_mirror_page_is_for_the_site_admin_and_never_shows_the_token() {
    let root = std::env::temp_dir().join(format!("test_twig_github_page_{}", uuid::Uuid::new_v4()));
    let github_root = root.with_extension("github");
    std::fs::create_dir_all(&github_root).unwrap();
    let api = start_fake_github(github_root.clone(), "good-token").await;
    let config =
        config_for(&root, api, &github_root).with_admin_user(Some("mirror-admin".to_string()));
    let db = crate::db::Database::new(config.db_path());
    db.init_tables().await.unwrap();
    let auth_state = web::Data::new(auth::TwigContext::new(db.clone(), "secure".to_string()));

    let admin = auth::create_user(
        "mirror-admin".to_string(),
        "mirror-admin@example.com".to_string(),
        "password123",
    )
    .unwrap();
    db.create_user(&admin).await.unwrap();
    let admin_session = auth_state.create_session(admin.id).await.unwrap();
    let ordinary = auth::create_user(
        "mirror-ordinary".to_string(),
        "mirror-ordinary@example.com".to_string(),
        "password123",
    )
    .unwrap();
    db.create_user(&ordinary).await.unwrap();
    let ordinary_session = auth_state.create_session(ordinary.id).await.unwrap();

    let app = page_app(config.clone(), auth_state.clone()).await;

    let (status, _) = send(&app, get_with("/manage/github", None)).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "anonymous visitors are refused"
    );
    let (status, _) = send(&app, get_with("/manage/github", Some(&ordinary_session))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "other users are refused");

    let (status, body) = send(&app, get_with("/manage/github", Some(&admin_session))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("GitHub Mirror"), "{body}");
    assert!(body.contains("Off. Save a token"), "{body}");

    let (status, body) = send(
        &app,
        form_post("/manage/github/token", Some(&admin_session), "bad-token"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("GitHub returned 401"), "{body}");
    assert!(db.github_mirror_settings().await.unwrap().is_none());

    let (status, body) = send(
        &app,
        form_post(
            "/manage/github/token",
            Some(&ordinary_session),
            "other-token",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(db.github_mirror_settings().await.unwrap().is_none());

    let (status, body) = send(
        &app,
        form_post("/manage/github/token", Some(&admin_session), "good-token"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Token saved"), "{body}");
    assert!(body.contains("octo"), "{body}");
    assert!(
        !body.contains("good-token"),
        "the token is never echoed: {body}"
    );
    assert_eq!(
        db.github_mirror_settings().await.unwrap().unwrap().login,
        "octo"
    );

    let (status, body) = send(&app, get_with("/manage/github", Some(&admin_session))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Mirroring is on, as octo."), "{body}");
    assert!(!body.contains("good-token"), "{body}");

    let (status, body) = send(
        &app,
        test::TestRequest::post()
            .uri("/manage/github/mirror-all")
            .cookie(actix_web::cookie::Cookie::new("session", &ordinary_session))
            .to_request(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = send(
        &app,
        test::TestRequest::post()
            .uri("/manage/github/mirror-all")
            .cookie(actix_web::cookie::Cookie::new("session", &admin_session))
            .to_request(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("There are no public repositories to mirror."),
        "{body}"
    );

    let (status, body) = send(&app, get_with("/manage/data", Some(&admin_session))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains("good-token"),
        "the database viewer shows no token: {body}"
    );
    assert!(
        !body.contains("table=github_mirror_settings"),
        "the token table has no tab in the database viewer"
    );

    let (status, body) = send(
        &app,
        test::TestRequest::post()
            .uri("/manage/github/token/delete")
            .cookie(actix_web::cookie::Cookie::new("session", &admin_session))
            .to_request(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Mirroring is off."), "{body}");
    assert!(db.github_mirror_settings().await.unwrap().is_none());

    let hidden_config = config.clone().with_admin_user(None);
    let hidden_app = page_app(hidden_config, auth_state.clone()).await;
    let (status, _) = send(
        &hidden_app,
        get_with("/manage/github", Some(&admin_session)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "without ADMIN_USER the page does not exist"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&github_root);
    let _ = std::fs::remove_file(root.with_extension("db"));
}

/// A form post with `body`, from the session when one is given.
fn form_request(uri: &str, session: Option<&str>, body: &str) -> actix_http::Request {
    let mut request = test::TestRequest::post()
        .uri(uri)
        .insert_header(("Content-Type", "application/x-www-form-urlencoded"))
        .set_payload(body.to_string());
    if let Some(session) = session {
        request = request.cookie(actix_web::cookie::Cookie::new("session", session));
    }
    request.to_request()
}

#[actix_web::test]
async fn a_mirror_secret_is_sealed_to_its_repository_and_can_be_replaced_listed_and_deleted() {
    let root =
        std::env::temp_dir().join(format!("test_twig_github_secrets_{}", uuid::Uuid::new_v4()));
    let github_root = root.with_extension("github");
    std::fs::create_dir_all(&github_root).unwrap();
    let (api, fake) = start_fake_github_with_secrets(github_root.clone(), "good-token").await;
    let config = config_for(&root, api, &github_root);
    let endpoints = config.github().clone();
    let db = crate::db::Database::new(config.db_path());
    db.init_tables().await.unwrap();
    db.save_github_mirror_settings("good-token", "octo")
        .await
        .unwrap();
    let root_str = root.to_string_lossy().into_owned();
    init_public_repo(&root.join("acme").join("site"));

    // GitHub has no mirror repository until the first mirror creates it.
    let error = set_mirror_secret(&endpoints, &db, "acme", "site", "DEPLOY_KEY", "s3cret")
        .await
        .unwrap_err();
    assert!(error.contains("not on GitHub yet"), "{error}");

    assert!(matches!(
        mirror_repo(&db, &endpoints, &root_str, "acme", "site").await,
        Outcome::Mirrored { .. }
    ));

    let target = set_mirror_secret(&endpoints, &db, "acme", "site", "DEPLOY_KEY", "s3cret")
        .await
        .unwrap();
    assert_eq!(target, "octo/acme-site-mirror");
    assert_eq!(
        fake.open("octo/acme-site-mirror", "DEPLOY_KEY").as_deref(),
        Some("s3cret")
    );

    set_mirror_secret(&endpoints, &db, "acme", "site", "DEPLOY_KEY", "rotated")
        .await
        .unwrap();
    assert_eq!(
        fake.open("octo/acme-site-mirror", "DEPLOY_KEY").as_deref(),
        Some("rotated"),
        "saving a name again replaces its value"
    );

    let listed = list_mirror_secrets(&endpoints, &db, "acme", "site")
        .await
        .unwrap();
    assert_eq!(listed.target, "octo/acme-site-mirror");
    let names: Vec<&str> = listed
        .secrets
        .iter()
        .map(|secret| secret.name.as_str())
        .collect();
    assert_eq!(names, vec!["DEPLOY_KEY"]);

    assert!(
        set_mirror_secret(&endpoints, &db, "acme", "site", "GITHUB_TOKEN", "x")
            .await
            .is_err(),
        "a name GitHub reserves is refused before anything is sent"
    );
    assert!(
        set_mirror_secret(&endpoints, &db, "acme", "site", "DEPLOY_KEY", "")
            .await
            .is_err(),
        "an empty value is refused"
    );

    delete_mirror_secret(&endpoints, &db, "acme", "site", "DEPLOY_KEY")
        .await
        .unwrap();
    assert!(
        list_mirror_secrets(&endpoints, &db, "acme", "site")
            .await
            .unwrap()
            .secrets
            .is_empty()
    );
    let error = delete_mirror_secret(&endpoints, &db, "acme", "site", "DEPLOY_KEY")
        .await
        .unwrap_err();
    assert!(error.contains("No secret of that name"), "{error}");

    db.delete_github_mirror_settings().await.unwrap();
    let error = list_mirror_secrets(&endpoints, &db, "acme", "site")
        .await
        .err()
        .unwrap();
    assert!(error.contains("Save a GitHub token"), "{error}");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&github_root);
    let _ = std::fs::remove_file(root.with_extension("db"));
}

#[actix_web::test]
async fn the_mirrors_pages_list_public_repositories_and_manage_secrets_for_the_admin_only() {
    let root = std::env::temp_dir().join(format!(
        "test_twig_github_mirrors_page_{}",
        uuid::Uuid::new_v4()
    ));
    let github_root = root.with_extension("github");
    std::fs::create_dir_all(&github_root).unwrap();
    let (api, fake) = start_fake_github_with_secrets(github_root.clone(), "good-token").await;
    let config =
        config_for(&root, api, &github_root).with_admin_user(Some("mirror-admin".to_string()));
    let endpoints = config.github().clone();
    let db = crate::db::Database::new(config.db_path());
    db.init_tables().await.unwrap();
    db.save_github_mirror_settings("good-token", "octo")
        .await
        .unwrap();
    let root_str = root.to_string_lossy().into_owned();
    let auth_state = web::Data::new(auth::TwigContext::new(db.clone(), "secure".to_string()));

    let admin = auth::create_user(
        "mirror-admin".to_string(),
        "mirror-admin@example.com".to_string(),
        "password123",
    )
    .unwrap();
    db.create_user(&admin).await.unwrap();
    let namespace = auth::create_namespace("acme".to_string(), admin.id.clone());
    db.create_namespace(&namespace).await.unwrap();
    let admin_session = auth_state.create_session(admin.id).await.unwrap();
    let ordinary = auth::create_user(
        "mirror-ordinary".to_string(),
        "mirror-ordinary@example.com".to_string(),
        "password123",
    )
    .unwrap();
    db.create_user(&ordinary).await.unwrap();
    let ordinary_session = auth_state.create_session(ordinary.id).await.unwrap();

    init_public_repo(&root.join("acme").join("site"));
    init_private_repo(&root.join("acme").join("secret"));
    let app = page_app(config.clone(), auth_state.clone()).await;

    let (status, _) = send(&app, get_with("/manage/github/mirrors", None)).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "anonymous visitors are refused"
    );
    let (status, _) = send(
        &app,
        get_with("/manage/github/mirrors", Some(&ordinary_session)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "other users are refused");

    let (status, body) = send(
        &app,
        get_with("/manage/github/mirrors", Some(&admin_session)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("acme/site"), "{body}");
    assert!(body.contains("acme-site-mirror"), "{body}");
    assert!(body.contains("Not mirrored yet"), "{body}");
    assert!(
        !body.contains("acme/secret"),
        "private repositories are not listed: {body}"
    );

    let (status, _) = send(
        &app,
        get_with("/manage/github/mirrors/acme/secret", Some(&admin_session)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a private repository has no mirror page"
    );

    // Before the first mirror, GitHub has no repository to hold the secret.
    let (status, body) = send(
        &app,
        form_request(
            "/manage/github/mirrors/acme/site/secrets",
            Some(&admin_session),
            "name=API_KEY&value=hunter2",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("not on GitHub yet"), "{body}");
    assert!(!body.contains("hunter2"), "{body}");
    assert!(fake.open("octo/acme-site-mirror", "API_KEY").is_none());

    let (status, body) = send(
        &app,
        form_request(
            "/manage/github/mirrors/acme/site/secrets",
            Some(&ordinary_session),
            "name=API_KEY&value=hunter2",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    assert!(matches!(
        mirror_repo(&db, &endpoints, &root_str, "acme", "site").await,
        Outcome::Mirrored { .. }
    ));

    let (status, body) = send(
        &app,
        form_request(
            "/manage/github/mirrors/acme/site/secrets",
            Some(&admin_session),
            "name=API_KEY&value=hunter2",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Saved API_KEY on octo/acme-site-mirror"),
        "{body}"
    );
    assert!(
        !body.contains("hunter2"),
        "the value is never echoed: {body}"
    );
    assert_eq!(
        fake.open("octo/acme-site-mirror", "API_KEY").as_deref(),
        Some("hunter2")
    );

    let (status, body) = send(
        &app,
        get_with("/manage/github/mirrors/acme/site", Some(&admin_session)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Secrets: acme/site"), "{body}");
    assert!(body.contains("API_KEY"), "{body}");
    assert!(!body.contains("hunter2"), "{body}");

    let (status, body) = send(
        &app,
        get_with("/manage/github/mirrors", Some(&admin_session)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Mirrored"), "{body}");
    assert!(
        body.contains("href=\"/manage/github/mirrors\""),
        "the Manage tabs link to the mirrors: {body}"
    );

    let (status, body) = send(
        &app,
        form_request(
            "/manage/github/mirrors/acme/site/secrets",
            Some(&admin_session),
            "name=GITHUB_TOKEN&value=x",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("does not start with GITHUB_"), "{body}");

    let (status, body) = send(
        &app,
        form_request(
            "/manage/github/mirrors/acme/site/secrets/delete",
            Some(&ordinary_session),
            "name=API_KEY",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = send(
        &app,
        form_request(
            "/manage/github/mirrors/acme/site/secrets/delete",
            Some(&admin_session),
            "name=API_KEY",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Deleted API_KEY from octo/acme-site-mirror."),
        "{body}"
    );
    assert!(fake.open("octo/acme-site-mirror", "API_KEY").is_none());

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&github_root);
    let _ = std::fs::remove_file(root.with_extension("db"));
}
