use std::path::Path;

use zip::CompressionMethod;
use zip::DateTime as ZipDateTime;
use zip::write::FileOptions;
use zip::ZipWriter;

use crate::skills::versioning::ManifestFile;
use crate::skills::versioning::SkillVersionInfo;

const SKILL_BUNDLES_DIR: &str = "skill-bundles";

pub(crate) struct BundleInfo {
    pub(crate) path: String,
    pub(crate) bytes: u64,
}

pub(crate) async fn ensure_bundle(
    codex_home: &Path,
    info: &SkillVersionInfo,
) -> Option<BundleInfo> {
    let bundle_dir = codex_home.join(SKILL_BUNDLES_DIR);
    let filename = format!("{}.zip", info.version_hash.replace(':', "-"));
    let bundle_path = bundle_dir.join(filename);
    if let Ok(meta) = tokio::fs::metadata(&bundle_path).await {
        return Some(BundleInfo {
            path: bundle_path.to_string_lossy().into_owned(),
            bytes: meta.len(),
        });
    }

    tokio::fs::create_dir_all(&bundle_dir).await.ok()?;
    let entries = info.manifest_files.clone();
    let bundle_path_clone = bundle_path.clone();
    let bytes = tokio::task::spawn_blocking(move || write_bundle(&bundle_path_clone, &entries))
        .await
        .ok()?
        .ok()?;

    Some(BundleInfo {
        path: bundle_path.to_string_lossy().into_owned(),
        bytes,
    })
}

fn write_bundle(path: &Path, entries: &[ManifestFile]) -> std::io::Result<u64> {
    let file = std::fs::File::create(path)?;
    let mut writer = ZipWriter::new(file);
    let fixed_time =
        ZipDateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).unwrap_or_default();
    let options = FileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(fixed_time)
        .unix_permissions(0o644);

    for entry in entries {
        let mut src = std::fs::File::open(&entry.abs_path)?;
        writer.start_file(entry.relative_path.as_str(), options)?;
        std::io::copy(&mut src, &mut writer)?;
    }

    let file = writer.finish()?;
    let bytes = file.metadata()?.len();
    Ok(bytes)
}
