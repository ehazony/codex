use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::AsyncWriteExt;

use crate::config::Config;
use crate::git_info::get_git_repo_root;
use crate::codex::TurnContext;


const CU_CACHE_DIR: &str = "cu-cache";

pub(crate) struct CuCacheContext {
    pub(crate) cu_id: String,
    pub(crate) cu_title: String,
    pub(crate) cwd: PathBuf,
}

impl CuCacheContext {
    pub(crate) fn from_turn_context(turn_context: &TurnContext) -> Self {
        Self {
            cu_id: turn_context.cu_id.clone(),
            cu_title: turn_context.cu_title.clone(),
            cwd: turn_context.cwd.clone(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CuCacheLine {
    Meta {
        cu_id: String,
        cu_title: String,
        session_id: String,
        created_at: String,
        cwd: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        repo_root: Option<PathBuf>,
        #[serde(skip_serializing_if = "Option::is_none")]
        repo_name: Option<String>,
    },
    Message {
        ts: String,
        role: String,
        content: String,
    },
}

pub(crate) async fn append_entries(
    config: &Config,
    session_id: ThreadId,
    context: &CuCacheContext,
    items: &[ResponseItem],
) -> std::io::Result<()> {
    let mut messages = Vec::new();
    for item in items {
        if let Some((role, content)) = extract_message(item) {
            messages.push(CuCacheLine::Message {
                ts: now_rfc3339(),
                role,
                content,
            });
        }
    }

    if messages.is_empty() {
        return Ok(());
    }

    let path = cu_cache_path(config, &context.cu_id);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let mut options = tokio::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }

    let mut file = options.open(&path).await?;
    let file_len = file.metadata().await?.len();
    if file_len == 0 {
        let (repo_root, repo_name) = repo_context(&context.cwd);
        let meta = CuCacheLine::Meta {
            cu_id: context.cu_id.clone(),
            cu_title: context.cu_title.clone(),
            session_id: session_id.to_string(),
            created_at: now_rfc3339(),
            cwd: context.cwd.clone(),
            repo_root,
            repo_name,
        };
        write_line(&mut file, &meta).await?;
    }

    for message in messages {
        write_line(&mut file, &message).await?;
    }

    file.flush().await?;
    Ok(())
}

fn cu_cache_path(config: &Config, cu_id: &str) -> PathBuf {
    config
        .codex_home
        .join(CU_CACHE_DIR)
        .join(format!("{cu_id}.jsonl"))
}

async fn write_line(file: &mut tokio::fs::File, line: &CuCacheLine) -> std::io::Result<()> {
    let mut payload = serde_json::to_string(line).map_err(std::io::Error::other)?;
    payload.push('\n');
    file.write_all(payload.as_bytes()).await?;
    Ok(())
}

fn extract_message(item: &ResponseItem) -> Option<(String, String)> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };

    let mut parts = Vec::new();
    for entry in content {
        match entry {
            ContentItem::InputText { text } | ContentItem::OutputText { text } => {
                if !text.is_empty() {
                    parts.push(text.clone());
                }
            }
            ContentItem::InputImage { .. } => {}
        }
    }

    let content = parts.join("\n");
    if content.trim().is_empty() {
        None
    } else {
        Some((role.clone(), content))
    }
}

fn repo_context(cwd: &Path) -> (Option<PathBuf>, Option<String>) {
    let repo_root = get_git_repo_root(cwd);
    let repo_name = repo_root
        .as_ref()
        .and_then(|root| root.file_name())
        .map(|name| name.to_string_lossy().into_owned());
    (repo_root, repo_name)
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| OffsetDateTime::now_utc().to_string())
}
