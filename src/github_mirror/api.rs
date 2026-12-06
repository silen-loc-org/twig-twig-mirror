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

/// Sent when the mirror repository is not on GitHub yet. Twig creates it on the first mirror.
pub const MIRROR_MISSING: &str = "The mirror repository is not on GitHub yet. It is created the first time its repository is mirrored.";

#[derive(Deserialize)]
struct AccountResponse {
    login: String,
}

#[derive(Deserialize)]
struct OrganizationResponse {
    login: String,
}

#[derive(Deserialize)]
struct SecretsResponse {
    secrets: Vec<SecretResponse>,
}

#[derive(Deserialize)]
struct SecretResponse {
    name: String,
    updated_at: String,
}

/// A secret's name and when it was last set. The value is never read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretSummary {
    pub name: String,
    pub updated_at: String,
}

/// The key that secret values are sealed to.
#[derive(Deserialize)]
pub struct RepoPublicKey {
    pub key_id: String,
    pub key: String,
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

    /// The organizations the token's account belongs to, as GitHub lists them. The first
    /// page only, which is GitHub's maximum of 100.
    pub async fn list_organizations(&self, token: &str) -> Result<Vec<String>, String> {
        let response = self
            .request(Method::GET, "user/orgs?per_page=100", token)?
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        let response = expect_success(response).await?;
        let organizations: Vec<OrganizationResponse> = response
            .json()
            .await
            .map_err(|error| format!("GitHub returned unreadable organizations: {error}"))?;
        Ok(organizations
            .into_iter()
            .map(|organization| organization.login)
            .filter(|login| is_github_name(login))
            .collect())
    }

    /// Makes sure `owner/name` exists as a public repository. `account` is the token's own
    /// account: a repository under it is created for the user, and one under any other
    /// owner is created for that organization. An existing repository is left as it is,
    /// so a repository made private on GitHub stays private.
    pub async fn ensure_repo(
        &self,
        token: &str,
        owner: &str,
        account: &str,
        name: &str,
    ) -> Result<(), String> {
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

        let create_path = if owner.eq_ignore_ascii_case(account) {
            "user/repos".to_string()
        } else {
            format!("orgs/{owner}/repos")
        };
        let created = self
            .request(Method::POST, &create_path, token)?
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

    /// The names and last-set times of a repository's Actions secrets. GitHub never
    /// returns a value.
    pub async fn list_secrets(
        &self,
        token: &str,
        owner: &str,
        name: &str,
    ) -> Result<Vec<SecretSummary>, String> {
        let response = self
            .request(
                Method::GET,
                &format!("repos/{owner}/{name}/actions/secrets?per_page=100"),
                token,
            )?
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        let response = expect_success(response).await?;
        let listed: SecretsResponse = response
            .json()
            .await
            .map_err(|error| format!("GitHub returned unreadable secrets: {error}"))?;
        Ok(listed
            .secrets
            .into_iter()
            .map(|secret| SecretSummary {
                name: secret.name,
                updated_at: secret.updated_at,
            })
            .collect())
    }

    /// The public key that secret values are sealed to, and the ID GitHub needs with them.
    pub async fn public_key(
        &self,
        token: &str,
        owner: &str,
        name: &str,
    ) -> Result<RepoPublicKey, String> {
        let response = self
            .request(
                Method::GET,
                &format!("repos/{owner}/{name}/actions/secrets/public-key"),
                token,
            )?
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        let response = expect_success(response).await?;
        response
            .json()
            .await
            .map_err(|error| format!("GitHub returned an unreadable public key: {error}"))
    }

    /// Creates or replaces a secret. `encrypted_value` must be sealed to the key that
    /// `key_id` names.
    pub async fn put_secret(
        &self,
        token: &str,
        owner: &str,
        name: &str,
        secret: &str,
        encrypted_value: &str,
        key_id: &str,
    ) -> Result<(), String> {
        let response = self
            .request(
                Method::PUT,
                &format!("repos/{owner}/{name}/actions/secrets/{secret}"),
                token,
            )?
            .json(&serde_json::json!({
                "encrypted_value": encrypted_value,
                "key_id": key_id,
            }))
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        expect_success(response).await.map(drop)
    }

    /// Deletes a secret. GitHub refuses a secret that does not exist.
    pub async fn delete_secret(
        &self,
        token: &str,
        owner: &str,
        name: &str,
        secret: &str,
    ) -> Result<(), String> {
        let response = self
            .request(
                Method::DELETE,
                &format!("repos/{owner}/{name}/actions/secrets/{secret}"),
                token,
            )?
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        // Here a 404 means the secret is not there, not that the mirror is.
        if response.status() == StatusCode::NOT_FOUND {
            return Err("No secret of that name is set on the mirror.".to_string());
        }
        expect_success(response).await.map(drop)
    }

    /// Deletes `owner/name`. Returns `false` when GitHub has no such repository, which
    /// means there is no mirror to delete.
    pub async fn delete_repo(&self, token: &str, owner: &str, name: &str) -> Result<bool, String> {
        let response = self
            .request(Method::DELETE, &format!("repos/{owner}/{name}"), token)?
            .send()
            .await
            .map_err(|error| format!("Could not reach GitHub: {error}"))?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(false),
            status if status.is_success() => Ok(true),
            _ => Err(describe(response).await),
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

/// Passes a successful response on. A missing repository gets a message that says the
/// mirror is not there yet, and any other failure is described.
async fn expect_success(response: Response) -> Result<Response, String> {
    if response.status().is_success() {
        return Ok(response);
    }
    if response.status() == StatusCode::NOT_FOUND {
        return Err(MIRROR_MISSING.to_string());
    }
    Err(describe(response).await)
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
