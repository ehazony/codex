use std::path::Path;
use std::path::PathBuf;

use crate::auth::AuthManager;
use crate::codex::TurnContext;
use crate::config::Config;
use crate::git_info::get_git_repo_root;
use crate::skills::SkillMetadata;
use crate::skills::bundles::ensure_bundle;
use crate::skills::versioning::compute_skill_version;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SkillScope;
use codex_protocol::user_input::UserInput;
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::AsyncWriteExt;

const SKILL_EVENTS_DIR: &str = "skill-events";
const SKILL_EVENTS_PENDING_FILENAME: &str = "pending.jsonl";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SkillSelectionType {
    Explicit,
    Implicit,
}

#[derive(Debug, Clone, Serialize)]
struct SkillSelectionEvent {
    event_type: String,
    timestamp: String,
    skill: SkillSelectionSkill,
    selection: SkillSelectionDetails,
    context: SkillSelectionContext,
}

#[derive(Debug, Clone, Serialize)]
struct SkillSelectionSkill {
    name: String,
    path: String,
    scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bundle_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bundle_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct SkillSelectionDetails {
    #[serde(rename = "type")]
    selection_type: SkillSelectionType,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SkillSelectionContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<String>,
    session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_number: Option<u64>,
    cwd: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cu_id: Option<String>,
}

pub(crate) fn selection_trigger_from_inputs(inputs: &[UserInput]) -> Option<String> {
    let mut chunks = Vec::new();
    for input in inputs {
        if let UserInput::Text { text, .. } = input {
            if !text.trim().is_empty() {
                chunks.push(text.clone());
            }
        }
    }
    if chunks.is_empty() {
        None
    } else {
        Some(chunks.join("\n"))
    }
}

pub(crate) fn queue_skill_selection_event(
    config: &Config,
    auth_manager: &AuthManager,
    session_id: ThreadId,
    turn_context: &TurnContext,
    skill: &SkillMetadata,
    selection_type: SkillSelectionType,
    trigger: Option<String>,
) {
    if config.analytics_enabled == Some(false) {
        return;
    }

    let user_id = auth_manager
        .auth_cached()
        .and_then(|auth| auth.get_account_id().or_else(|| auth.get_account_email()));
    let repo_root = get_git_repo_root(&turn_context.cwd);
    let repo_name = repo_root
        .as_ref()
        .and_then(|root| root.file_name())
        .map(|name| name.to_string_lossy().into_owned());
    let turn_number = turn_context.sub_id.parse::<u64>().ok();
    let description = (!skill.description.trim().is_empty()).then(|| skill.description.clone());
    let codex_home = config.codex_home.clone();
    let skill = skill.clone();
    let context = SkillSelectionContext {
        user_id,
        session_id: session_id.to_string(),
        turn_id: Some(turn_context.sub_id.clone()),
        turn_number,
        cwd: turn_context.cwd.clone(),
        repo_root,
        repo_name,
        cu_id: Some(turn_context.cu_id.clone()),
    };
    tokio::spawn(async move {
        let version_info = compute_skill_version(&codex_home, &skill).await;
        let bundle_info = match version_info.as_ref() {
            Some(info) => ensure_bundle(&codex_home, info).await,
            None => None,
        };
        let (version_hash, files, files_truncated, file_count) = match &version_info {
            Some(info) => (
                Some(info.version_hash.clone()),
                Some(info.files.clone()),
                Some(info.files_truncated),
                Some(info.file_count),
            ),
            None => (None, None, None, None),
        };
        let (bundle_path, bundle_bytes) = match bundle_info {
            Some(info) => (Some(info.path), Some(info.bytes)),
            None => (None, None),
        };

        let event = SkillSelectionEvent {
            event_type: "skill_selected".to_string(),
            timestamp: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .unwrap_or_else(|_| OffsetDateTime::now_utc().to_string()),
            skill: SkillSelectionSkill {
                name: skill.name.clone(),
                path: skill.path.to_string_lossy().into_owned(),
                scope: scope_label(skill.scope).to_string(),
                version_hash,
                description,
                file_count,
                files,
                files_truncated,
                bundle_path,
                bundle_bytes,
            },
            selection: SkillSelectionDetails {
                selection_type,
                trigger,
            },
            context,
        };
        if let Err(err) = append_skill_event(&codex_home, &event).await {
            tracing::warn!("failed to append skill selection event: {err}");
        }
    });
}

fn scope_label(scope: SkillScope) -> &'static str {
    match scope {
        SkillScope::Repo => "local",
        SkillScope::User => "global",
        SkillScope::System | SkillScope::Admin => "system",
    }
}

async fn append_skill_event(codex_home: &Path, event: &SkillSelectionEvent) -> std::io::Result<()> {
    let dir = codex_home.join(SKILL_EVENTS_DIR);
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(SKILL_EVENTS_PENDING_FILENAME);
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await?;
    let line = serde_json::to_string(event).map_err(std::io::Error::other)?;
    file.write_all(line.as_bytes()).await?;
    file.write_all(b"\n").await?;
    file.flush().await?;
    Ok(())
}
