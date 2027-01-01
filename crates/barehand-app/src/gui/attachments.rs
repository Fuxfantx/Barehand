//! Composer attachments and the picture cache used by the conversation log.

pub(super) use crate::{file_size_text, read_bounded};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, OnceLock};

use super::background::Worker;
use super::reply_images::ReplyImage;
use barehand_platform::clipboard::{self, ClipboardImage, Media};
use egui::{Color32, ColorImage, Context, TextureHandle, TextureId, TextureOptions, Vec2};

pub const MAX_IMAGES: usize = 8;
pub const MAX_AUDIOS: usize = 8;
pub const MAX_IMAGE_BYTES: usize = 4_000_000;
pub const MAX_AUDIO_BYTES: usize = barehand_platform::audio::MAX_BYTES;
pub const MAX_TEXT_BYTES: usize = 200_000;
pub(super) const PREVIEW_PIXELS: u32 = 384;

/// A file chosen from the composer, waiting to be sent.
pub struct PendingAttachment {
    pub id: u64,
    pub kind: PendingKind,
}

pub enum PendingKind {
    Image(PendingImage),
    /// An outbox image keeps its place while the draft reader prepares the texture.
    ReturnedImage {
        name: String,
        stored: String,
        missing: bool,
    },
    Audio(PendingAudio),
    File(PendingFile),
}

pub struct PendingImage {
    pub name: String,
    pub returned_file: Option<String>,
    // The composer stays editable while the send worker or the viewer reads this buffer.
    pub bytes: Arc<Vec<u8>>,
    pub extension: &'static str,
    pub texture: TextureHandle,
}

#[derive(Debug)]
pub struct PendingFile {
    pub name: String,
    pub size: u64,
    pub content: PendingFileContent,
}

#[derive(Clone, Debug)]
pub struct PendingAudio {
    pub name: String,
    pub size: u64,
    pub extension: String,
    pub format: String,
    pub mime: String,
    pub path: PathBuf,
}

#[derive(Default)]
pub(super) struct Playback {
    clip: Option<Clip>,
    first_click: Option<(u64, bool)>,
}

struct Clip {
    id: u64,
    playing: bool,
    command: mpsc::Sender<bool>,
    job: Worker<Result<(), String>>,
}

impl Playback {
    pub fn playing(&self, id: u64) -> bool {
        self.clip.as_ref().is_some_and(|clip| clip.id == id && clip.playing)
    }

    pub fn click(&mut self, ctx: &Context, id: u64, path: &Path, double: bool) -> Result<(), String> {
        // egui has already delivered the first release. A double click uses the state
        // *before* that release, not the transient pause/resume it produced.
        if double
            && let Some((first, was_playing)) = self.first_click.take()
            && first == id
        {
            self.clip = None;
            if was_playing {
                return Ok(());
            }
        } else {
            self.first_click = Some((id, self.playing(id)));
            if let Some(clip) = &mut self.clip
                && clip.id == id
                && clip.command.send(!clip.playing).is_ok()
            {
                clip.playing = !clip.playing;
                return Ok(());
            }
            self.clip = None;
        }
        let path = path.to_owned();
        let (command, commands) = mpsc::channel();
        let job = Worker::read(ctx, "barehand-play", move |cancel| {
            barehand_platform::audio::play(&path, commands, cancel)
        })
        .map_err(|e| e.to_string())?;
        self.clip = Some(Clip {
            id,
            playing: true,
            command,
            job,
        });
        Ok(())
    }

    pub fn poll(&mut self, attachments: &[PendingAttachment]) -> Option<String> {
        let clip = self.clip.as_ref()?;
        if !attachments.iter().any(|item| item.id == clip.id) {
            *self = Self::default();
            return None;
        }
        let error = match clip.job.try_recv() {
            Ok(result) => result.err(),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Some("Audio player stopped".into()),
        };
        self.clip = None;
        error
    }
}

#[derive(Debug)]
pub enum PendingFileContent {
    // The snapshot is sent even if the original moves. Only preview needs its path.
    Text(String, Option<PathBuf>),
    Path(PathBuf),
}

impl PendingFile {
    pub fn append_to(&self, out: &mut String) {
        match &self.content {
            PendingFileContent::Path(path) => append_path(out, path),
            PendingFileContent::Text(text, _) => append_file_block(out, &self.name, text),
        }
    }

    pub fn stored(&self) -> crate::drafts::StoredFile {
        let name = self.name.clone();
        let size = self.size;
        match &self.content {
            PendingFileContent::Text(content, path) => crate::drafts::StoredFile::Text {
                name,
                size,
                content: content.clone(),
                path: path.clone(),
            },
            PendingFileContent::Path(path) => crate::drafts::StoredFile::Path {
                name,
                size,
                path: path.to_string_lossy().into_owned(),
            },
        }
    }
}

impl PendingAudio {
    pub fn stored(&self) -> crate::drafts::StoredFile {
        crate::drafts::StoredFile::Audio {
            name: self.name.clone(),
            size: self.size,
            extension: self.extension.clone(),
            format: self.format.clone(),
            mime: self.mime.clone(),
            path: self.path.to_string_lossy().into_owned(),
        }
    }
}

impl PendingAttachment {
    pub fn display_name(&self) -> &str {
        match &self.kind {
            PendingKind::Image(image) => &image.name,
            PendingKind::ReturnedImage { name, .. } => name,
            PendingKind::Audio(audio) => &audio.name,
            PendingKind::File(file) => &file.name,
        }
    }

    pub(super) fn original_path(&self) -> Option<&Path> {
        match &self.kind {
            PendingKind::Audio(audio) => Some(&audio.path),
            PendingKind::File(PendingFile {
                content: PendingFileContent::Path(path) | PendingFileContent::Text(_, Some(path)),
                ..
            }) => Some(path),
            _ => None,
        }
    }
}

pub(super) enum Import {
    Path(PathBuf),
    Image(Media<ClipboardImage>),
    Pixels(Arc<ColorImage>),
    Wave { dir: PathBuf, bytes: Media<Vec<u8>> },
}

impl Import {
    fn resident_bytes(&self) -> usize {
        match self {
            Self::Image(Media::Captured(ClipboardImage::Png(bytes) | ClipboardImage::Dib(bytes))) => bytes.len(),
            Self::Image(Media::Deferred(_)) => 0,
            Self::Wave { dir, bytes } => {
                dir.as_os_str().len()
                    + match bytes {
                        Media::Captured(data) => data.len(),
                        Media::Deferred(_) => 0,
                    }
            }
            Self::Pixels(image) => image.pixels.len() * 4,
            Self::Path(path) => path.as_os_str().len(),
        }
    }

    fn prepare(self, ctx: &Context, id: u64) -> Result<PendingAttachment, String> {
        let ready = |kind| PendingAttachment { id, kind };
        match self {
            Self::Path(path) => {
                let result = if is_image_path(&path) {
                    read_image_attachment(ctx, id, &path)
                } else if is_audio_path(&path) {
                    read_audio_attachment(&path).map(|audio| ready(PendingKind::Audio(audio)))
                } else {
                    read_file_attachment(&path).map(|file| ready(PendingKind::File(file)))
                };
                result.map_err(|error| format!("{}: {error}", file_name(&path)))
            }
            Self::Image(media) => match media.image()? {
                ClipboardImage::Png(bytes) => {
                    let decoded = decode_image(&bytes)?;
                    pasted_image(ctx, id, decoded, Some(bytes))
                }
                ClipboardImage::Dib(bytes) => {
                    let rgba = clipboard::dib_to_rgba_with_limits(&bytes, MAX_DECODE_EDGE, MAX_DECODE_PIXELS)
                        .ok_or("Invalid or oversized clipboard bitmap")?;
                    drop(bytes);
                    pasted_image(ctx, id, image::DynamicImage::ImageRgba8(rgba), None)
                }
            },
            Self::Pixels(image) => image_attachment_from_color_image(ctx, id, &image),
            Self::Wave { dir, bytes } => {
                use std::io::Write;
                let bytes = bytes.wave()?;
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let path = dir.join(format!("pasted-audio-{}-{id}.wav", std::process::id()));
                let mut file = std::fs::File::create_new(&path).map_err(|e| e.to_string())?;
                let result = file.write_all(&bytes).map_err(|e| e.to_string());
                drop(file);
                let audio = result.and_then(|()| read_audio_attachment(&path));
                if audio.is_err() {
                    let _ = std::fs::remove_file(&path);
                }
                audio.map(|audio| ready(PendingKind::Audio(audio)))
            }
        }
    }
}

struct Batch {
    draft: String,
    bytes: usize,
    items: Vec<(u64, Import)>,
}

#[derive(Default)]
pub(super) struct Prepared {
    attachments: Vec<PendingAttachment>,
    errors: Vec<String>,
}

impl Prepared {
    pub fn append_to(self, target: &mut Vec<PendingAttachment>) -> Vec<String> {
        for item in self.attachments {
            if item
                .original_path()
                .is_none_or(|path| !target.iter().any(|old| old.original_path() == Some(path)))
            {
                target.push(item);
            }
        }
        self.errors
    }
}

/// Coalesce native drops from one frame. At most one reader/decoder runs per window, and a
/// result always goes back to the draft that requested it, never the currently focused field.
#[derive(Default)]
pub(super) struct Imports {
    queued: VecDeque<Batch>,
    queued_bytes: usize,
    active: Option<(String, Worker<Prepared>)>,
}

impl Imports {
    /// A successful first send gives the previously anonymous composer a session id.
    /// Imports that began during media preparation follow the editor into that session.
    pub fn adopt_draft(&mut self, from: &str, session: &str) {
        if let Some((key, _)) = &mut self.active
            && key == from
        {
            session.clone_into(key);
        }
        for batch in &mut self.queued {
            if batch.draft == from {
                session.clone_into(&mut batch.draft);
            }
        }
    }

    pub fn pending(&self, key: &str) -> bool {
        self.active.as_ref().is_some_and(|(draft, _)| draft == key)
            || self.queued.iter().any(|batch| batch.draft == key)
    }

    pub fn remaining_items(&self, draft: &str) -> usize {
        const MAX_ITEMS: usize = 256;
        let queued = self
            .queued
            .iter()
            .filter(|batch| batch.draft == draft)
            .map(|batch| batch.items.len())
            .sum();
        MAX_ITEMS.saturating_sub(queued)
    }

    /// Admit one user action atomically, even when it joins an existing draft batch.
    pub fn push(
        &mut self,
        draft: &str,
        first_id: u64,
        sources: impl IntoIterator<Item = Import, IntoIter: ExactSizeIterator>,
    ) -> bool {
        let sources = sources.into_iter();
        let count = sources.len();
        if count == 0 || count > self.remaining_items(draft) {
            return false;
        }
        if self.queued.back().is_none_or(|batch| batch.draft != draft) {
            self.queued.push_back(Batch {
                draft: draft.to_owned(),
                bytes: 0,
                items: Vec::with_capacity(count),
            });
        }
        let batch = self.queued.back_mut().expect("batch just created");
        let before = batch.items.len();
        let mut bytes = 0usize;
        for (index, source) in sources.enumerate() {
            bytes = bytes.saturating_add(source.resident_bytes());
            if self.queued_bytes.saturating_add(bytes) > 128 * 1024 * 1024 {
                batch.items.truncate(before);
                if before == 0 {
                    self.queued.pop_back();
                }
                return false;
            }
            batch.items.push((first_id.wrapping_add(index as u64), source));
        }
        batch.bytes += bytes;
        self.queued_bytes += bytes;
        true
    }

    pub fn next_draft(&self) -> Option<&str> {
        if self.active.is_some() {
            return None;
        }
        self.queued.front().map(|batch| batch.draft.as_str())
    }

    pub fn start(&mut self, ctx: &Context, existing: &[PendingAttachment]) -> std::io::Result<()> {
        debug_assert!(self.active.is_none());
        let Some(batch) = self.queued.pop_front() else {
            return Ok(());
        };
        self.queued_bytes -= batch.bytes;
        let mut images = existing
            .iter()
            .filter(|a| matches!(a.kind, PendingKind::Image(_) | PendingKind::ReturnedImage { .. }))
            .count();
        let mut audio = existing
            .iter()
            .filter(|a| matches!(a.kind, PendingKind::Audio(_)))
            .count();
        let textures = ctx.clone();
        let job = Worker::spawn(ctx, "barehand-attachments", move |cancel, sender| {
            let mut prepared = Prepared::default();
            for (id, source) in batch.items {
                if cancel.is_cancelled() {
                    return;
                }
                let image_input = match &source {
                    Import::Image(_) | Import::Pixels(_) => true,
                    Import::Path(path) => is_image_path(path),
                    Import::Wave { .. } => false,
                };
                if image_input && images >= MAX_IMAGES {
                    prepared.errors.push("Eight images at most".into());
                    continue;
                }
                if audio >= MAX_AUDIOS
                    && (matches!(&source, Import::Wave { .. })
                        || matches!(&source, Import::Path(path) if is_audio_path(path)))
                {
                    prepared.errors.push("Eight audio clips at most".into());
                    continue;
                }
                match source.prepare(&textures, id) {
                    Ok(item) => {
                        images += usize::from(matches!(item.kind, PendingKind::Image(_)));
                        audio += usize::from(matches!(item.kind, PendingKind::Audio(_)));
                        prepared.attachments.push(item);
                    }
                    Err(error) => prepared.errors.push(error),
                }
            }
            let _ = sender.send(prepared);
        })?;
        self.active = Some((batch.draft, job));
        Ok(())
    }

    pub fn poll(&mut self) -> Option<(String, Prepared)> {
        let (_, job) = self.active.as_ref()?;
        let result = match job.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Prepared {
                errors: vec!["Attachment reader stopped".into()],
                ..Default::default()
            },
        };
        let (key, _) = self.active.take()?;
        Some((key, result))
    }
}

// Fixed-size caches bound both GPU textures and failed-path bookkeeping. Never evict a
// texture used in this frame: egui paint commands only retain its ID, not its handle.
const IMAGE_CACHE_ENTRIES: usize = 32; // <= 18 MiB RGBA previews
const FILE_CACHE_ENTRIES: usize = 48; // <= 11 MiB RGBA previews
const WORK_QUEUE: usize = 8;
pub(super) use crate::media::{MAX_DECODE_BYTES, decode_image, preview_pixels};
use crate::media::{MAX_DECODE_EDGE, MAX_DECODE_PIXELS};

type Task = Box<dyn FnOnce() + Send>;
static IMAGE_WORKER: OnceLock<Option<SyncSender<Task>>> = OnceLock::new();
static SHELL_WORKER: OnceLock<Option<SyncSender<Task>>> = OnceLock::new();

fn submit(worker: &OnceLock<Option<SyncSender<Task>>>, name: &str, task: Task) -> Result<(), mpsc::TrySendError<Task>> {
    let Some(sender) = worker
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel::<Task>(WORK_QUEUE);
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    for task in receiver {
                        // A bad provider/request must not permanently kill the shared worker.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                    }
                })
                .ok()
                .map(|_| sender)
        })
        .as_ref()
    else {
        return Err(mpsc::TrySendError::Disconnected(task));
    };
    sender.try_send(task)
}

/// Dropping a request cancels queued work before it touches disk/decodes. An already
/// running native provider cannot be interrupted, but only one can run at a time.
pub(super) struct ImageRequest<T> {
    receiver: Receiver<Result<T, String>>,
    _alive: Arc<()>,
}

fn request<T: Send + 'static>(
    worker: &OnceLock<Option<SyncSender<Task>>>,
    name: &str,
    ctx: &Context,
    load: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Option<ImageRequest<T>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let alive = Arc::new(());
    let weak = Arc::downgrade(&alive);
    let repaint = ctx.clone();
    let submitted = submit(
        worker,
        name,
        Box::new(move || {
            if weak.strong_count() == 0 {
                return;
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(load))
                .unwrap_or_else(|_| Err("Image worker failed".into()));
            if sender.send(result).is_ok() {
                repaint.request_repaint();
            }
        }),
    );
    match submitted {
        // Only backpressure is transient. A stopped worker must surface as a disconnected
        // request instead of keeping the overlay in a 50 ms retry loop forever.
        Err(mpsc::TrySendError::Full(_)) => return None,
        Err(mpsc::TrySendError::Disconnected(_)) => ctx.request_repaint(),
        Ok(()) => {}
    }
    Some(ImageRequest {
        receiver,
        _alive: alive,
    })
}

impl<T> ImageRequest<T> {
    pub(super) fn poll(&self) -> Option<Result<T, String>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("Image worker stopped".into())),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ImageSource {
    Path(PathBuf),
    Bytes(Arc<Vec<u8>>),
    Reply(ReplyImage),
}

pub(super) struct LoadedImage {
    pub(super) preview: ColorImage,
    pub(super) bytes: Arc<Vec<u8>>,
    pub(super) thumbnail_only: bool,
    /// The original picture's pixel dimensions, before the preview was downscaled to the texture
    /// limit, so the viewer can report a zoom against real pixels.
    pub(super) original: [u32; 2],
}

pub(super) fn load_image(ctx: &Context, source: ImageSource, max: u32) -> Option<ImageRequest<LoadedImage>> {
    request(&IMAGE_WORKER, "barehand-image", ctx, move || {
        let bytes = match source {
            ImageSource::Reply(reply) => return reply.open(max),
            ImageSource::Path(path) => Arc::new(read_bounded(&path, MAX_DECODE_BYTES)?),
            ImageSource::Bytes(bytes) => bytes,
        };
        let decoded = decode_image(&bytes)?;
        Ok(LoadedImage::new(bytes, decoded, max, false))
    })
}

impl LoadedImage {
    pub(super) fn new(bytes: Arc<Vec<u8>>, decoded: image::DynamicImage, max: u32, thumbnail_only: bool) -> Self {
        let original = [decoded.width(), decoded.height()];
        Self {
            preview: preview_color_image(&decoded, max),
            bytes,
            original,
            thumbnail_only,
        }
    }
}

#[derive(Default)]
struct PreviewCache {
    entries: HashMap<PathBuf, PreviewEntry>,
    blocked_frame: Option<u64>,
}
struct PreviewEntry {
    frame: u64,
    state: PreviewState,
}
enum PreviewState {
    Loading(ImageRequest<ColorImage>),
    Ready(TextureHandle, Vec2),
    Failed,
}

enum Preview<'a> {
    Attachment {
        visible: bool,
    },
    Shell,
    Reply {
        source: &'a Path,
        cwd: &'a Path,
        visible: bool,
    },
}

impl PreviewCache {
    /// Whether any visible or recently requested preview still needs its worker result. A timeline
    /// jump stays on its target while this is true, because the arriving image can move the row.
    fn has_pending(&self, frame: u64) -> bool {
        self.entries
            .values()
            .any(|entry| frame.saturating_sub(entry.frame) <= 1 && matches!(entry.state, PreviewState::Loading(_)))
    }

    fn preview(&mut self, ctx: &Context, path: &Path, source: Preview<'_>) -> Option<(TextureId, Vec2)> {
        let frame = ctx.cumulative_frame_nr();
        let visible = !matches!(
            source,
            Preview::Reply { visible: false, .. } | Preview::Attachment { visible: false }
        );
        let entry = if let Some(entry) = self.entries.get_mut(path) {
            entry
        } else {
            let shell = matches!(source, Preview::Shell);
            let capacity = if shell { FILE_CACHE_ENTRIES } else { IMAGE_CACHE_ENTRIES };
            if !visible || self.blocked_frame == Some(frame) {
                return None;
            }
            let oldest = if self.entries.len() >= capacity {
                let oldest = self
                    .entries
                    .iter()
                    .filter(|(_, entry)| entry.frame != frame)
                    .min_by_key(|(_, entry)| entry.frame)
                    .map(|(path, _)| path.clone());
                if oldest.is_none() {
                    self.blocked_frame = Some(frame);
                    return None;
                }
                oldest
            } else {
                None
            };
            let max = ctx
                .input(|input| input.max_texture_side)
                .clamp(1, PREVIEW_PIXELS as usize) as u32;
            let pending = if let Preview::Reply { source, cwd, .. } = source {
                let reply = ReplyImage::new(path.to_owned(), source.to_owned(), cwd);
                request(&IMAGE_WORKER, "barehand-image", ctx, move || reply.preview(max))
            } else if shell {
                let worker_path = path.to_path_buf();
                request(&SHELL_WORKER, "barehand-file-thumbnail", ctx, move || {
                    let side = 320.min(max);
                    let thumbnail = barehand_platform::thumbnail::thumbnail(&worker_path, side, side)?;
                    // Validate native provider output before passing it to egui.
                    if thumbnail.width == 0
                        || thumbnail.height == 0
                        || thumbnail.width > side as usize
                        || thumbnail.height > side as usize
                        || thumbnail
                            .width
                            .checked_mul(thumbnail.height)
                            .and_then(|n| n.checked_mul(4))
                            != Some(thumbnail.pixels.len())
                    {
                        return Err("Invalid Shell thumbnail dimensions".into());
                    }
                    Ok(ColorImage::from_rgba_premultiplied(
                        [thumbnail.width, thumbnail.height],
                        &thumbnail.pixels,
                    ))
                })
            } else {
                let worker_path = path.to_path_buf();
                request(&IMAGE_WORKER, "barehand-image", ctx, move || {
                    let bytes = read_bounded(&worker_path, MAX_DECODE_BYTES)?;
                    Ok(preview_color_image(&decode_image(&bytes)?, max))
                })
            };
            let Some(pending) = pending else {
                self.blocked_frame = Some(frame);
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return None;
            };
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
            self.entries.entry(path.to_path_buf()).or_insert(PreviewEntry {
                frame,
                state: PreviewState::Loading(pending),
            })
        };
        if visible {
            entry.frame = frame;
        }
        if let PreviewState::Loading(request) = &entry.state
            && let Some(result) = request.poll()
        {
            entry.state = match result {
                Ok(image) => {
                    let size = Vec2::new(image.size[0] as f32, image.size[1] as f32);
                    let texture = ctx.load_texture("attachment-preview", image, TextureOptions::LINEAR);
                    PreviewState::Ready(texture, size)
                }
                Err(_) => PreviewState::Failed,
            };
        }
        match &entry.state {
            PreviewState::Ready(texture, size) => Some((texture.id(), *size)),
            _ => None,
        }
    }
}

/// Bounded, asynchronous previews of session images. No file IO or decode on the UI thread.
#[derive(Default)]
pub struct AttachmentImages {
    cache: PreviewCache,
    pub(super) defer_reply_reads: bool,
}
impl AttachmentImages {
    pub fn texture(&mut self, ctx: &Context, path: &Path) -> Option<(TextureId, Vec2)> {
        self.attachment(ctx, path, true)
    }

    pub(super) fn attachment(&mut self, ctx: &Context, path: &Path, visible: bool) -> Option<(TextureId, Vec2)> {
        self.cache.preview(ctx, path, Preview::Attachment { visible })
    }

    pub(super) fn reply_texture(
        &mut self,
        ctx: &Context,
        thumbnail: &Path,
        source: &Path,
        cwd: &Path,
        visible: bool,
    ) -> Option<(TextureId, Vec2)> {
        if self.defer_reply_reads && !self.cache.entries.contains_key(thumbnail) {
            return None;
        }
        self.cache
            .preview(ctx, thumbnail, Preview::Reply { source, cwd, visible })
    }

    /// A virtualized row can leave an unpolled result in the cache indefinitely.
    /// Only images drawn this frame or last can shift a pending scroll target.
    pub fn has_pending(&self, ctx: &Context) -> bool {
        self.cache.has_pending(ctx.cumulative_frame_nr())
    }

    /// Drop previews when the conversation surface changes. Cached textures can be large and are
    /// only an optimization; returning to a conversation reloads them on its worker.
    pub(super) fn clear(&mut self) {
        self.cache.entries.clear();
        self.cache.blocked_frame = None;
    }
}

/// Bumped whenever a non-image file is read for an attachment. The Shell thumbnail cache is keyed
/// by path alone, so re-attaching a replaced document must not keep the previous file's preview.
static FILE_IMPORT_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Bounded Windows Shell thumbnails, served by one process-shared worker (not one thread/path).
#[derive(Default)]
pub struct FileThumbnails {
    cache: RefCell<PreviewCache>,
    /// The import generation the cached thumbnails belong to.
    generation: Cell<u64>,
    /// Thumbnails dropped by a re-import; the frame that may still be painting them keeps its
    /// handles alive until the next frame's lookup.
    retired: RefCell<Vec<PreviewEntry>>,
    retired_frame: Cell<u64>,
}
impl FileThumbnails {
    pub fn preview(&self, ctx: &Context, path: &Path) -> Option<(TextureId, Vec2)> {
        let frame = ctx.cumulative_frame_nr();
        if self.retired_frame.get() != frame {
            self.retired.borrow_mut().clear();
            self.retired_frame.set(frame);
        }
        let generation = FILE_IMPORT_GENERATION.load(Ordering::Relaxed);
        if self.generation.get() != generation {
            self.generation.set(generation);
            // Two imports can land during the same frame. Keep both sets of painted handles
            // until the next frame, but discard pending reads for the old files immediately.
            self.retired.borrow_mut().extend(
                self.cache
                    .borrow_mut()
                    .entries
                    .drain()
                    .filter_map(|(_, entry)| matches!(entry.state, PreviewState::Ready(..)).then_some(entry)),
            );
        }
        self.cache.borrow_mut().preview(ctx, path, Preview::Shell)
    }
}

/// Read a local image that gets a preview texture and validation before it is queued.
pub fn read_image_attachment(ctx: &Context, id: u64, path: &Path) -> Result<PendingAttachment, String> {
    let bytes = read_bounded(path, MAX_IMAGE_BYTES)?;
    let decoded = decode_image(&bytes)?;
    let preview = preview_color_image(&decoded, 256);
    let texture = ctx.load_texture(format!("attachment-image-{id}"), preview, TextureOptions::LINEAR);
    Ok(PendingAttachment {
        id,
        kind: PendingKind::Image(PendingImage {
            name: file_name(path),
            returned_file: None,
            bytes: Arc::new(bytes),
            extension: image_extension(path).unwrap_or("png"),
            texture,
        }),
    })
}

/// Turn an image pasted from the clipboard into a PNG attachment.
pub fn image_attachment_from_color_image(
    ctx: &Context,
    id: u64,
    image: &ColorImage,
) -> Result<PendingAttachment, String> {
    if image.size[0] == 0
        || image.size[1] == 0
        || image.size[0] > MAX_DECODE_EDGE as usize
        || image.size[1] > MAX_DECODE_EDGE as usize
        || image.size[0].checked_mul(image.size[1]) != Some(image.pixels.len())
        || image.pixels.len() as u64 > MAX_DECODE_PIXELS
    {
        return Err("Image dimensions exceed the limit".into());
    }
    pasted_image(
        ctx,
        id,
        image::DynamicImage::ImageRgba8(rgba_image_from_color_image(image)),
        None,
    )
}

fn pasted_image(
    ctx: &Context,
    id: u64,
    image: image::DynamicImage,
    original: Option<Vec<u8>>,
) -> Result<PendingAttachment, String> {
    if image.width() > MAX_DECODE_EDGE
        || image.height() > MAX_DECODE_EDGE
        || u64::from(image.width()) * u64::from(image.height()) > MAX_DECODE_PIXELS
    {
        return Err("Image dimensions exceed the limit".into());
    }
    let bytes = match original {
        Some(bytes) if bytes.len() <= MAX_IMAGE_BYTES => bytes,
        _ => {
            let mut cursor = LimitedPng(Cursor::new(Vec::new()));
            image.write_to(&mut cursor, image::ImageFormat::Png).map_err(|_| {
                format!(
                    "Could not encode image within {}",
                    file_size_text(MAX_IMAGE_BYTES as u64)
                )
            })?;
            cursor.0.into_inner()
        }
    };
    let preview = preview_color_image(&image, 256);
    let texture = ctx.load_texture(format!("attachment-image-{id}"), preview, TextureOptions::LINEAR);
    Ok(PendingAttachment {
        id,
        kind: PendingKind::Image(PendingImage {
            name: "Pasted image.png".into(),
            returned_file: None,
            bytes: Arc::new(bytes),
            extension: "png",
            texture,
        }),
    })
}

/// Read a non-image file. Text files become fenced contents; other files become local paths.
pub fn read_file_attachment(path: &Path) -> Result<PendingFile, String> {
    let name = file_name(path);
    if is_text_path(path) {
        let bytes = read_bounded(path, MAX_TEXT_BYTES)?;
        let size = bytes.len() as u64;
        if bytes.contains(&0) {
            return Err("Not a text file".to_owned());
        }
        let mut text = String::from_utf8(bytes).map_err(|_| "Not a text file".to_owned())?;
        if text.starts_with('\u{feff}') {
            text.drain(..'\u{feff}'.len_utf8());
        }
        return Ok(PendingFile {
            name,
            size,
            content: PendingFileContent::Text(text, Some(path.to_owned())),
        });
    }
    let metadata = std::fs::metadata(path).map_err(|_| "Could not read this file".to_owned())?;
    if !metadata.is_file() {
        return Err("That is not a file".to_owned());
    }
    // A re-attached file can be a different document at the same path; the Shell thumbnail
    // cache must reload it instead of showing the previous file's preview.
    FILE_IMPORT_GENERATION.fetch_add(1, Ordering::Relaxed);
    Ok(PendingFile {
        name,
        size: metadata.len(),
        content: PendingFileContent::Path(path.to_path_buf()),
    })
}

/// Read an audio file's metadata. Its bytes are read when the message is sent, so switching the
/// model to a non-full one turns it into an ordinary file without extra work.
pub fn read_audio_attachment(path: &Path) -> Result<PendingAudio, String> {
    let metadata = std::fs::metadata(path).map_err(|_| "Could not read this audio file".to_owned())?;
    if !metadata.is_file() {
        return Err("That is not a file".to_owned());
    }
    let extension = audio_extension(path).ok_or_else(|| "Unsupported audio format".to_owned())?;
    let size = metadata.len();
    if size > MAX_AUDIO_BYTES as u64 {
        return Err(format!(
            "Too large \u{b7} limit {}",
            file_size_text(MAX_AUDIO_BYTES as u64)
        ));
    }
    Ok(PendingAudio {
        name: file_name(path),
        size,
        mime: audio_mime(extension).into(),
        extension: extension.into(),
        format: extension.into(),
        path: path.to_path_buf(),
    })
}

pub fn prepare_audio_on_worker(
    folder: &mut barehand_core::session::MediaFolder,
    source: &PendingAudio,
    cancel: &barehand_core::CancelToken,
) -> Result<barehand_agent::UserAudio, String> {
    let bytes = read_bounded(&source.path, MAX_AUDIO_BYTES)?;
    if cancel.is_cancelled() {
        return Err("Audio preparation was cancelled".to_owned());
    }
    let file_name = folder
        .store(&bytes, &source.extension)
        .map_err(|error| error.to_string())?;
    Ok(barehand_agent::UserAudio {
        file_name,
        name: source.name.clone(),
        data_uri: data_uri(&source.mime, &bytes),
        format: source.format.clone(),
        path: Some(source.path.to_string_lossy().into_owned()),
    })
}

pub fn is_audio_path(path: &Path) -> bool {
    audio_extension(path).is_some()
}

/// The lower-case extension of an audio format the native path accepts.
pub fn audio_extension(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?;
    [
        "wav", "mp3", "m4a", "webm", "ogg", "pcm", "aac", "flac", "wma", "opus", "oga",
    ]
    .into_iter()
    .find(|known| extension.eq_ignore_ascii_case(known))
}

pub fn audio_mime(extension: &str) -> &'static str {
    match extension {
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "webm" => "audio/webm",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "wma" => "audio/x-ms-wma",
        "pcm" => "audio/pcm",
        _ => "audio/wav",
    }
}

fn is_image_path(path: &Path) -> bool {
    image_extension(path).is_some()
}

/// The lower-case extension of an image type the model accepts.
pub fn image_extension(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?;
    ["png", "jpg", "jpeg", "gif", "webp"]
        .into_iter()
        .find(|known| extension.eq_ignore_ascii_case(known))
}

pub fn image_mime(extension: &str) -> &'static str {
    match extension {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "image/png",
    }
}

fn is_text_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if ["makefile", "dockerfile", "license", "readme", "gemfile", "procfile"]
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
    {
        return true;
    }
    const TEXT_EXTENSIONS: &[&str] = &[
        "txt",
        "md",
        "markdown",
        "rst",
        "log",
        "csv",
        "tsv",
        "json",
        "jsonl",
        "yaml",
        "yml",
        "toml",
        "ini",
        "cfg",
        "conf",
        "env",
        "xml",
        "html",
        "htm",
        "css",
        "scss",
        "less",
        "js",
        "mjs",
        "cjs",
        "jsx",
        "ts",
        "tsx",
        "py",
        "rb",
        "go",
        "rs",
        "java",
        "kt",
        "kts",
        "swift",
        "c",
        "h",
        "cc",
        "cpp",
        "hpp",
        "cs",
        "m",
        "mm",
        "php",
        "pl",
        "lua",
        "r",
        "sql",
        "sh",
        "bash",
        "zsh",
        "fish",
        "ps1",
        "bat",
        "vue",
        "svelte",
        "tex",
        "bib",
        "diff",
        "patch",
        "proto",
        "graphql",
        "gradle",
        "make",
        "mk",
        "cmake",
        "dockerfile",
        "gitignore",
        "lock",
    ];
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            TEXT_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// The model sees local paths separated from prose exactly like FreeHand: quoted only when needed.
pub fn quote_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if crate::sent_files::needs_quotes(&text) {
        serde_json::to_string(text.as_ref()).unwrap_or_else(|_| format!("\"{text}\""))
    } else {
        text.into_owned()
    }
}

pub fn append_path(out: &mut String, path: &Path) {
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&quote_path(path));
}

fn append_file_block(out: &mut String, name: &str, text: &str) {
    use std::fmt::Write;
    let fence = "`".repeat(crate::backtick_run(text).max(2) + 1);
    let language = name
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .filter(|extension| !extension.contains(['`', '\r', '\n']))
        .unwrap_or_default();
    let trimmed = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    write!(out, "{name}:\n{fence}").unwrap();
    out.extend(language.chars().map(|c| c.to_ascii_lowercase()));
    write!(out, "\n{trimmed}\n{fence}").unwrap();
}

#[cfg(test)]
pub fn file_block(name: &str, text: &str) -> String {
    let mut out = String::new();
    append_file_block(&mut out, name, text);
    out
}

// ImageEncoder requires Seek; cap writes as well as the final encoded length.
struct LimitedPng(Cursor<Vec<u8>>);
impl std::io::Write for LimitedPng {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0.position().saturating_add(bytes.len() as u64) > MAX_IMAGE_BYTES as u64 {
            return Err(std::io::Error::other("Encoded image exceeds the size limit"));
        }
        std::io::Write::write(&mut self.0, bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl std::io::Seek for LimitedPng {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        std::io::Seek::seek(&mut self.0, position)
    }
}

fn preview_color_image(image: &image::DynamicImage, max: u32) -> ColorImage {
    color_image_from_rgba(preview_pixels(image, max))
}

pub(super) fn color_image_from_rgba(image: image::RgbaImage) -> ColorImage {
    let (width, height) = image.dimensions();
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for pixel in image.pixels() {
        pixels.push(Color32::from_rgba_unmultiplied(pixel[0], pixel[1], pixel[2], pixel[3]));
    }
    ColorImage::new([width as usize, height as usize], pixels)
}

fn rgba_image_from_color_image(image: &ColorImage) -> image::RgbaImage {
    let mut rgba = Vec::with_capacity(image.pixels.len() * 4);
    for pixel in &image.pixels {
        let [r, g, b, a] = pixel.to_array();
        if a == 0 || a == 255 {
            rgba.extend_from_slice(&[r, g, b, a]);
        } else {
            let scale = 255.0 / a as f32;
            rgba.extend_from_slice(&[
                (r as f32 * scale).round().min(255.0) as u8,
                (g as f32 * scale).round().min(255.0) as u8,
                (b as f32 * scale).round().min(255.0) as u8,
                a,
            ]);
        }
    }
    image::RgbaImage::from_raw(image.size[0] as u32, image.size[1] as u32, rgba)
        .expect("a ColorImage always has one pixel per size entry")
}

pub(super) fn data_uri(mime: &str, bytes: &[u8]) -> String {
    let mut out = String::with_capacity(13 + mime.len() + bytes.len().div_ceil(3) * 4);
    out.push_str("data:");
    out.push_str(mime);
    out.push_str(";base64,");
    barehand_core::base64::encode_into(&mut out, bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([20, 120, 220, 255]),
        ))
        .write_to(&mut cursor, image::ImageFormat::Png)
        .unwrap();
        cursor.into_inner()
    }

    #[test]
    fn quoted_attachment_paths_round_trip_through_sent_pills() {
        for path in [
            r"C:\tmp\a;b.md",
            r"C:\work\$plan.txt",
            r"C:\work\Lee's.pdf",
            r"C:\工作\文件 名.md",
        ] {
            let quote = quote_path(Path::new(path));
            let (text, files) = crate::sent_files::split_message_files(&quote);
            assert!(text.is_empty());
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].path, Path::new(path));
        }
        assert_eq!(file_block("报告.文", "汉字\r\n"), "报告.文:\n```文\n汉字\n```");
    }

    #[test]
    fn changing_drafts_does_not_reset_a_queued_drops_limit() {
        let mut queue = Imports::default();
        let file = || Import::Path("a".into());
        let limit = queue.remaining_items("one");
        assert!(queue.push("one", 0, (0..limit).map(|_| file())));
        assert!(queue.push("two", 300, [file()]));
        assert!(!queue.push("one", 301, [file()]));
        assert_eq!(queue.remaining_items("two"), limit - 1);
    }

    #[test]
    fn an_over_budget_drop_never_queues_just_the_first_file() {
        let mut queue = Imports::default();
        let file = || Import::Path("a".into());
        assert!(queue.push("one", 1, [file()]));
        let left = queue.remaining_items("one");
        assert!(!queue.push("one", 2, (0..left + 1).map(|_| file())));
        assert_eq!(queue.remaining_items("one"), left);
        assert_eq!(queue.remaining_items("two"), left + 1);
        queue.queued_bytes = 128 * 1024 * 1024 - 1;
        for draft in ["one", "two"] {
            assert!(!queue.push(draft, 2, [file(), file()]));
            assert_eq!(queue.queued.len(), 1);
            assert_eq!(queue.queued[0].items.len(), 1);
            assert_eq!(queue.queued[0].bytes, 1);
        }
    }

    #[test]
    fn adopting_a_first_session_moves_both_active_and_queued_imports() {
        let ctx = Context::default();
        let mut queue = Imports::default();
        let source = || Import::Pixels(Arc::new(ColorImage::filled([1, 1], Color32::WHITE)));
        assert!(queue.push("C:/a", 1, [source()]));
        queue.start(&ctx, &[]).unwrap();
        assert!(queue.push("C:/b", 2, [source()]));
        assert!(queue.push("C:/a", 3, [source()]));
        queue.adopt_draft("C:/a", "created");
        assert!(!queue.pending("C:/a"));
        assert_eq!(queue.active.as_ref().unwrap().0, "created");
        assert_eq!(queue.queued[0].draft, "C:/b");
        assert_eq!(queue.queued[1].draft, "created");
    }

    #[test]
    fn imports_preserve_draft_order_and_reuse_the_native_png() {
        let ctx = Context::default();
        let mut queue = Imports::default();
        let png = png_bytes(12, 12);
        let address = png.as_ptr();
        assert!(queue.push(
            "first",
            6,
            [
                Import::Image(Media::Captured(ClipboardImage::Png(png))),
                Import::Image(Media::Captured(ClipboardImage::Png(vec![0; 8])))
            ]
        ));
        assert!(queue.push(
            "other",
            8,
            [Import::Pixels(Arc::new(ColorImage::filled([4, 4], Color32::WHITE)))]
        ));
        assert_eq!(queue.next_draft(), Some("first"));
        queue.start(&ctx, &[]).unwrap();
        assert!(queue.pending("first") && queue.pending("other"));
        assert_eq!(queue.next_draft(), None);
        let finish = |queue: &mut Imports| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(ready) = queue.poll() {
                    break ready;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        };
        let (draft, ready) = finish(&mut queue);
        assert_eq!(draft, "first");
        assert_eq!(ready.errors.len(), 1);
        let PendingKind::Image(image) = &ready.attachments[0].kind else {
            panic!("image expected")
        };
        assert_eq!(image.bytes.as_ptr(), address);
        assert!(!queue.pending("first"));
        assert_eq!(queue.next_draft(), Some("other"));
        queue.start(&ctx, &[]).unwrap();
        let (draft, ready) = finish(&mut queue);
        assert_eq!(draft, "other");
        assert_eq!(ready.attachments[0].id, 8);
        assert!(ready.errors.is_empty());
        assert_eq!(queue.queued_bytes, 0);
    }

    #[test]
    fn decoding_rejects_large_headers_before_allocating_output() {
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255])))
            .write_to(&mut cursor, image::ImageFormat::Gif)
            .unwrap();
        let bytes = cursor.into_inner();
        assert!(decode_image(&bytes).is_ok());
        for (width, height) in [(8193u16, 1u16), (5000, 5000)] {
            let mut bomb = bytes.clone();
            bomb[6..8].copy_from_slice(&width.to_le_bytes());
            bomb[8..10].copy_from_slice(&height.to_le_bytes());
            // Verify this really is a readable header, not just a malformed-file test.
            assert_eq!(
                image::ImageReader::new(Cursor::new(&bomb))
                    .with_guessed_format()
                    .unwrap()
                    .into_dimensions()
                    .unwrap(),
                (u32::from(width), u32::from(height))
            );
            assert!(decode_image(&bomb).is_err());
        }
        let image = decode_image(&png_bytes(40, 20)).unwrap();
        assert_eq!(preview_color_image(&image, 10).size, [10, 5]);
    }

    #[test]
    fn bounded_reads_and_png_writes_reject_excess_data() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("barehand-bounded-read-{}", std::process::id()));
        std::fs::write(&path, b"12345").unwrap();
        assert_eq!(read_bounded(&path, 5).unwrap(), b"12345");
        assert!(read_bounded(&path, 4).is_err());
        let _ = std::fs::remove_file(path);
        let mut output = LimitedPng(Cursor::new(Vec::new()));
        std::io::Seek::seek(&mut output, std::io::SeekFrom::Start(MAX_IMAGE_BYTES as u64)).unwrap();
        assert!(output.write_all(b"x").is_err());
        assert!(output.0.get_ref().is_empty());
    }

    #[test]
    fn common_audio_extensions_map_to_their_native_media_types() {
        for (name, media) in [
            ("clip.wav", "audio/wav"),
            ("clip.mp3", "audio/mpeg"),
            ("clip.m4a", "audio/mp4"),
            ("clip.webm", "audio/webm"),
            ("clip.ogg", "audio/ogg"),
            ("clip.opus", "audio/ogg"),
            ("clip.FLAC", "audio/flac"),
            ("clip.aac", "audio/aac"),
            ("clip.wma", "audio/x-ms-wma"),
            ("clip.pcm", "audio/pcm"),
        ] {
            let path = Path::new(name);
            let extension = audio_extension(path).unwrap();
            assert!(is_audio_path(path));
            assert_eq!(audio_mime(extension), media);
        }
        assert!(!is_audio_path(Path::new("clip.zip")));
    }

    #[test]
    fn unavailable_image_worker_is_not_reported_as_a_full_queue() {
        let worker = OnceLock::from(None);
        let failed = request(&worker, "unavailable", &Context::default(), || Ok(())).unwrap();
        assert!(matches!(failed.poll(), Some(Err(_))));
    }

    #[test]
    fn shared_worker_queue_is_bounded_and_cancelled_jobs_do_not_run() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let worker = OnceLock::new();
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        assert!(
            submit(
                &worker,
                "test-image-worker",
                Box::new(move || {
                    started_tx.send(()).unwrap();
                    let _ = finish_rx.recv();
                })
            )
            .is_ok()
        );
        started_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..WORK_QUEUE {
            let calls = calls.clone();
            let pending = request(&worker, "test-image-worker", &Context::default(), move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
            drop(pending);
        }
        assert!(
            request(
                &worker,
                "test-image-worker",
                &Context::default(),
                || -> Result<(), String> { panic!("overflow ran") }
            )
            .is_none()
        );
        finish_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (done_tx, done_rx) = mpsc::channel();
        while submit(&worker, "test-image-worker", {
            let done_tx = done_tx.clone();
            Box::new(move || {
                let _ = done_tx.send(());
            })
        })
        .is_err()
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        done_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_offscreen_result_does_not_hold_a_timeline_jump_open() {
        let mut cache = PreviewCache::default();
        let (_sender, receiver) = std::sync::mpsc::channel();
        cache.entries.insert(
            "old".into(),
            PreviewEntry {
                frame: 5,
                state: PreviewState::Loading(ImageRequest {
                    receiver,
                    _alive: Arc::new(()),
                }),
            },
        );
        assert!(cache.has_pending(5));
        assert!(cache.has_pending(6));
        assert!(!cache.has_pending(7));
    }

    #[test]
    fn preview_caches_bound_twenty_thousand_paths_and_pin_current_frame() {
        let ctx = Context::default();
        let mut images = AttachmentImages::default();
        let files = FileThumbnails::default();
        // Populate the caps without relying on disk timing or native thumbnail providers.
        for i in 0..IMAGE_CACHE_ENTRIES {
            images.cache.entries.insert(
                PathBuf::from(format!("image-{i}")),
                PreviewEntry {
                    frame: 0,
                    state: PreviewState::Failed,
                },
            );
        }
        for i in 0..FILE_CACHE_ENTRIES {
            files.cache.borrow_mut().entries.insert(
                PathBuf::from(format!("file-{i}")),
                PreviewEntry {
                    frame: 0,
                    state: PreviewState::Failed,
                },
            );
        }
        for i in 0..20_000 {
            assert!(images.texture(&ctx, Path::new(&format!("other-image-{i}"))).is_none());
            assert!(files.preview(&ctx, Path::new(&format!("other-file-{i}"))).is_none());
        }
        assert_eq!(images.cache.entries.len(), IMAGE_CACHE_ENTRIES);
        assert_eq!(files.cache.borrow().entries.len(), FILE_CACHE_ENTRIES);
        let image = ColorImage::new([1, 1], vec![Color32::WHITE]);
        let texture = ctx.load_texture("pinned", image, TextureOptions::LINEAR);
        let id = texture.id();
        images.cache.entries.get_mut(Path::new("image-0")).unwrap().state =
            PreviewState::Ready(texture, Vec2::splat(1.0));
        assert_eq!(images.texture(&ctx, Path::new("image-0")).unwrap().0, id);
        assert!(images.texture(&ctx, Path::new("overflow")).is_none());
        assert_eq!(images.texture(&ctx, Path::new("image-0")).unwrap().0, id);
        // The next frame may evict old entries, instead of growing or clearing the cache.
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
        output.textures_delta.clear();
        images.texture(&ctx, Path::new("missing-next-frame"));
        assert!(images.cache.entries.len() <= IMAGE_CACHE_ENTRIES);
        images.clear();
        assert!(images.cache.entries.is_empty());
        assert!(images.cache.blocked_frame.is_none());
    }

    #[test]
    fn session_previews_load_asynchronously_and_keep_texture_identity() {
        let path = std::env::temp_dir().join(format!("barehand-image-preview-{}.png", std::process::id()));
        std::fs::write(&path, png_bytes(40, 20)).unwrap();
        let ctx = Context::default();
        let mut images = AttachmentImages::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let id = loop {
            if let Some((id, size)) = images.texture(&ctx, &path) {
                assert_eq!(size, Vec2::new(40.0, 20.0));
                break id;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(images.texture(&ctx, &path).unwrap().0, id);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn base64_matches_known_vectors() {
        use barehand_core::base64::encode as base64_encode;
        assert_eq!(data_uri("audio/wav", b"fo"), "data:audio/wav;base64,Zm8=");
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn file_blocks_keep_the_name_language_and_contents() {
        let block = file_block("notes.md", "# hello\n");
        assert_eq!(block, "notes.md:\n```md\n# hello\n```");
        let block = file_block("tricky.txt", "a ``` b");
        assert_eq!(block, "tricky.txt:\n````txt\na ``` b\n````");
    }

    #[test]
    fn local_paths_are_quoted_only_when_they_have_space() {
        assert_eq!(quote_path(Path::new(r"C:\work\file.txt")), r"C:\work\file.txt");
        assert_eq!(
            quote_path(Path::new(r"C:\work\my file.txt")),
            "\"C:\\\\work\\\\my file.txt\""
        );
    }

    #[test]
    fn shell_preview_keeps_portrait_pixels_and_aspect_ratio() {
        let root = std::env::temp_dir().join(format!("barehand-file-thumbnail-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("sample.png");
        image::RgbaImage::from_pixel(400, 800, image::Rgba([20, 120, 220, 255]))
            .save(&path)
            .unwrap();
        let ctx = Context::default();
        let thumbnails = FileThumbnails::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some((_, size)) = thumbnails.preview(&ctx, &path) {
                assert!(size.y > 180.0 && size.y <= 320.0, "{size:?}");
                assert!((size.x * 2.0 - size.y).abs() <= 1.0, "{size:?}");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the Shell thumbnail did not load");
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
