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
mod github_mirrors;
mod hub;
mod namespaces;
mod repositories;

#[cfg(test)]
use data::{DATA_PAGE_SIZE, render_data_page};
pub use data::{data_page, data_rows};
pub use github_mirror::{
    github_mirror_page, mirror_all_github_repos, remove_github_mirror_token,
    save_github_mirror_token,
};
pub use github_mirrors::{
    delete_github_mirror_secret, github_mirror_secrets_page, github_mirrors_page,
    set_github_mirror_secret,
};
pub(crate) use hub::{render_tree_hub, tree_page};
pub use namespaces::{namespace_settings_page, namespaces_page};
#[cfg(test)]
use namespaces::{render_namespace_settings, render_namespaces_page};
pub use repositories::repositories_page;

#[cfg(test)]
#[path = "pages/tests.rs"]
mod tests;
