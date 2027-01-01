//! Draft keys are conversation ids, absolute project paths, or the empty key for a new loose chat.
//!
//! Freshly pasted images stay in memory. An unsent image returned from the queue
//! already has a session-local file; persist only its basename, never the pixels.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredDraft {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub files: Vec<StoredFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StoredFile {
    ReturnedImage {
        name: String,
        stored: String,
    },
    Text {
        name: String,
        size: u64,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<std::path::PathBuf>,
    },
    Path {
        name: String,
        size: u64,
        path: String,
    },
    /// A recorded clip, kept as the native audio attachment it was: its type travels with it, so
    /// a restored draft sends audio again instead of quoting the path as an ordinary file.
    Audio {
        name: String,
        size: u64,
        extension: String,
        format: String,
        mime: String,
        path: String,
    },
}

pub fn load(path: &Path) -> HashMap<String, StoredDraft> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn save(path: &Path, drafts: &HashMap<String, StoredDraft>) -> std::io::Result<()> {
    let ordered: BTreeMap<&str, &StoredDraft> = drafts.iter().map(|(key, draft)| (key.as_str(), draft)).collect();
    let bytes = serde_json::to_vec(&ordered).map_err(std::io::Error::other)?;
    barehand_core::paths::atomic_write(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_round_trip_text_and_files() {
        let root = crate::test_support::temp_dir("drafts");
        let path = root.join("drafts.json");
        let mut drafts = HashMap::new();
        drafts.insert(
            "session-1".to_owned(),
            StoredDraft {
                text: "half written".to_owned(),
                files: vec![
                    StoredFile::Text {
                        name: "notes.md".to_owned(),
                        size: 4,
                        content: "text".to_owned(),
                        path: None,
                    },
                    StoredFile::Path {
                        name: "data.csv".to_owned(),
                        size: 12,
                        path: "C:\\work\\data.csv".to_owned(),
                    },
                    StoredFile::Audio {
                        name: "clip.wav".to_owned(),
                        size: 2048,
                        extension: "wav".to_owned(),
                        format: "wav".to_owned(),
                        mime: "audio/wav".to_owned(),
                        path: "C:\\work\\clip.wav".to_owned(),
                    },
                ],
            },
        );
        save(&path, &drafts).unwrap();
        assert_eq!(load(&path), drafts);
        std::fs::write(&path, b"not json").unwrap();
        assert!(load(&path).is_empty());
        assert!(load(&root.join("missing.json")).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
