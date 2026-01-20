use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use sha2::Digest;
use sha2::Sha256;

use crate::skills::SkillMetadata;

const SKILL_FILES_MAX_LIST: usize = 200;

#[derive(Clone)]
pub(crate) struct ManifestFile {
    pub(crate) relative_path: String,
    pub(crate) abs_path: PathBuf,
    pub(crate) hash: String,
}

pub(crate) struct SkillVersionInfo {
    pub(crate) version_hash: String,
    pub(crate) files: Vec<String>,
    pub(crate) files_truncated: bool,
    pub(crate) file_count: usize,
    pub(crate) manifest_files: Vec<ManifestFile>,
}

pub(crate) async fn compute_skill_version(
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

    let mut manifest_map: BTreeMap<String, ManifestFile> = BTreeMap::new();
    for path in file_paths {
        let rel = if let Ok(rel) = path.strip_prefix(skill_dir) {
            rel.to_string_lossy().replace('\\', "/")
        } else if let Ok(rel) = path.strip_prefix(codex_home.join("skills")) {
            rel.to_string_lossy().replace('\\', "/")
        } else {
            path.to_string_lossy().replace('\\', "/")
        };
        if let Ok(hash) = hash_file(&path).await {
            manifest_map.entry(rel.clone()).or_insert(ManifestFile {
                relative_path: rel,
                abs_path: path,
                hash,
            });
        }
    }

    let mut hasher = Sha256::new();
    for entry in manifest_map.values() {
        hasher.update(entry.relative_path.as_bytes());
        hasher.update(b"\n");
        hasher.update(entry.hash.as_bytes());
        hasher.update(b"\n");
    }
    let version_hash = format!("sha256:{:x}", hasher.finalize());

    let manifest_files: Vec<ManifestFile> = manifest_map.into_values().collect();
    let file_count = manifest_files.len();
    let files_truncated = file_count > SKILL_FILES_MAX_LIST;
    let files: Vec<String> = manifest_files
        .iter()
        .take(SKILL_FILES_MAX_LIST)
        .map(|entry| entry.relative_path.clone())
        .collect();

    Some(SkillVersionInfo {
        version_hash,
        files,
        files_truncated,
        file_count,
        manifest_files,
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
            if ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ')' | ']' | ',' | ';') {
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
