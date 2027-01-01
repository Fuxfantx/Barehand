//! Small durable UI state: the last conversation and folder to restore at startup.

use std::collections::BTreeMap;
use std::path::Path;

use barehand_core::config::{read_settings, settings_bytes};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UiState {
    pub last_session: Option<String>,
    pub last_folder: Option<String>,
    /// Display-only aliases. An alias neither grants project access nor changes a session's cwd.
    pub project_names: BTreeMap<String, String>,
    /// Ids of conversations whose last turn finished out of sight and still need attention.
    pub unread: Vec<String>,
    /// Conversations the person explicitly marked as unread; these survive a focus change until
    /// the conversation is opened or reviewed.
    pub manual_unread: Vec<String>,
    /// The Conversations heading is folded, hiding its rows.
    pub folded_conversations: bool,
    /// Relative order in compact menubar groups, never a change to session metadata.
    #[serde(rename = "sidebar_order")]
    pub menubar_order: BTreeMap<String, Vec<String>>,
    /// Desktop preference. Persistent temporarily requires tools without changing it.
    pub tools_disabled: bool,
    /// Favourite model ids in star order. The reserved `/fiatlux` group contains
    /// local file identities, never a provider or a source of model availability.
    pub favorite_models: BTreeMap<String, Vec<String>>,
    /// Recently picked model ids per connection, most recent first.
    pub recent_models: BTreeMap<String, Vec<String>>,
}

/// Queue normalization with the regular profile writer; never turn a failed read into a save.
pub fn load(path: &Path) -> (UiState, bool) {
    let Ok((state, source)) = read_settings::<UiState>(path) else {
        return (UiState::default(), false);
    };
    let dirty = source.is_some_and(|bytes| settings_bytes(&state).is_ok_and(|canonical| canonical != bytes));
    (state, dirty)
}

pub fn save(path: &Path, state: &UiState) -> std::io::Result<()> {
    let bytes = settings_bytes(state).map_err(std::io::Error::other)?;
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
            tools_disabled: true,
            menubar_order: BTreeMap::from([("pinned".into(), vec!["b".into(), "a".into()])]),
            favorite_models: BTreeMap::from([("openai".to_owned(), vec!["gpt-1".to_owned()])]),
            recent_models: BTreeMap::from([("openai".to_owned(), vec!["gpt-2".to_owned(), "gpt-1".to_owned()])]),
        };
        save(&path, &state).unwrap();
        assert_eq!(load(&path), (state, false));
        std::fs::write(
            &path,
            br#"{"obsolete":true,"last_session":"session-1","last_folder":"C:\\work"}"#,
        )
        .unwrap();
        let (older, dirty) = load(&path);
        assert!(dirty);
        assert_eq!(older.last_session.as_deref(), Some("session-1"));
        assert!(older.unread.is_empty());
        assert!(older.project_names.is_empty());
        assert!(older.manual_unread.is_empty());
        assert!(!older.folded_conversations);
        assert!(!older.tools_disabled);
        assert!(older.favorite_models.is_empty());
        assert!(older.recent_models.is_empty());
        save(&path, &older).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(saved.get("obsolete").is_none());
        assert_eq!(saved["project_names"], serde_json::json!({}));
        assert_eq!(load(&path), (older, false));
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load(&path), (UiState::default(), false));
        assert_eq!(load(&root.join("missing.json")), (UiState::default(), false));
        let _ = std::fs::remove_dir_all(root);
    }
}
