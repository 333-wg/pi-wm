use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::AiError;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageGenRequest {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub prompt: String,
    pub size: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaGenResult {
    pub url: Option<String>,
    pub b64_json: Option<String>,
    pub revised_prompt: Option<String>,
}

pub async fn generate_image(
    http: &Client,
    req: &ImageGenRequest,
) -> Result<MediaGenResult, AiError> {
    let endpoint = format!(
        "{}/images/generations",
        req.base_url.trim_end_matches('/')
    );
    let body = json!({
        "model": req.model,
        "prompt": req.prompt,
        "size": req.size.as_deref().unwrap_or("1024x1024"),
        "n": 1
    });
    let resp = http
        .post(&endpoint)
        .bearer_auth(req.api_key.trim())
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(AiError::ProviderStatus {
            status: status.as_u16(),
            body: resp.text().await.unwrap_or_default(),
        });
    }
    let val: Value = resp.json().await?;
    let first = val
        .get("data")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or_else(|| AiError::InvalidResponse("missing image data array".into()))?;
    Ok(MediaGenResult {
        url: first.get("url").and_then(Value::as_str).map(ToOwned::to_owned),
        b64_json: first
            .get("b64_json")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        revised_prompt: first
            .get("revised_prompt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}
