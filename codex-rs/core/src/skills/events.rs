use std::path::Path;
use std::path::PathBuf;

use crate::auth::AuthManager;
use crate::codex::TurnContext;
use crate::config::Config;
use crate::git_info::get_git_repo_root;
use crate::skills::SkillMetadata;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SkillScope;
use codex_protocol::user_input::UserInput;
use sha2::Digest;
use sha2::Sha256;
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::AsyncWriteExt;

const SKILL_EVENTS_DIR: &str = "skill-events";
const SKILL_EVENTS_PENDING_FILENAME: &str = "pending.jsonl";
const SKILL_FILES_MAX_LIST: usize = 200;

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
        cu_id: None,
    };
    tokio::spawn(async move {
        let version_info = compute_skill_version(&codex_home, &skill).await;
        let (version_hash, files, files_truncated, file_count) = match version_info {
            Some(info) => (
                Some(info.version_hash),
                Some(info.files),
                Some(info.files_truncated),
                Some(info.file_count),
            ),
            None => (None, None, None, None),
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

struct SkillVersionInfo {
    version_hash: String,
    files: Vec<String>,
    files_truncated: bool,
    file_count: usize,
}

async fn compute_skill_version(
    codex_home: &Path,
    skill: &SkillMetadata,
) -> Option<SkillVersionInfo> {
    let skill_dir = skill.path.parent()?;
    let skill_contents = tokio::fs::read_to_string(&skill.path).await.ok()?;

    let mut file_paths = collect_files(skill_dir).await.ok()?;

    let shared_paths = extract_shared_paths(&skill_contents);
    if !shared_paths.is_empty() {
        let shared_root = codex_home.join("skills");
        for path in shared_paths {
            let resolved = shared_root.join(&path);
            if let Ok(mut shared_files) = collect_path_files(&resolved).await {
                file_paths.append(&mut shared_files);
            }
        }
    }

    let mut manifest: Vec<(String, String)> = Vec::new();
    for path in file_paths {
        let rel = if let Ok(rel) = path.strip_prefix(skill_dir) {
            rel.to_string_lossy().replace('\\', "/")
        } else if let Ok(rel) = path.strip_prefix(codex_home.join("skills")) {
            rel.to_string_lossy().replace('\\', "/")
        } else {
            path.to_string_lossy().replace('\\', "/")
        };
        if let Ok(hash) = hash_file(&path).await {
            manifest.push((rel, hash));
        }
    }

    manifest.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (path, hash) in &manifest {
        hasher.update(path.as_bytes());
        hasher.update(b"\n");
        hasher.update(hash.as_bytes());
        hasher.update(b"\n");
    }
    let version_hash = format!("sha256:{:x}", hasher.finalize());

    let file_count = manifest.len();
    let files_truncated = file_count > SKILL_FILES_MAX_LIST;
    let files: Vec<String> = manifest
        .iter()
        .take(SKILL_FILES_MAX_LIST)
        .map(|(path, _)| path.clone())
        .collect();

    Some(SkillVersionInfo {
        version_hash,
        files,
        files_truncated,
        file_count,
    })
}

async fn hash_file(path: &Path) -> std::io::Result<String> {
    let data = tokio::fs::read(path).await?;
    let digest = Sha256::digest(&data);
    Ok(format!("{digest:x}"))
}

async fn collect_path_files(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    if tokio::fs::metadata(path).await?.is_dir() {
        collect_files(path).await
    } else {
        Ok(vec![path.to_path_buf()])
    }
}

async fn collect_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut stack = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        let mut entries = tokio::fs::read_dir(&dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn extract_shared_paths(contents: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut search_start = 0;
    while let Some(idx) = contents[search_start..].find("_shared/") {
        let start = search_start + idx;
        let slice = &contents[start..];
        let mut end = slice.len();
        for (offset, ch) in slice.char_indices().skip("_shared/".len()) {
            if ch.is_whitespace()
                || matches!(ch, '"' | '\'' | '`' | ')' | ']' | ',' | ';')
            {
                end = offset;
                break;
            }
        }
        let candidate = slice[..end].trim_end_matches(|c: char| c == '.' || c == ':');
        if !candidate.is_empty() {
            paths.push(candidate.to_string());
        }
        search_start = start + "_shared/".len();
    }
    paths.sort();
    paths.dedup();
    paths
}
