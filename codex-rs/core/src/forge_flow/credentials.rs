use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ForgeFlowCredentials {
    pub(crate) access_token: Option<String>,
    pub(crate) refresh_token: Option<String>,
    pub(crate) expires_at: Option<i64>,
    pub(crate) token_type: Option<String>,
    pub(crate) id_token: Option<String>,
    pub(crate) user_id: Option<String>,
    pub(crate) user_email: Option<String>,
}

impl ForgeFlowCredentials {
    pub(crate) fn is_access_token_valid(&self, now_ts: i64) -> bool {
        let Some(access_token) = &self.access_token else {
            return false;
        };
        if access_token.trim().is_empty() {
            return false;
        }
        let Some(expires_at) = self.expires_at else {
            return false;
        };
        expires_at.saturating_sub(60) > now_ts
    }
}

pub(crate) async fn load(path: &std::path::Path) -> std::io::Result<Option<ForgeFlowCredentials>> {
    if !path.exists() {
        return Ok(None);
    }
    let contents = tokio::fs::read_to_string(path).await?;
    let credentials = serde_json::from_str::<ForgeFlowCredentials>(&contents)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    Ok(Some(credentials))
}

pub(crate) async fn save(
    path: &std::path::Path,
    credentials: &ForgeFlowCredentials,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let contents = serde_json::to_string_pretty(credentials)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    tokio::fs::write(path, contents).await?;
    Ok(())
}
