use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct DataQuery {
    table: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RowsQuery {
    table: String,
    offset: usize,
}

struct NamespacePageData {
    user_management_enabled: bool,
    repository_namespace_names: Vec<String>,
    manageable_namespaces: Vec<String>,
    repos_by_namespace: Vec<(String, Vec<crate::git::bare::RepoInfo>)>,
}

mod data;
mod github_mirror;
mod github_mirror_repo;
mod hub;
mod namespaces;
mod repositories;

#[cfg(test)]
use data::{DATA_PAGE_SIZE, render_data_page};
pub use data::{data_page, data_rows};
pub use github_mirror::{
    github_mirror_page, github_mirror_progress, github_mirror_repo_redirect,
    github_mirrors_redirect, mirror_all_github_repos, remove_github_mirror_token,
    save_github_mirror_token, set_github_mirror_owner_on_all, set_github_mirror_secret_on_all,
};
pub use github_mirror_repo::{
    delete_github_repo_secret, github_repo_page, remove_github_repo_mirror, set_github_repo_owner,
    set_github_repo_secret, turn_on_github_repo_mirror,
};
pub(crate) use hub::{render_tree_hub, tree_page};
pub use namespaces::{namespace_settings_page, namespaces_page};
#[cfg(test)]
use namespaces::{render_namespace_settings, render_namespaces_page};
pub use repositories::repositories_page;

#[cfg(test)]
#[path = "pages/tests.rs"]
mod tests;
