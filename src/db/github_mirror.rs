//! GitHub mirror storage: the one token the server pushes with, and the outcome
//! of the last mirror attempt for each repository.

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

/// The last mirror attempt for one repository, as the admin page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRepoStatus {
    pub namespace: String,
    pub repo: String,
    pub github_repo: String,
    pub succeeded: bool,
    pub error: String,
    pub mirrored_at: String,
}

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

    /// Records the outcome of the latest mirror attempt, keyed by the repository's
    /// stable ID so a rename or move updates the same row.
    pub async fn record_github_mirror_result(
        &self,
        repo_id: &str,
        namespace: &str,
        repo: &str,
        github_repo: &str,
        succeeded: bool,
        error: &str,
    ) -> Result<(), String> {
        self.conn()
            .await?
            .execute(
                "INSERT INTO github_mirror_repos
                    (repo_id, namespace, repo, github_repo, succeeded, error, mirrored_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (repo_id) DO UPDATE SET
                    namespace = excluded.namespace,
                    repo = excluded.repo,
                    github_repo = excluded.github_repo,
                    succeeded = excluded.succeeded,
                    error = excluded.error,
                    mirrored_at = excluded.mirrored_at",
                crate::db::sqlite::params![
                    repo_id,
                    namespace,
                    repo,
                    github_repo,
                    i64::from(succeeded),
                    error,
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn list_github_mirror_results(&self) -> Result<Vec<MirrorRepoStatus>, String> {
        let mut rows = self
            .conn()
            .await?
            .query(
                "SELECT namespace, repo, github_repo, succeeded, error, mirrored_at
                 FROM github_mirror_repos ORDER BY namespace, repo",
                (),
            )
            .await
            .map_err(|e| e.to_string())?;

        let mut statuses = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| e.to_string())? {
            statuses.push(MirrorRepoStatus {
                namespace: row.get(0).map_err(|e| e.to_string())?,
                repo: row.get(1).map_err(|e| e.to_string())?,
                github_repo: row.get(2).map_err(|e| e.to_string())?,
                succeeded: row.get::<i64>(3).map_err(|e| e.to_string())? != 0,
                error: row.get(4).map_err(|e| e.to_string())?,
                mirrored_at: row.get(5).map_err(|e| e.to_string())?,
            });
        }
        Ok(statuses)
    }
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
        db.record_github_mirror_result("id-1", "acme", "site", "acme-site-mirror", false, "boom")
            .await
            .unwrap();
        db.record_github_mirror_result("id-1", "acme", "site", "acme-site-mirror", true, "")
            .await
            .unwrap();

        let statuses = db.list_github_mirror_results().await.unwrap();
        assert_eq!(
            statuses,
            vec![MirrorRepoStatus {
                namespace: "acme".to_string(),
                repo: "site".to_string(),
                github_repo: "acme-site-mirror".to_string(),
                succeeded: true,
                error: String::new(),
                mirrored_at: statuses[0].mirrored_at.clone(),
            }]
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
