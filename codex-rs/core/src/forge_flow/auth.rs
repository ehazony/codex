use std::collections::HashMap;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::time::sleep;

use crate::protocol::{Event, EventMsg, WarningEvent};
use crate::codex::{INITIAL_SUBMIT_ID, Session};

use super::config::AuthConfig;
use super::config::ForgeFlowConfig;
use super::credentials::{ForgeFlowCredentials, load as load_credentials, save as save_credentials};

const DEVICE_CODE_URL: &str = "https://oauth2.googleapis.com/device/code";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_url: String,
    #[serde(default)]
    verification_url_complete: Option<String>,
    expires_in: i64,
    #[serde(default)]
    interval: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    token_type: Option<String>,
    id_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdcAuthorizedUser {
    client_id: String,
    client_secret: String,
    refresh_token: String,
    #[serde(rename = "type", default)]
    creds_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UserInfoResponse {
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

pub(crate) async fn ensure_credentials(
    config: &ForgeFlowConfig,
    credentials_path: &std::path::Path,
    sess: &Session,
) -> std::io::Result<ForgeFlowCredentials> {
    let now_ts = OffsetDateTime::now_utc().unix_timestamp();
    let mut credentials =
        load_credentials(credentials_path).await?.unwrap_or_else(|| ForgeFlowCredentials {
        access_token: None,
        refresh_token: None,
        expires_at: None,
        token_type: None,
        id_token: None,
        user_id: None,
        user_email: None,
    });

    if credentials.is_access_token_valid(now_ts) {
        return Ok(credentials);
    }

    if credentials.refresh_token.is_some() {
        if let Ok(updated) = refresh_token(&config.auth, &credentials).await {
            credentials = merge_credentials(credentials, updated);
            save_credentials(credentials_path, &credentials).await?;
            return Ok(credentials);
        }
    }

    if let Some(updated) = refresh_from_adc(&config.auth).await? {
        credentials = merge_credentials(credentials, updated);
        save_credentials(credentials_path, &credentials).await?;
        return Ok(credentials);
    }

    let device = request_device_code(&config.auth).await?;
    let message = build_device_message(&device);
    sess.send_event_raw(Event {
        id: INITIAL_SUBMIT_ID.to_owned(),
        msg: EventMsg::Warning(WarningEvent { message }),
    })
    .await;

    let updated = poll_for_token(&config.auth, &device).await?;
    let mut merged = merge_credentials(credentials, updated);
    if let Some(id_token) = merged.id_token.clone() {
        let (sub, email) = decode_id_token(&id_token);
        if merged.user_id.is_none() {
            merged.user_id = sub;
        }
        if merged.user_email.is_none() {
            merged.user_email = email;
        }
    }

    save_credentials(credentials_path, &merged).await?;
    Ok(merged)
}

async fn refresh_from_adc(auth: &AuthConfig) -> std::io::Result<Option<ForgeFlowCredentials>> {
    let Some(path) = adc_default_path() else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }

    let contents = std::fs::read_to_string(&path)?;
    let creds = match serde_json::from_str::<AdcAuthorizedUser>(&contents) {
        Ok(creds) => creds,
        Err(_) => return Ok(None),
    };

    if matches!(creds.creds_type.as_deref(), Some(t) if t != "authorized_user") {
        return Ok(None);
    }

    let client = reqwest::Client::new();
    let scope = auth.oauth_scopes.join(" ");
    let mut payload = HashMap::new();
    payload.insert("client_id", creds.client_id.as_str());
    payload.insert("client_secret", creds.client_secret.as_str());
    payload.insert("refresh_token", creds.refresh_token.as_str());
    payload.insert("grant_type", "refresh_token");
    payload.insert("scope", scope.as_str());

    let response = client
        .post(TOKEN_URL)
        .form(&payload)
        .send()
        .await
        .map_err(to_io_error)?
        .error_for_status()
        .map_err(to_io_error)?
        .json::<TokenResponse>()
        .await
        .map_err(to_io_error)?;

    let mut credentials = token_response_to_credentials(response)?;
    if let Some(id_token) = credentials.id_token.clone() {
        let (sub, email) = decode_id_token(&id_token);
        credentials.user_id = sub;
        credentials.user_email = email;
    }
    if let Some(access_token) = credentials.access_token.as_ref() {
        if let Ok((sub, email)) = fetch_user_info(access_token).await {
            if credentials.user_id.is_none() {
                credentials.user_id = sub;
            }
            if credentials.user_email.is_none() {
                credentials.user_email = email;
            }
        }
    }

    Ok(Some(credentials))
}

async fn fetch_user_info(access_token: &str) -> std::io::Result<(Option<String>, Option<String>)> {
    let client = reqwest::Client::new();
    let response = client
        .get(USERINFO_URL)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(to_io_error)?
        .error_for_status()
        .map_err(to_io_error)?
        .json::<UserInfoResponse>()
        .await
        .map_err(to_io_error)?;

    Ok((response.sub, response.email))
}

fn adc_default_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(std::path::PathBuf::from(home).join(".config/gcloud/application_default_credentials.json"))
}

async fn request_device_code(auth: &AuthConfig) -> std::io::Result<DeviceCodeResponse> {
    let client = reqwest::Client::new();
    let scope = auth.oauth_scopes.join(" ");
    let mut payload = HashMap::new();
    payload.insert("client_id", auth.oauth_client_id.as_str());
    payload.insert("scope", scope.as_str());

    let response = client
        .post(DEVICE_CODE_URL)
        .form(&payload)
        .send()
        .await
        .map_err(to_io_error)?
        .error_for_status()
        .map_err(to_io_error)?
        .json::<DeviceCodeResponse>()
        .await
        .map_err(to_io_error)?;
    Ok(response)
}

async fn refresh_token(
    auth: &AuthConfig,
    credentials: &ForgeFlowCredentials,
) -> std::io::Result<ForgeFlowCredentials> {
    let refresh_token = credentials
        .refresh_token
        .as_ref()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing refresh token"))?;
    let client = reqwest::Client::new();
    let mut payload = HashMap::new();
    payload.insert("client_id", auth.oauth_client_id.as_str());
    payload.insert("refresh_token", refresh_token.as_str());
    payload.insert("grant_type", "refresh_token");
    if let Some(secret) = auth.oauth_client_secret.as_ref() {
        payload.insert("client_secret", secret.as_str());
    }

    let response = client
        .post(TOKEN_URL)
        .form(&payload)
        .send()
        .await
        .map_err(to_io_error)?
        .error_for_status()
        .map_err(to_io_error)?
        .json::<TokenResponse>()
        .await
        .map_err(to_io_error)?;

    token_response_to_credentials(response)
}

async fn poll_for_token(
    auth: &AuthConfig,
    device: &DeviceCodeResponse,
) -> std::io::Result<ForgeFlowCredentials> {
    let client = reqwest::Client::new();
    let interval = device.interval.unwrap_or(5).max(1) as u64;
    let deadline = OffsetDateTime::now_utc().unix_timestamp() + device.expires_in;

    loop {
        if OffsetDateTime::now_utc().unix_timestamp() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "device flow expired",
            ));
        }

        let mut payload = HashMap::new();
        payload.insert("client_id", auth.oauth_client_id.as_str());
        payload.insert("device_code", device.device_code.as_str());
        payload.insert("grant_type", "urn:ietf:params:oauth:grant-type:device_code");
        if let Some(secret) = auth.oauth_client_secret.as_ref() {
            payload.insert("client_secret", secret.as_str());
        }

        let response = client
            .post(TOKEN_URL)
            .form(&payload)
            .send()
            .await
            .map_err(to_io_error)?
            .json::<TokenResponse>()
            .await
            .map_err(to_io_error)?;

        if let Some(error) = response.error.as_deref() {
            match error {
                "authorization_pending" => {
                    sleep(Duration::from_secs(interval)).await;
                    continue;
                }
                "slow_down" => {
                    sleep(Duration::from_secs(interval + 2)).await;
                    continue;
                }
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        response
                            .error_description
                            .unwrap_or_else(|| error.to_string()),
                    ));
                }
            }
        }

        return token_response_to_credentials(response);
    }
}

fn token_response_to_credentials(response: TokenResponse) -> std::io::Result<ForgeFlowCredentials> {
    let now_ts = OffsetDateTime::now_utc().unix_timestamp();
    let expires_at = response.expires_in.map(|ttl| now_ts + ttl);

    Ok(ForgeFlowCredentials {
        access_token: response.access_token,
        refresh_token: response.refresh_token,
        expires_at,
        token_type: response.token_type,
        id_token: response.id_token,
        user_id: None,
        user_email: None,
    })
}

fn merge_credentials(
    mut existing: ForgeFlowCredentials,
    update: ForgeFlowCredentials,
) -> ForgeFlowCredentials {
    if update.access_token.is_some() {
        existing.access_token = update.access_token;
    }
    if update.refresh_token.is_some() {
        existing.refresh_token = update.refresh_token;
    }
    if update.expires_at.is_some() {
        existing.expires_at = update.expires_at;
    }
    if update.token_type.is_some() {
        existing.token_type = update.token_type;
    }
    if update.id_token.is_some() {
        existing.id_token = update.id_token;
    }
    if update.user_id.is_some() {
        existing.user_id = update.user_id;
    }
    if update.user_email.is_some() {
        existing.user_email = update.user_email;
    }
    existing
}

fn decode_id_token(id_token: &str) -> (Option<String>, Option<String>) {
    let mut parts = id_token.split('.');
    let _header = parts.next();
    let payload = parts.next();
    if payload.is_none() {
        return (None, None);
    }

    let payload = payload.unwrap();
    let decoded = URL_SAFE_NO_PAD.decode(payload.as_bytes()).ok();
    let decoded = decoded.and_then(|bytes| String::from_utf8(bytes).ok());
    let Some(decoded) = decoded else {
        return (None, None);
    };
    let json = serde_json::from_str::<Value>(&decoded).ok();
    let Some(json) = json else {
        return (None, None);
    };

    let sub = json
        .get("sub")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    let email = json
        .get("email")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    (sub, email)
}

fn build_device_message(device: &DeviceCodeResponse) -> String {
    let mut message = format!(
        "Forge Flow login required. Visit {} and enter code {}.",
        device.verification_url, device.user_code
    );
    if let Some(complete) = device.verification_url_complete.as_ref() {
        message.push_str(&format!(" You can also open: {complete}"));
    }
    message
}

fn to_io_error(err: reqwest::Error) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, err)
}
