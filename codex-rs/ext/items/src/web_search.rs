use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

// Standalone web-search item owned by the web extension. This is also the
// field-level representation exposed by app-server; core and rollout
// persistence only carry it inside an ExtensionItem envelope.
#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct WebSearchItem {
    pub id: String,
    pub query: String,
    pub action: Option<WebSearchAction>,
    /// Lifecycle status of the standalone search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
}

impl WebSearchItem {
    pub const IN_PROGRESS: &'static str = "inProgress";

    pub fn is_in_progress(&self) -> bool {
        match self.status.as_deref() {
            Some(Self::IN_PROGRESS | "in_progress") => true,
            Some(_) => false,
            None => self.action.is_none() && self.error.is_none(),
        }
    }

    pub fn terminal_status(&self) -> Option<WebSearchTerminal> {
        if self.is_in_progress() {
            return None;
        }
        // Preserve the existing fallback for extension-defined terminal values.
        Some(match self.status.as_deref() {
            Some(value) if value == WebSearchTerminal::Failed.as_str() => WebSearchTerminal::Failed,
            Some(value) if value == WebSearchTerminal::Cancelled.as_str() => WebSearchTerminal::Cancelled,
            _ => WebSearchTerminal::Completed,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSearchTerminal {
    Cancelled,
    Failed,
    Completed,
}

impl WebSearchTerminal {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Completed => "completed",
        }
    }
}

// App-server-facing description of the action performed by standalone web search.
#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type", rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum WebSearchAction {
    Search {
        query: Option<String>,
        queries: Option<Vec<String>>,
    },
    OpenPage {
        url: Option<String>,
    },
    FindInPage {
        url: Option<String>,
        pattern: Option<String>,
    },
    #[serde(other)]
    Other,
}

fn web_search_query_detail(query: &Option<String>, queries: &Option<Vec<String>>) -> String {
    query
        .clone()
        .filter(|query| !query.is_empty())
        .unwrap_or_else(|| {
            let items = queries.as_ref();
            let first = items
                .and_then(|queries| queries.iter().find(|query| !query.is_empty()))
                .cloned()
                .unwrap_or_default();
            if items.is_some_and(|queries| queries.len() > 1) && !first.is_empty() {
                format!("{first} ...")
            } else {
                first
            }
        })
}

pub fn web_search_action_detail(action: &WebSearchAction) -> String {
    match action {
        WebSearchAction::Search { query, queries } => web_search_query_detail(query, queries),
        WebSearchAction::OpenPage { url } => url.clone().unwrap_or_default(),
        WebSearchAction::FindInPage { url, pattern } => match (pattern, url) {
            (Some(pattern), Some(url)) => format!("'{pattern}' in {url}"),
            (Some(pattern), None) => format!("'{pattern}'"),
            (None, Some(url)) => url.clone(),
            (None, None) => String::new(),
        },
        WebSearchAction::Other => String::new(),
    }
}
