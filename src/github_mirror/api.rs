//! The GitHub REST calls the mirror makes: checking a token, and creating a mirror
//! repository that does not exist yet.

use std::time::Duration;

use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;

use super::is_github_name;

/// Sent with every request. It names the client only, never a Twig user.
const USER_AGENT: &str = "twig-github-mirror";
const API_VERSION: &str = "2022-11-28";
/// Longest error body kept in a message. GitHub's error bodies are short JSON.
const MAX_ERROR_BODY: usize = 300;

#[derive(Deserialize)]
struct AccountResponse {
    login: String,
}

pub struct GitHubApi {
    client: Client,
    base: Url,
}

impl GitHubApi {
    pub fn new(base: &str) -> Result<Self, String> {
        let base = Url::parse(&format!("{}/", base.trim_end_matches('/')))
            .map_err(|error| format!("Invalid GitHub API URL: {error}"))?;
        let _provider_already_installed =
            rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| format!("Failed to create the GitHub HTTP client: {error}"))?;
        Ok(Self { client, base })
    }

    /// The account a token belongs to. GitHub rejects a token it does not recognize.
    pub async fn login_for_token(&self, token: &str) -> Result<String, String> {
        let response = self
            .request(Method::GET, "user", token)?
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        if !response.status().is_success() {
            return Err(describe(response).await);
        }
        let account: AccountResponse = response
            .json()
            .await
            .map_err(|error| format!("GitHub returned an unreadable account: {error}"))?;
        if !is_github_name(&account.login) {
            return Err("GitHub returned an account name Twig cannot use".to_string());
        }
        Ok(account.login)
    }

    /// Makes sure `owner/name` exists as a public repository. An existing repository is
    /// left as it is, so a repository made private on GitHub stays private.
    pub async fn ensure_repo(&self, token: &str, owner: &str, name: &str) -> Result<(), String> {
        let existing = self
            .request(Method::GET, &format!("repos/{owner}/{name}"), token)?
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        match existing.status() {
            StatusCode::OK => return Ok(()),
            StatusCode::NOT_FOUND => {}
            _ => return Err(describe(existing).await),
        }

        let created = self
            .request(Method::POST, "user/repos", token)?
            .json(&serde_json::json!({
                "name": name,
                "private": false,
                "auto_init": false,
            }))
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        if created.status().is_success() {
            Ok(())
        } else {
            Err(describe(created).await)
        }
    }

    fn request(&self, method: Method, path: &str, token: &str) -> Result<RequestBuilder, String> {
        let url = self
            .base
            .join(path)
            .map_err(|error| format!("Invalid GitHub API path: {error}"))?;
        Ok(self
            .client
            .request(method, url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION))
    }
}

/// A message naming the status and GitHub's explanation, for an unexpected response.
async fn describe(response: Response) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let body: String = body.trim().chars().take(MAX_ERROR_BODY).collect();
    if body.is_empty() {
        format!("GitHub returned {status}")
    } else {
        format!("GitHub returned {status}: {body}")
    }
}
