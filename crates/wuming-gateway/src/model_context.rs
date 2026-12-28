use serde::Deserialize;
use serde_json::Value;
use std::sync::OnceLock;
use url::Url;

const MODEL_PRESETS_RAW: &str = include_str!("model_presets.json");

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfficialModelContextEntry {
    pub provider: String,
    pub family: String,
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub apis: Vec<String>,
    pub context_window: u32,
    pub max_output_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct PresetsBundle {
    official: Vec<OfficialModelContextEntry>,
}

static PRESETS_JSON_CACHE: OnceLock<Value> = OnceLock::new();
static OFFICIAL_CATALOG_CACHE: OnceLock<Vec<OfficialModelContextEntry>> = OnceLock::new();

pub fn model_presets_payload() -> &'static Value {
    PRESETS_JSON_CACHE.get_or_init(|| {
        serde_json::from_str(MODEL_PRESETS_RAW)
            .unwrap_or_else(|_| serde_json::json!({ "presets": [], "official": [] }))
    })
}

pub fn official_model_contexts() -> &'static [OfficialModelContextEntry] {
    OFFICIAL_CATALOG_CACHE
        .get_or_init(|| {
            serde_json::from_str::<PresetsBundle>(MODEL_PRESETS_RAW)
                .map(|b| b.official)
                .unwrap_or_default()
        })
        .as_slice()
}

pub fn is_valid_context_mode(mode: &str) -> bool {
    matches!(
        mode,
        "official"
            | "manual"
            | "recommended-32k"
            | "recommended-64k"
            | "recommended-128k"
            | "recommended-258k"
            | "recommended-475k"
            | "recommended-1m"
    )
}

pub fn recommended_model_context(mode: &str) -> Option<(u32, u32)> {
    match mode {
        "recommended-32k" => Some((32_768, 4_096)),
        "recommended-64k" => Some((65_536, 8_192)),
        "recommended-128k" => Some((131_072, 16_384)),
        "recommended-258k" => Some((258_000, 16_384)),
        "recommended-475k" => Some((475_000, 16_384)),
        "recommended-1m" => Some((1_000_000, 16_384)),
        _ => None,
    }
}

fn endpoint_key(base_url: &str) -> Option<String> {
    let url = Url::parse(base_url.trim()).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_end_matches('/');
    Some(format!("{origin}{path}"))
}

pub fn find_official_model_context(
    base_url: &str,
    model_id: &str,
    api: &str,
) -> Option<&'static OfficialModelContextEntry> {
    let endpoint = endpoint_key(base_url)?;
    official_model_contexts().iter().find(|entry| {
        entry.id == model_id
            && entry.apis.iter().any(|a| a == api)
            && endpoint_key(&entry.base_url).as_deref() == Some(endpoint.as_str())
    })
}

pub fn resolve_model_context_limits(
    fallback_context: u32,
    fallback_output: u32,
    mode: Option<&str>,
    official: Option<&OfficialModelContextEntry>,
) -> (u32, u32) {
    let saved = (fallback_context.max(1), fallback_output.max(1));
    match mode {
        Some("official") => match official {
            Some(off) => (off.context_window, off.max_output_tokens),
            None => saved,
        },
        None | Some("manual") => saved,
        Some(other) => match recommended_model_context(other) {
            Some((rec_ctx, rec_out)) => match official {
                Some(off) => (
                    rec_ctx.min(off.context_window),
                    rec_out.min(off.max_output_tokens),
                ),
                None => (rec_ctx, rec_out),
            },
            None => saved,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_recommended_and_official_context_limits() {
        assert!(!official_model_contexts().is_empty());
        assert_eq!(
            resolve_model_context_limits(32_768, 4_096, Some("recommended-258k"), None),
            (258_000, 16_384)
        );
        assert_eq!(
            resolve_model_context_limits(32_768, 4_096, Some("recommended-475k"), None),
            (475_000, 16_384)
        );
        assert_eq!(
            resolve_model_context_limits(32_768, 4_096, Some("recommended-1m"), None),
            (1_000_000, 16_384)
        );
        let claude = find_official_model_context(
            "https://api.anthropic.com/v1",
            "claude-haiku-4-5",
            "anthropic-messages",
        );
        assert!(claude.is_some());
        let off = claude.unwrap();
        assert_eq!(off.context_window, 200_000);
        // Recommended 1M should be clamped to Claude Haiku 4.5's official 200K context window
        let (clamped_ctx, clamped_out) =
            resolve_model_context_limits(32_768, 4_096, Some("recommended-1m"), Some(off));
        assert_eq!(clamped_ctx, 200_000);
        assert_eq!(clamped_out, 16_384);
        // Official mode should adopt full official limits
        assert_eq!(
            resolve_model_context_limits(32_768, 4_096, Some("official"), Some(off)),
            (200_000, 64_000)
        );
    }
}
