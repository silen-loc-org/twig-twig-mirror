//! GitHub mirror storage: the one token the server pushes with, the outcome of the
//! last mirror attempt for each repository, and each repository's mirror choices.

use crate::db::Database;

/// Tables the database viewer must not show. The mirror token is stored as typed,
/// so it stays out of the admin table browser.
pub const HIDDEN_TABLES: &[&str] = &["github_mirror_settings"];

/// The saved token and the GitHub account it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorSettings {
    pub token: String,
    pub login: String,
}

/// How one repository is mirrored, as the admin chose it. A repository with no saved
/// choices uses the token's account and is mirrored on push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRepoSettings {
    /// The GitHub account or organization the mirror is pushed to. `None` is the
    /// token's own account.
    pub owner: Option<String>,
    /// Whether pushes mirror the repository. Removing a mirror turns this off.
    pub enabled: bool,
}

impl Default for MirrorRepoSettings {
    fn default() -> Self {
        Self {
            owner: None,
            enabled: true,
        }
    }
}

/// The last mirror attempt for one repository, as the admin page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRepoStatus {
    pub namespace: String,
    pub repo: String,
    /// The owner the attempt pushed to. Empty for attempts recorded before owners existed.
    pub github_owner: String,
    pub github_repo: String,
    pub succeeded: bool,
    pub error: String,
    pub mirrored_at: String,
}

/// One mirror attempt to record: the repository, and the GitHub repository it pushed to.
pub struct MirrorAttempt<'a> {
    pub repo_id: &'a str,
    pub namespace: &'a str,
    pub repo: &'a str,
    pub github_owner: &'a str,
    pub github_repo: &'a str,
}

const RESULT_COLUMNS: &str =
    "namespace, repo, github_owner, github_repo, succeeded, error, mirrored_at";

impl Database {
    pub async fn github_mirror_settings(&self) -> Result<Option<MirrorSettings>, String> {
        let mut rows = self
            .conn()
            .await?
            .query(
                "SELECT token, login FROM github_mirror_settings WHERE id = 1",
                (),
            )
            .await
            .map_err(|e| e.to_string())?;

        let Some(row) = rows.next().await.map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        Ok(Some(MirrorSettings {
            token: row.get(0).map_err(|e| e.to_string())?,
            login: row.get(1).map_err(|e| e.to_string())?,
        }))
    }

    /// Stores the token, replacing any token saved before.
    pub async fn save_github_mirror_settings(
        &self,
        token: &str,
        login: &str,
    ) -> Result<(), String> {
        self.conn()
            .await?
            .execute(
                "INSERT INTO github_mirror_settings (id, token, login, updated_at)
                 VALUES (1, ?1, ?2, ?3)
                 ON CONFLICT (id) DO UPDATE SET
                    token = excluded.token,
                    login = excluded.login,
                    updated_at = excluded.updated_at",
                crate::db::sqlite::params![token, login, chrono::Utc::now().to_rfc3339()],
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn delete_github_mirror_settings(&self) -> Result<(), String> {
        self.conn()
            .await?
            .execute("DELETE FROM github_mirror_settings", ())
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The saved mirror choices of a repository. A repository with none gets the defaults.
    pub async fn github_mirror_repo_settings(
        &self,
        repo_id: &str,
    ) -> Result<MirrorRepoSettings, String> {
        let mut rows = self
            .conn()
            .await?
            .query(
                "SELECT owner, enabled FROM github_mirror_repo_settings WHERE repo_id = ?1",
                crate::db::sqlite::params![repo_id],
            )
            .await
            .map_err(|e| e.to_string())?;
        let Some(row) = rows.next().await.map_err(|e| e.to_string())? else {
            return Ok(MirrorRepoSettings::default());
        };
        let owner: String = row.get(0).map_err(|e| e.to_string())?;
        Ok(MirrorRepoSettings {
            owner: (!owner.is_empty()).then_some(owner),
            enabled: row.get::<i64>(1).map_err(|e| e.to_string())? != 0,
        })
    }

    pub async fn save_github_mirror_repo_settings(
        &self,
        repo_id: &str,
        settings: &MirrorRepoSettings,
    ) -> Result<(), String> {
        self.conn()
            .await?
            .execute(
                "INSERT INTO github_mirror_repo_settings (repo_id, owner, enabled, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (repo_id) DO UPDATE SET
                    owner = excluded.owner,
                    enabled = excluded.enabled,
                    updated_at = excluded.updated_at",
                crate::db::sqlite::params![
                    repo_id,
                    settings.owner.clone().unwrap_or_default(),
                    i64::from(settings.enabled),
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Records the outcome of the latest mirror attempt, keyed by the repository's
    /// stable ID so a rename or move updates the same row. The GitHub repository is
    /// replaced only by a success, so a failed attempt to another owner does not hide
    /// the mirror that exists, which is the one removal deletes.
    pub async fn record_github_mirror_result(
        &self,
        attempt: &MirrorAttempt<'_>,
        succeeded: bool,
        error: &str,
    ) -> Result<(), String> {
        self.conn()
            .await?
            .execute(
                "INSERT INTO github_mirror_repos
                    (repo_id, namespace, repo, github_owner, github_repo, succeeded, error, mirrored_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (repo_id) DO UPDATE SET
                    namespace = excluded.namespace,
                    repo = excluded.repo,
                    github_owner = CASE WHEN excluded.succeeded = 1
                        THEN excluded.github_owner ELSE github_mirror_repos.github_owner END,
                    github_repo = CASE WHEN excluded.succeeded = 1
                        THEN excluded.github_repo ELSE github_mirror_repos.github_repo END,
                    succeeded = excluded.succeeded,
                    error = excluded.error,
                    mirrored_at = excluded.mirrored_at",
                crate::db::sqlite::params![
                    attempt.repo_id,
                    attempt.namespace,
                    attempt.repo,
                    attempt.github_owner,
                    attempt.github_repo,
                    i64::from(succeeded),
                    error,
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The last mirror attempt of one repository, if it has one.
    pub async fn github_mirror_result(
        &self,
        repo_id: &str,
    ) -> Result<Option<MirrorRepoStatus>, String> {
        let mut rows = self
            .conn()
            .await?
            .query(
                &format!("SELECT {RESULT_COLUMNS} FROM github_mirror_repos WHERE repo_id = ?1"),
                crate::db::sqlite::params![repo_id],
            )
            .await
            .map_err(|e| e.to_string())?;
        let Some(row) = rows.next().await.map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        status_from_row(&row).map(Some)
    }

    /// Forgets the last mirror attempt of a repository, once its mirror is removed.
    pub async fn delete_github_mirror_result(&self, repo_id: &str) -> Result<(), String> {
        self.conn()
            .await?
            .execute(
                "DELETE FROM github_mirror_repos WHERE repo_id = ?1",
                crate::db::sqlite::params![repo_id],
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The last mirror attempt of every repository, keyed by namespace and repository.
    pub async fn list_github_mirror_results(&self) -> Result<Vec<MirrorRepoStatus>, String> {
        let mut rows = self
            .conn()
            .await?
            .query(
                &format!(
                    "SELECT {RESULT_COLUMNS} FROM github_mirror_repos ORDER BY namespace, repo"
                ),
                (),
            )
            .await
            .map_err(|e| e.to_string())?;

        let mut statuses = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| e.to_string())? {
            statuses.push(status_from_row(&row)?);
        }
        Ok(statuses)
    }
}

fn status_from_row(row: &crate::db::sqlite::Row) -> Result<MirrorRepoStatus, String> {
    Ok(MirrorRepoStatus {
        namespace: row.get(0).map_err(|e| e.to_string())?,
        repo: row.get(1).map_err(|e| e.to_string())?,
        github_owner: row.get(2).map_err(|e| e.to_string())?,
        github_repo: row.get(3).map_err(|e| e.to_string())?,
        succeeded: row.get::<i64>(4).map_err(|e| e.to_string())? != 0,
        error: row.get(5).map_err(|e| e.to_string())?,
        mirrored_at: row.get(6).map_err(|e| e.to_string())?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup_db() -> (Database, String) {
        let db_path = format!("/tmp/test_twig_github_mirror_{}.db", uuid::Uuid::new_v4());
        let db = Database::new(&db_path);
        db.init_tables().await.expect("initialize tables");
        (db, db_path)
    }

    fn attempt<'a>(github_owner: &'a str, github_repo: &'a str) -> MirrorAttempt<'a> {
        MirrorAttempt {
            repo_id: "id-1",
            namespace: "acme",
            repo: "site",
            github_owner,
            github_repo,
        }
    }

    #[tokio::test]
    async fn token_is_saved_replaced_and_deleted() {
        let (db, db_path) = setup_db().await;
        assert_eq!(db.github_mirror_settings().await.unwrap(), None);

        db.save_github_mirror_settings("first", "octo")
            .await
            .unwrap();
        db.save_github_mirror_settings("second", "mona")
            .await
            .unwrap();
        assert_eq!(
            db.github_mirror_settings().await.unwrap(),
            Some(MirrorSettings {
                token: "second".to_string(),
                login: "mona".to_string(),
            })
        );

        db.delete_github_mirror_settings().await.unwrap();
        assert_eq!(db.github_mirror_settings().await.unwrap(), None);
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn last_result_per_repository_replaces_the_previous_one() {
        let (db, db_path) = setup_db().await;
        db.record_github_mirror_result(&attempt("octo", "acme-site-mirror"), false, "boom")
            .await
            .unwrap();
        db.record_github_mirror_result(&attempt("widgets", "acme-site-mirror"), true, "")
            .await
            .unwrap();
        db.record_github_mirror_result(&attempt("nobody", "acme-site-mirror"), false, "404")
            .await
            .unwrap();

        let statuses = db.list_github_mirror_results().await.unwrap();
        assert_eq!(
            statuses,
            vec![MirrorRepoStatus {
                namespace: "acme".to_string(),
                repo: "site".to_string(),
                github_owner: "widgets".to_string(),
                github_repo: "acme-site-mirror".to_string(),
                succeeded: false,
                error: "404".to_string(),
                mirrored_at: statuses[0].mirrored_at.clone(),
            }]
        );
        assert_eq!(
            db.github_mirror_result("id-1").await.unwrap(),
            Some(statuses[0].clone())
        );
        db.delete_github_mirror_result("id-1").await.unwrap();
        assert_eq!(db.github_mirror_result("id-1").await.unwrap(), None);
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn a_repository_without_choices_uses_the_account_and_is_on() {
        let (db, db_path) = setup_db().await;
        assert_eq!(
            db.github_mirror_repo_settings("id-1").await.unwrap(),
            MirrorRepoSettings::default()
        );

        let chosen = MirrorRepoSettings {
            owner: Some("widgets".to_string()),
            enabled: false,
        };
        db.save_github_mirror_repo_settings("id-1", &chosen)
            .await
            .unwrap();
        assert_eq!(
            db.github_mirror_repo_settings("id-1").await.unwrap(),
            chosen
        );

        db.save_github_mirror_repo_settings("id-1", &MirrorRepoSettings::default())
            .await
            .unwrap();
        assert_eq!(
            db.github_mirror_repo_settings("id-1").await.unwrap(),
            MirrorRepoSettings::default()
        );
        let _ = std::fs::remove_file(db_path);
    }

    #[tokio::test]
    async fn the_token_table_is_hidden_from_the_table_viewer() {
        let (db, db_path) = setup_db().await;
        db.save_github_mirror_settings("secret", "octo")
            .await
            .unwrap();

        let tables = db.list_table_names().await.unwrap();
        assert!(!tables.iter().any(|name| name == "github_mirror_settings"));
        assert!(
            db.read_table_page("github_mirror_settings", 10, 0)
                .await
                .unwrap()
                .is_none(),
            "the viewer must not read the token table even by name"
        );
        let _ = std::fs::remove_file(db_path);
    }
}
