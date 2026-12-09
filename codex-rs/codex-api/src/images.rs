use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ImageGenerationRequest {
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<ImageBackground>,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<ImageQuality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ImageEditRequest {
    pub images: Vec<ImageUrl>,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<ImageBackground>,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<ImageQuality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageUrl {
    pub image_url: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageBackground {
    Transparent,
    Opaque,
    Auto,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageQuality {
    Low,
    Medium,
    High,
    Auto,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ImageResponse {
    pub created: u64,
    pub data: Vec<ImageData>,
    #[serde(default)]
    pub background: Option<ImageBackground>,
    #[serde(default)]
    pub quality: Option<ImageQuality>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default, deserialize_with = "deserialize_image_usage")]
    pub usage: ImageUsageReceipt,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageUsageReceipt {
    /// Successfully parsed counts, even if another reported field was invalid.
    pub counts: Option<codex_protocol::items::ImageGenerationUsage>,
    /// Fully qualified provider field names; malformed values are never logged.
    pub malformed_fields: Vec<&'static str>,
    pub inconsistent_totals: bool,
}

impl ImageUsageReceipt {
    /// "valid" describes receipt integrity, not completeness or availability of a price.
    pub fn status(&self) -> &'static str {
        if self.inconsistent_totals || !self.malformed_fields.is_empty() {
            "malformed"
        } else if self.counts.is_some() {
            "valid"
        } else {
            "missing"
        }
    }
}

fn deserialize_image_usage<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ImageUsageReceipt, D::Error> {
    use codex_protocol::items::ImageGenerationUsage;
    use serde_json::Value;

    let value = Value::deserialize(deserializer)?;
    let mut receipt = ImageUsageReceipt::default();
    let Some(object) = value.as_object() else {
        // Like Responses usage, an explicit JSON null means not reported.
        if !value.is_null() {
            receipt.malformed_fields.push("usage");
        }
        return Ok(receipt);
    };

    let malformed = &mut receipt.malformed_fields;
    let input_tokens = parse_count(object.get("input_tokens"), "input_tokens", malformed);
    let output_tokens = parse_count(object.get("output_tokens"), "output_tokens", malformed);
    let total_tokens = parse_count(object.get("total_tokens"), "total_tokens", malformed);
    let input_tokens_details = parse_details(
        object.get("input_tokens_details"),
        "input_tokens_details",
        [
            "input_tokens_details.image_tokens",
            "input_tokens_details.text_tokens",
        ],
        malformed,
    );
    let output_tokens_details = parse_details(
        object.get("output_tokens_details"),
        "output_tokens_details",
        [
            "output_tokens_details.image_tokens",
            "output_tokens_details.text_tokens",
        ],
        malformed,
    );
    let summary = input_tokens.zip(output_tokens);
    receipt.inconsistent_totals = exceeds_total(input_tokens, output_tokens, total_tokens)
        || summary.zip(total_tokens).is_some_and(|((input, output), total)| {
            input.checked_add(output) != Some(total)
        })
        || input_tokens_details.as_ref().is_some_and(|details| {
            exceeds_total(details.image_tokens, details.text_tokens, input_tokens)
                || exceeds_total(details.image_tokens, details.text_tokens, total_tokens)
        })
        || output_tokens_details.as_ref().is_some_and(|details| {
            exceeds_total(details.image_tokens, details.text_tokens, output_tokens)
                || exceeds_total(details.image_tokens, details.text_tokens, total_tokens)
        });
    receipt.counts = Some(ImageGenerationUsage {
        model: None,
        reported: true,
        input_tokens,
        output_tokens,
        total_tokens,
        input_tokens_details,
        output_tokens_details,
    });
    Ok(receipt)
}

fn parse_count(
    value: Option<&serde_json::Value>,
    path: &'static str,
    malformed: &mut Vec<&'static str>,
) -> Option<u64> {
    let value = value.filter(|value| !value.is_null())?;
    let count = value.as_u64();
    if count.is_none() {
        malformed.push(path);
    }
    count
}

fn parse_details(
    value: Option<&serde_json::Value>,
    path: &'static str,
    [image_path, text_path]: [&'static str; 2],
    malformed: &mut Vec<&'static str>,
) -> Option<codex_protocol::items::ImageTokenDetails> {
    let value = value.filter(|value| !value.is_null())?;
    let Some(object) = value.as_object() else {
        malformed.push(path);
        return None;
    };
    Some(codex_protocol::items::ImageTokenDetails {
        image_tokens: parse_count(object.get("image_tokens"), image_path, malformed),
        text_tokens: parse_count(object.get("text_tokens"), text_path, malformed),
    })
}

fn exceeds_total(first: Option<u64>, second: Option<u64>, total: Option<u64>) -> bool {
    first.zip(second).is_some_and(|(first, second)| {
        first
            .checked_add(second)
            .is_none_or(|sum| total.is_some_and(|total| sum > total))
    }) || total.is_some_and(|total| {
        [first, second]
            .into_iter()
            .flatten()
            .any(|component| component > total)
    })
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ImageData {
    pub b64_json: String,
}

