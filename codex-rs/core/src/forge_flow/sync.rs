use std::path::Path;
use serde_json::json;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::time::sleep;
use tracing::info;
use tracing::warn;
use rand::Rng;
use rand::rng;
use std::future::Future;

use crate::codex::Session;
use crate::protocol::{Event, EventMsg, WarningEvent};
use crate::codex::INITIAL_SUBMIT_ID;

use super::auth::ensure_credentials;
use super::config::ForgeFlowConfig;
use crate::git_info::get_git_repo_root;

pub(crate) fn spawn_startup_sync(sess: std::sync::Arc<Session>) {
    tokio::spawn(async move {
        if let Err(err) = run_startup_sync(&sess).await {
            warn!("forge flow startup sync failed: {err}");
        }
    });
}

async fn run_startup_sync(sess: &std::sync::Arc<Session>) -> std::io::Result<()> {
    let cwd = sess.get_config().await.cwd.clone();
    let Some(repo_root) = get_git_repo_root(&cwd) else {
        sess.send_event_raw(Event {
            id: INITIAL_SUBMIT_ID.to_owned(),
            msg: EventMsg::Warning(WarningEvent {
                message: "Forge Flow sync skipped: repo root not found.".to_string(),
            }),
        })
        .await;
        return Ok(());
    };

    let Some(config) = super::config::load_for_repo(&repo_root)? else {
        return Ok(());
    };
    let credentials_path = super::config::credentials_path_for_repo(&repo_root);

    let credentials = ensure_credentials(&config, &credentials_path, sess).await?;
    let access_token = match credentials.access_token.as_ref() {
        Some(token) if !token.is_empty() => token.clone(),
        _ => {
            sess.send_event_raw(Event {
                id: INITIAL_SUBMIT_ID.to_owned(),
                msg: EventMsg::Warning(WarningEvent {
                    message: "Forge Flow auth unavailable; skipping startup sync.".to_string(),
                }),
            })
            .await;
            return Ok(());
        }
    };

    let codex_home = sess.get_config().await.codex_home.clone();
    upload_skill_events(&config, &access_token, &credentials, &codex_home).await?;
    upload_skill_bundles(&config, &access_token, &codex_home).await?;
    upload_cu_cache(&config, &access_token, &codex_home).await?;
    pull_remote_cu_cache(&config, &access_token, &codex_home).await?;

    Ok(())
}

async fn upload_skill_events(
    config: &ForgeFlowConfig,
    access_token: &str,
    credentials: &super::credentials::ForgeFlowCredentials,
    codex_home: &Path,
) -> std::io::Result<()> {
    let events_path = codex_home.join("skill-events").join("pending.jsonl");
    if !events_path.exists() {
        return Ok(());
    }

    let file = tokio::fs::File::open(&events_path).await?;
    let mut reader = BufReader::new(file).lines();
    let client = reqwest::Client::new();
    let mut uploaded = 0usize;

    while let Some(line) = reader.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(val) => val,
            Err(err) => {
                warn!("invalid skill event line: {err}");
                continue;
            }
        };

        let event_fields = build_event_fields(&value, credentials);
        let body = json!({ "fields": event_fields });
        let url = firestore_collection_url(&config.firebase.project_id, &config.firebase.collection_skill_events);

        with_retry("firestore skill_event upload", || async {
            let response = client
                .post(url.clone())
                .bearer_auth(access_token)
                .json(&body)
                .send()
                .await
                .map_err(to_io_error)?;

            if !response.status().is_success() {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!("failed to upload skill event ({status}): {text}"),
                ));
            }
            Ok(())
        })
        .await?;
        uploaded += 1;
    }

    if uploaded > 0 {
        archive_uploaded_file(&events_path).await?;
    }

    Ok(())
}

async fn upload_skill_bundles(
    config: &ForgeFlowConfig,
    access_token: &str,
    codex_home: &Path,
) -> std::io::Result<()> {
    let bundles_dir = codex_home.join("skill-bundles");
    if !bundles_dir.exists() {
        return Ok(());
    }

    let mut entries = tokio::fs::read_dir(&bundles_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("bundle");
        let object_name = format!("{}/{}", config.firebase.prefix_skill_bundles, file_name);
        upload_storage_object(&config.firebase.bucket, &object_name, access_token, &path).await?;
    }

    Ok(())
}

async fn upload_cu_cache(
    config: &ForgeFlowConfig,
    access_token: &str,
    codex_home: &Path,
) -> std::io::Result<()> {
    let cache_dir = codex_home.join("cu-cache");
    if !cache_dir.exists() {
        return Ok(());
    }

    let mut entries = tokio::fs::read_dir(&cache_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("cu.jsonl");
        let object_name = format!("{}/{}", config.firebase.prefix_cu_cache, file_name);
        upload_storage_object(&config.firebase.bucket, &object_name, access_token, &path).await?;
    }

    Ok(())
}

async fn pull_remote_cu_cache(
    config: &ForgeFlowConfig,
    access_token: &str,
    codex_home: &Path,
) -> std::io::Result<()> {
    let cache_dir = codex_home.join("cu-cache");
    tokio::fs::create_dir_all(&cache_dir).await?;

    let objects = list_storage_objects(
        &config.firebase.bucket,
        &format!("{}/", config.firebase.prefix_cu_cache),
        access_token,
    )
    .await?;

    for object in objects {
        let Some(file_name) = object.strip_prefix(&format!("{}/", config.firebase.prefix_cu_cache)) else {
            continue;
        };
        if file_name.is_empty() {
            continue;
        }
        let local_path = cache_dir.join(file_name);
        if local_path.exists() {
            continue;
        }
        download_storage_object(&config.firebase.bucket, &object, access_token, &local_path).await?;
    }

    Ok(())
}

fn build_event_fields(
    value: &Value,
    credentials: &super::credentials::ForgeFlowCredentials,
) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();

    let payload = value.to_string();
    insert_string_field(&mut fields, "payload", Some(payload.as_str()));
    insert_string_field(&mut fields, "event_type", extract_string(value, &["event_type"]));
    insert_string_field(&mut fields, "timestamp", extract_string(value, &["timestamp"]));
    insert_string_field(&mut fields, "skill_name", extract_string(value, &["skill", "name"]));
    insert_string_field(
        &mut fields,
        "skill_version",
        extract_string(value, &["skill", "version_hash"]),
    );
    insert_string_field(&mut fields, "skill_scope", extract_string(value, &["skill", "scope"]));
    insert_string_field(&mut fields, "cu_id", extract_string(value, &["context", "cu_id"]));
    insert_string_field(
        &mut fields,
        "session_id",
        extract_string(value, &["context", "session_id"]),
    );
    insert_string_field(
        &mut fields,
        "user_id",
        extract_string(value, &["context", "user_id"]),
    );
    insert_string_field(
        &mut fields,
        "repo_name",
        extract_string(value, &["context", "repo_name"]),
    );

    if let Some(email) = credentials.user_email.as_ref() {
        insert_string_field(&mut fields, "actor_email", Some(email));
    }
    if let Some(id) = credentials.user_id.as_ref() {
        insert_string_field(&mut fields, "actor_id", Some(id));
    }

    fields
}

fn insert_string_field(fields: &mut serde_json::Map<String, Value>, key: &str, value: Option<&str>) {
    let Some(value) = value else {
        return;
    };
    if value.trim().is_empty() {
        return;
    }
    fields.insert(
        key.to_string(),
        json!({ "stringValue": value }),
    );
}

fn extract_string<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cursor = value;
    for key in path {
        cursor = cursor.get(*key)?;
    }
    cursor.as_str()
}

fn firestore_collection_url(project_id: &str, collection: &str) -> String {
    format!(
        "https://firestore.googleapis.com/v1/projects/{project_id}/databases/(default)/documents/{collection}")
}

async fn upload_storage_object(
    bucket: &str,
    object_name: &str,
    access_token: &str,
    path: &Path,
) -> std::io::Result<()> {
    let content = tokio::fs::read(path).await?;
    let encoded_name = url_encode(object_name);
    let url = format!(
        "https://storage.googleapis.com/upload/storage/v1/b/{bucket}/o?uploadType=media&name={encoded_name}"
    );

    let client = reqwest::Client::new();
    with_retry("storage upload", || async {
        let response = client
            .post(url.clone())
            .bearer_auth(access_token)
            .body(content.clone())
            .send()
            .await
            .map_err(to_io_error)?;

        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("upload failed ({status}): {text}"),
            ))
        }
    })
    .await
}

async fn list_storage_objects(
    bucket: &str,
    prefix: &str,
    access_token: &str,
) -> std::io::Result<Vec<String>> {
    let encoded_prefix = url_encode(prefix);
    let url = format!(
        "https://storage.googleapis.com/storage/v1/b/{bucket}/o?prefix={encoded_prefix}"
    );
    let client = reqwest::Client::new();
    with_retry("storage list", || async {
        let response = client
            .get(url.clone())
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(to_io_error)?
            .error_for_status()
            .map_err(to_io_error)?;

        let body: Value = response.json().await.map_err(to_io_error)?;
        let items = body.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut names = Vec::new();
        for item in items {
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                names.push(name.to_string());
            }
        }
        Ok(names)
    })
    .await
}

async fn download_storage_object(
    bucket: &str,
    object_name: &str,
    access_token: &str,
    destination: &Path,
) -> std::io::Result<()> {
    let encoded_name = url_encode(object_name);
    let url = format!(
        "https://storage.googleapis.com/storage/v1/b/{bucket}/o/{encoded_name}?alt=media"
    );
    let client = reqwest::Client::new();
    with_retry("storage download", || async {
        let response = client
            .get(url.clone())
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(to_io_error)?
            .error_for_status()
            .map_err(to_io_error)?;
        let bytes = response.bytes().await.map_err(to_io_error)?;
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(destination, bytes).await?;
        Ok(())
    })
    .await
}

async fn archive_uploaded_file(path: &Path) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent")
    })?;
    let archive_dir = parent.join("uploaded");
    tokio::fs::create_dir_all(&archive_dir).await?;
    let ts = OffsetDateTime::now_utc().unix_timestamp();
    let archive_path = archive_dir.join(format!("uploaded-{ts}.jsonl"));
    tokio::fs::rename(path, &archive_path).await?;
    info!("archived skill events to {:?}", archive_path);
    Ok(())
}

fn url_encode(input: &str) -> String {
    url::form_urlencoded::byte_serialize(input.as_bytes()).collect()
}

fn to_io_error(err: reqwest::Error) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, err)
}

async fn with_retry<T, Fut>(
    label: &str,
    mut op: impl FnMut() -> Fut,
) -> std::io::Result<T>
where
    Fut: Future<Output = std::io::Result<T>>,
{
    const MAX_ATTEMPTS: usize = 3;
    const BASE_DELAY_MS: u64 = 500;

    let mut attempt = 0;
    loop {
        attempt += 1;
        match op().await {
            Ok(result) => return Ok(result),
            Err(err) if attempt < MAX_ATTEMPTS => {
                let backoff = BASE_DELAY_MS.saturating_mul(2_u64.pow(attempt as u32 - 1));
                let jitter = rng().random_range(0..250);
                warn!("{label} failed (attempt {attempt}/{MAX_ATTEMPTS}): {err}");
                sleep(std::time::Duration::from_millis(backoff + jitter)).await;
            }
            Err(err) => return Err(err),
        }
    }
}
