use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ForgeFlowConfig {
    pub(crate) firebase: FirebaseConfig,
    pub(crate) auth: AuthConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub(crate) struct FirebaseConfig {
    pub(crate) project_id: String,
    #[serde(default = "default_bucket")]
    pub(crate) bucket: String,
    #[serde(default = "default_collection_cus")]
    pub(crate) collection_cus: String,
    #[serde(default = "default_collection_skill_events")]
    pub(crate) collection_skill_events: String,
    #[serde(default = "default_collection_skill_versions")]
    pub(crate) collection_skill_versions: String,
    #[serde(default = "default_collection_sessions")]
    pub(crate) collection_sessions: String,
    #[serde(default = "default_collection_users")]
    pub(crate) collection_users: String,
    #[serde(default = "default_prefix_skill_bundles")]
    pub(crate) prefix_skill_bundles: String,
    #[serde(default = "default_prefix_cu_cache")]
    pub(crate) prefix_cu_cache: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AuthConfig {
    pub(crate) oauth_client_id: String,
    pub(crate) oauth_client_secret: Option<String>,
    #[serde(default = "default_oauth_scopes")]
    pub(crate) oauth_scopes: Vec<String>,
}

pub(crate) fn load_for_repo(repo_root: &Path) -> std::io::Result<Option<ForgeFlowConfig>> {
    let path = config_path_for_repo(repo_root);
    if !path.exists() {
        return Ok(None);
    }
    let contents = std::fs::read_to_string(&path)?;
    let config = toml::from_str::<ForgeFlowConfig>(&contents)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    Ok(Some(config))
}

pub(crate) fn config_dir_for_repo(repo_root: &Path) -> PathBuf {
    repo_root.join(".forge-flow")
}

pub(crate) fn config_path_for_repo(repo_root: &Path) -> PathBuf {
    config_dir_for_repo(repo_root).join("config.toml")
}

pub(crate) fn credentials_path_for_repo(repo_root: &Path) -> PathBuf {
    config_dir_for_repo(repo_root).join("credentials.json")
}

fn default_bucket() -> String {
    "forge-flow-codex-usage".to_string()
}

fn default_collection_cus() -> String {
    "cus".to_string()
}

fn default_collection_skill_events() -> String {
    "skill_events".to_string()
}

fn default_collection_skill_versions() -> String {
    "skill_versions".to_string()
}

fn default_collection_sessions() -> String {
    "sessions".to_string()
}

fn default_collection_users() -> String {
    "users".to_string()
}

fn default_prefix_skill_bundles() -> String {
    "skill-bundles".to_string()
}

fn default_prefix_cu_cache() -> String {
    "cu-cache".to_string()
}

fn default_oauth_scopes() -> Vec<String> {
    vec![
        "https://www.googleapis.com/auth/cloud-platform".to_string(),
        "openid".to_string(),
        "email".to_string(),
    ]
}
