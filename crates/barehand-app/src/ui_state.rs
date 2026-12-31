//! Small durable UI state: the last conversation and folder to restore at startup.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UiState {
    #[serde(default)]
    pub last_session: Option<String>,
    #[serde(default)]
    pub last_folder: Option<String>,
    /// Display-only aliases. An alias neither grants project access nor changes a session's cwd.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_names: BTreeMap<String, String>,
    /// Ids of conversations whose last turn finished out of sight and still need attention.
    #[serde(default)]
    pub unread: Vec<String>,
    /// Conversations the person explicitly marked as unread; these survive a focus change until
    /// the conversation is opened or reviewed.
    #[serde(default)]
    pub manual_unread: Vec<String>,
    /// The Conversations heading is folded, hiding its rows.
    #[serde(default)]
    pub folded_conversations: bool,
    /// Relative order in compact menubar groups, never a change to session metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(rename = "sidebar_order")]
    pub menubar_order: BTreeMap<String, Vec<String>>,
    /// Favourite model ids per connection, in the order they were starred.
    #[serde(default)]
    pub favorite_models: BTreeMap<String, Vec<String>>,
    /// Recently picked model ids per connection, most recent first.
    #[serde(default)]
    pub recent_models: BTreeMap<String, Vec<String>>,
}

pub fn load(path: &Path) -> UiState {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save(path: &Path, state: &UiState) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(state).map_err(std::io::Error::other)?;
    barehand_core::paths::atomic_write(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_state_round_trips_and_ignores_damage() {
        let root = crate::test_support::temp_dir("ui-state");
        let path = root.join("ui.json");
        let state = UiState {
            last_session: Some("session-1".to_owned()),
            last_folder: Some("C:\\work".to_owned()),
            project_names: BTreeMap::from([("C:\\work".into(), "Atlas".into())]),
            unread: vec!["session-2".to_owned()],
            manual_unread: vec!["session-3".to_owned()],
            folded_conversations: true,
            menubar_order: BTreeMap::from([("pinned".into(), vec!["b".into(), "a".into()])]),
            favorite_models: BTreeMap::from([("openai".to_owned(), vec!["gpt-1".to_owned()])]),
            recent_models: BTreeMap::from([("openai".to_owned(), vec!["gpt-2".to_owned(), "gpt-1".to_owned()])]),
        };
        save(&path, &state).unwrap();
        assert_eq!(load(&path), state);
        std::fs::write(&path, br#"{"last_session":"session-1","last_folder":"C:\\work"}"#).unwrap();
        let older = load(&path);
        assert_eq!(older.last_session.as_deref(), Some("session-1"));
        assert!(older.unread.is_empty());
        assert!(older.project_names.is_empty());
        assert!(older.manual_unread.is_empty());
        assert!(!older.folded_conversations);
        assert!(older.favorite_models.is_empty());
        assert!(older.recent_models.is_empty());
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load(&path), UiState::default());
        assert_eq!(load(&root.join("missing.json")), UiState::default());
        let _ = std::fs::remove_dir_all(root);
    }
}
