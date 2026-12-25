//! The visible transcript is the only boundary between subscriptions.
//! Copilot alone persists the full agent transcript.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Exchange {
    pub id: String,
    pub prompt: String,
    pub answer: String,
    pub source: String,
    pub model: String,
    pub time: u64,
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default)]
    pub interrupted: bool,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct History {
    pub visible: Vec<Exchange>,
    /// Hashes of recovery messages already sent on this native branch.
    /// Never export the messages through visible history.
    #[cfg(feature = "fusion-preview")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) fusion_notices: Vec<String>,
    pub native_session: Option<String>,
    #[serde(default)]
    pub agent_owner: Option<String>,
    pub branch: Option<String>,
}
impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("History")
            .field("exchanges", &self.visible.len())
            .finish_non_exhaustive()
    }
}
impl History {
    pub fn import(&self) -> Value {
        let mut events = Vec::with_capacity(self.visible.len() * 2);
        for pair in &self.visible {
            events.push(json!({"type":"user.message","data":{"content":pair.prompt}}));
            if !pair.answer.is_empty() {
                events.push(json!({"type":"assistant.message","data":{"content":pair.answer,"messageId":Uuid::new_v4().to_string()}}));
            }
        }
        json!({"events":events})
    }
    pub fn push(&mut self, pair: Exchange, native_id: String) {
        #[cfg(feature = "fusion-preview")]
        if self.native_session.as_deref() != Some(&native_id) {
            self.fusion_notices.clear();
        }
        self.branch = Some(format!("{}/{}", pair.source, pair.model));
        self.visible.push(pair);
        self.native_session = Some(native_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crossing_providers_exports_only_visible_text() {
        let mut h = History::default();
        let make = |source: &str| Exchange {
            id: "one".into(),
            prompt: "visible prompt".into(),
            answer: "visible answer".into(),
            source: source.into(),
            model: "demo".into(),
            time: 0,
            incomplete: false,
            interrupted: false,
        };
        h.push(make("chatgpt"), "hidden".into());
        h.agent_owner = Some("internal".into());
        let imported = h.import();
        assert_eq!(imported["events"].as_array().unwrap().len(), 2);
        assert_eq!(imported["events"][1]["data"]["content"], "visible answer");
        assert!(!imported.to_string().contains("hidden"));
        assert!(!imported.to_string().contains("internal"));
        h.push(make("copilot"), "native-only".into());
        let input = h.import()["events"].take();
        assert_eq!(input.as_array().unwrap().len(), 4);
        assert!(!input.to_string().contains("native-only"));
        assert!(!input.to_string().contains("internal"));
        assert!(!input.to_string().contains("hidden"));
    }
}
