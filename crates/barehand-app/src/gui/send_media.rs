//! Prepare a message off the window thread. Live-session writes belong to the batch until accepted.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use barehand_agent::{UserAudio, UserImage};
use barehand_core::CancelToken;
use barehand_core::session::{MediaFolder, SessionFiles, SessionMeta, SessionStore, StagedSession};

use super::attachments::{self, PendingAudio};

pub(super) enum SendImage {
    Stored(String),
    Pending {
        bytes: Arc<Vec<u8>>,
        extension: &'static str,
    },
}

#[derive(Clone, Copy)]
pub(super) enum MediaMode {
    /// Reserve names for the outbox. There is no receiving model yet.
    Store,
    Send {
        image: bool,
        audio: bool,
    },
}

#[derive(Default)]
struct PendingWrites {
    stage: Option<StagedSession>,
    workspace: Option<PathBuf>,
    files: PendingMedia,
}

#[derive(Default)]
pub(super) struct PendingMedia(Vec<PathBuf>);

impl PendingMedia {
    pub fn commit(&mut self) {
        self.0.clear();
    }
}

impl Drop for PendingMedia {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for PendingWrites {
    fn drop(&mut self) {
        if let Some(dir) = &self.workspace {
            // Only a fresh managed folder, and only if it is still empty.
            let _ = std::fs::remove_dir(dir);
        }
    }
}

#[derive(Default)]
pub(super) struct SendPrepared {
    pub images: Vec<UserImage>,
    pub image_names: Vec<String>,
    pub image_fallback: Vec<String>,
    pub audio: Vec<UserAudio>,
    pub audio_names: Vec<String>,
    pub audio_fallback: Vec<String>,
    writes: PendingWrites,
}

impl SendPrepared {
    pub fn new_user(&mut self, text: String) -> barehand_agent::Start {
        barehand_agent::Start::NewUser {
            text,
            images: std::mem::take(&mut self.images),
        }
    }

    pub fn publish(&mut self) -> Result<bool, String> {
        let Some(stage) = self.writes.stage.take() else {
            return Ok(false);
        };
        stage.publish().map_err(|e| e.to_string())?;
        Ok(true)
    }

    pub fn commit(&mut self) {
        self.writes.files.commit();
        self.writes.workspace = None;
    }

    /// Transfer only newly allocated *live* files. A staged session is published as a unit and
    /// an existing outbox image already has a different owner.
    pub fn take_media(&mut self) -> PendingMedia {
        std::mem::take(&mut self.writes.files)
    }

    /// Only native media will have a journal attachment. Fallbacks are part of the text.
    pub fn direct_text(&mut self, mut text: String) -> String {
        self.image_names.truncate(self.images.len());
        self.append_paths(&mut text);
        text
    }

    pub fn append_paths(&mut self, text: &mut String) {
        for path in self.image_fallback.drain(..).chain(self.audio_fallback.drain(..)) {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&path);
        }
    }
}

fn check(cancel: &CancelToken) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err("Message preparation was cancelled".into())
    } else {
        Ok(())
    }
}

pub(super) fn working_folder(cwd: &Path, managed: bool) -> Result<(), String> {
    match cwd.metadata() {
        Ok(info) if info.is_dir() => Ok(()),
        Err(e) if managed && e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(cwd).map_err(|e| format!("{}: {e}", cwd.display()))
        }
        Err(e) => Err(format!("{}: {e}", cwd.display())),
        Ok(_) => Err(format!("Not a folder: {}", cwd.display())),
    }
}

pub(super) struct MediaBatch<'a> {
    pub clips: &'a [PendingAudio],
    pub images: &'a [SendImage],
    pub mode: MediaMode,
}

impl MediaBatch<'_> {
    pub fn prepare(
        self,
        store: &SessionStore,
        id: &str,
        new: Option<&SessionMeta>,
        cancel: &CancelToken,
    ) -> Result<SendPrepared, String> {
        check(cancel)?;
        let files = store.files(id).map_err(|error| error.to_string())?;
        let mut ready = SendPrepared::default();
        if let Some(meta) = new {
            if meta.id != id {
                return Err("The conversation changed during preparation.".into());
            }
            let workspace = store.paths().root().join("conversations").join(id);
            if meta.project.is_none() && workspace == Path::new(&meta.cwd) {
                std::fs::create_dir_all(workspace.parent().expect("managed folder")).map_err(|e| e.to_string())?;
                std::fs::create_dir(&workspace).map_err(|e| e.to_string())?;
                ready.writes.workspace = Some(workspace);
            } else {
                working_folder(Path::new(&meta.cwd), false)?;
            }
            let stage = store
                .stage_interactive(meta, |pending| {
                    self.write(pending, &files, &mut ready, cancel)
                        .map_err(barehand_core::Error::invalid)
                })
                .map_err(|e| e.to_string())?;
            ready.writes.stage = Some(stage);
        } else {
            self.write(&files, &files, &mut ready, cancel)?;
        }
        Ok(ready)
    }

    fn write(
        self,
        files: &SessionFiles,
        published: &SessionFiles,
        ready: &mut SendPrepared,
        cancel: &CancelToken,
    ) -> Result<(), String> {
        // The stage already owns its whole tree. In a live session only the names
        // allocated by this batch are ours, never the outbox's stored images.
        let live = files.dir == published.dir;
        let mut image_folder = None;
        for source in self.images {
            check(cancel)?;
            let buffer;
            let (name, extension, bytes) = match source {
                SendImage::Pending { bytes, extension } => {
                    let name = image_folder
                        .get_or_insert_with(|| MediaFolder::images(files))
                        .store(bytes, extension)
                        .map_err(|error| error.to_string())?;
                    if live {
                        ready.writes.files.0.push(files.images().join(&name));
                    }
                    (name, *extension, bytes.as_slice())
                }
                SendImage::Stored(name) => {
                    let path = files.images().join(name);
                    let extension = attachments::image_extension(&path).unwrap_or("png");
                    let bytes = if matches!(self.mode, MediaMode::Send { image: true, .. }) {
                        buffer = attachments::read_bounded(&path, attachments::MAX_IMAGE_BYTES)
                            .map_err(|error| format!("Could not read the queued image {name}: {error}"))?;
                        buffer.as_slice()
                    } else {
                        &[]
                    };
                    (name.clone(), extension, bytes)
                }
            };
            check(cancel)?;
            match self.mode {
                MediaMode::Store => {}
                MediaMode::Send { image: true, .. } => ready.images.push(UserImage {
                    file_name: name.clone(),
                    data_uri: attachments::data_uri(attachments::image_mime(extension), bytes),
                    detail: "auto".into(),
                }),
                MediaMode::Send { image: false, .. } => ready
                    .image_fallback
                    .push(attachments::quote_path(&published.images().join(&name))),
            }
            ready.image_names.push(name);
        }
        let mut audio_folder = None;
        for source in self.clips {
            check(cancel)?;
            if matches!(self.mode, MediaMode::Send { audio: true, .. }) {
                let folder = audio_folder.get_or_insert_with(|| MediaFolder::audio(files));
                let clip = attachments::prepare_audio_on_worker(folder, source, cancel)?;
                if live {
                    ready.writes.files.0.push(files.audio().join(&clip.file_name));
                }
                ready.audio_names.push(clip.file_name.clone());
                ready.audio.push(clip);
            } else {
                ready.audio_fallback.push(attachments::quote_path(&source.path));
            }
        }
        check(cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::paths::Paths;

    #[test]
    fn staged_image_fallback_uses_the_published_name_and_never_the_private_folder() {
        let session = crate::test_support::TempSession::new();
        let root = &session.files.dir;
        let store = SessionStore::new(Paths::rooted(root));
        let mut meta = store.new_interactive_meta("");
        let cwd = root.join("conversations").join(&meta.id);
        meta.cwd = cwd.to_string_lossy().into_owned();
        let files = store.files(&meta.id).unwrap();
        let images = [SendImage::Pending {
            bytes: Arc::new(vec![1, 2, 3]),
            extension: "png",
        }];
        let batch = MediaBatch {
            clips: &[],
            images: &images,
            mode: MediaMode::Send {
                image: false,
                audio: false,
            },
        };
        let mut ready = batch
            .prepare(&store, &meta.id, Some(&meta), &CancelToken::new())
            .unwrap();
        let path = files.images().join(&ready.image_names[0]);
        assert_eq!(ready.direct_text(String::new()), attachments::quote_path(&path));
        assert!(!files.dir.exists());
        assert!(cwd.is_dir());
        assert!(ready.publish().unwrap());
        ready.commit();
        drop(ready);
        assert_eq!(std::fs::read(path).unwrap(), [1, 2, 3]);
        assert!(cwd.is_dir());
    }

    #[test]
    fn a_preflight_failure_rolls_back_only_new_media_not_an_outbox_image() {
        let session = crate::test_support::TempSession::new();
        let store = SessionStore::new(Paths::rooted(&session.files.dir));
        let meta = store.create("C:\\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        let stored = MediaFolder::images(&files).store(b"outbox", "png").unwrap();
        let images = [
            SendImage::Stored(stored.clone()),
            SendImage::Pending {
                bytes: Arc::new(vec![7]),
                extension: "png",
            },
        ];
        for accepted in [false, true] {
            let mut ready = MediaBatch {
                clips: &[],
                images: &images,
                mode: MediaMode::Send {
                    image: true,
                    audio: false,
                },
            }
            .prepare(&store, &meta.id, None, &CancelToken::new())
            .unwrap();
            let fresh = files.images().join(&ready.image_names[1]);
            let mut media = ready.take_media();
            ready.commit();
            drop(ready);
            assert!(fresh.exists());
            if accepted {
                media.commit();
            }
            drop(media);
            assert_eq!(fresh.exists(), accepted);
            assert_eq!(std::fs::read(files.images().join(&stored)).unwrap(), b"outbox");
        }
    }

    #[test]
    fn an_unavailable_project_is_never_recreated_as_an_empty_folder() {
        let session = crate::test_support::TempSession::new();
        let missing = session.files.dir.join("missing");
        assert!(working_folder(&missing, false).is_err());
        assert!(!missing.exists());
        working_folder(&missing, true).unwrap();
        assert!(missing.is_dir());
        let file = missing.join("file");
        std::fs::write(&file, b"keep").unwrap();
        assert!(working_folder(&file, true).is_err());
        assert_eq!(std::fs::read(file).unwrap(), b"keep");
    }
}
