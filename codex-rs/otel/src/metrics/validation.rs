use crate::metrics::error::MetricsError;
use crate::metrics::error::Result;
use crate::metrics::tags::APP_VERSION_TAG;
use std::collections::BTreeMap;

pub(crate) fn validate_tags(tags: &BTreeMap<String, String>) -> Result<()> {
    for (key, value) in tags {
        validate_tag(key, value)?;
    }
    Ok(())
}

pub(crate) fn validate_metric_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(MetricsError::EmptyMetricName);
    }
    if name.len() > 255
        || !name.as_bytes()[0].is_ascii_alphabetic()
        || !name.chars().all(is_metric_char)
    {
        return Err(MetricsError::InvalidMetricName {
            name: name.to_string(),
        });
    }
    Ok(())
}

pub(crate) fn validate_tag(key: &str, value: &str) -> Result<()> {
    validate_tag_component(key, "tag key", is_tag_char)?;
    // SemVer build metadata is part of the exact package version. Do not
    // broaden validation for other dimensions or for tag keys.
    validate_tag_component(value, "tag value", |c| {
        is_tag_char(c) || (key == APP_VERSION_TAG && c == '+')
    })
}

fn validate_tag_component(value: &str, label: &str, accepts: impl Fn(char) -> bool) -> Result<()> {
    if value.is_empty() {
        return Err(MetricsError::EmptyTagComponent {
            label: label.to_string(),
        });
    }
    if !value.chars().all(accepts) {
        return Err(MetricsError::InvalidTagComponent {
            label: label.to_string(),
            value: value.to_string(),
        });
    }
    Ok(())
}

fn is_metric_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')
}

fn is_tag_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')
}
