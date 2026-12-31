//! Test-only doubles shared by the app's unit tests.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use barehand_core::CancelToken;
use barehand_core::session::SessionFiles;
use barehand_http::{HttpError, HttpRequest, ResponseSink, Transport};

#[cfg(windows)]
pub(crate) fn click_at(pos: egui::Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]
}

/// A [`Transport`] that answers each request from a scripted list and records what was sent.
///
/// Tests use this instead of a network or a per-module copy of the same fake. The recorded line
/// is `METHOD URL`, the request headers and the body, separated by newlines.
#[derive(Default)]
pub(crate) struct ScriptedTransport {
    replies: Mutex<VecDeque<(u16, String)>>,
    seen: Mutex<Vec<String>>,
}

impl ScriptedTransport {
    pub(crate) fn new(replies: Vec<(u16, &str)>) -> Self {
        Self {
            replies: Mutex::new(
                replies
                    .into_iter()
                    .map(|(status, body)| (status, body.to_owned()))
                    .collect(),
            ),
            seen: Mutex::new(Vec::new()),
        }
    }

    /// The requests sent so far, oldest first.
    pub(crate) fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// The only request sent; fails when none or several were.
    pub(crate) fn only_request(&self) -> String {
        let seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        seen[0].clone()
    }
}

impl Transport for ScriptedTransport {
    fn send(&self, request: &HttpRequest, _cancel: &CancelToken, sink: &mut dyn ResponseSink) -> Result<(), HttpError> {
        use std::fmt::Write;
        let mut line = format!("{} {}", request.method, request.url);
        for (name, value) in &request.headers {
            write!(line, "\n{name}: {value}").unwrap();
        }
        line.push('\n');
        if let Some(body) = &request.body {
            line.push_str(&String::from_utf8_lossy(body));
        }
        self.seen.lock().unwrap().push(line);
        let (status, body) = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| (500, "no scripted reply".to_owned()));
        sink.on_head(status, &[])?;
        sink.on_data(body.as_bytes())?;
        sink.on_end()
    }
}

/// Reserve a fresh fixture without deleting a previous test process's files.
pub(crate) fn temp_dir(tag: &str) -> std::path::PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let parent = std::env::temp_dir();
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("barehand-{tag}-{}-{id}", std::process::id()));
        match std::fs::create_dir(&path) {
            Ok(()) => return path,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("could not create test directory: {error}"),
        }
    }
}

/// A fresh, empty session folder that removes itself when dropped.
pub(crate) struct TempSession {
    pub(crate) files: SessionFiles,
}

impl TempSession {
    pub(crate) fn new() -> Self {
        let files = SessionFiles::new(temp_dir("session"));
        std::fs::create_dir(files.images()).unwrap();
        std::fs::create_dir_all(files.outputs()).unwrap();
        Self { files }
    }
}

impl Drop for TempSession {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.files.dir);
    }
}

/// Sample rendered coverage in physical pixels instead of reusing cached layout bounds.
fn text_pixels(text: &egui::epaint::TextShape, atlas: &egui::ColorImage, scale: f32, body: bool) -> egui::Rect {
    let mut bounds = egui::Rect::NOTHING;
    for row in &text.galley.rows {
        for glyph in &row.glyphs {
            let uv = glyph.uv_rect;
            let origin = (text.pos.to_vec2() * scale).round() + row.pos.to_vec2() * scale;
            let start = origin + ((glyph.pos.to_vec2() + uv.offset) * scale).round();
            for y in uv.min[1]..uv.max[1] {
                let py = start.y + f32::from(y - uv.min[1]);
                if body && glyph.chr.is_ascii() && py >= origin.y + glyph.pos.y * scale {
                    break;
                }
                for x in uv.min[0]..uv.max[0] {
                    if atlas[(x as usize, y as usize)].a() >= 96 {
                        let point = egui::pos2(start.x + f32::from(x - uv.min[0]), py);
                        bounds.extend_with(point);
                        bounds.extend_with(point + egui::Vec2::splat(1.0));
                    }
                }
            }
        }
    }
    bounds
}

pub(crate) fn text_ink(text: &egui::epaint::TextShape, atlas: &egui::ColorImage, scale: f32) -> egui::Rect {
    text_pixels(text, atlas, scale, false)
}

pub(crate) fn text_axis(text: &egui::epaint::TextShape, atlas: &egui::ColorImage, scale: f32) -> f32 {
    text_ink(text, atlas, scale).center().y
}

pub(crate) fn text_body(text: &egui::epaint::TextShape, atlas: &egui::ColorImage, scale: f32) -> egui::Rect {
    text_pixels(text, atlas, scale, true)
}

/// Map the mask for this particular quad back to screen space, including flipped chevrons.
pub(crate) fn icon_ink(mesh: &egui::Mesh, frame: &egui::FullOutput, scale: f32) -> egui::Rect {
    let uploads = &frame.textures_delta.set[&mesh.texture_id];
    let [w, h] = uploads.iter().find(|d| d.pos.is_none()).unwrap().image.size();
    let size = egui::vec2(w as f32, h as f32);
    let mut uv = egui::Rect::NOTHING;
    for v in &mesh.vertices {
        uv.extend_with(v.uv);
    }
    let vertex = |p| mesh.vertices.iter().find(|v| v.uv == p).unwrap();
    let a = vertex(uv.left_top());
    let b = vertex(uv.right_top());
    let bottom_left = vertex(uv.left_bottom());
    let start = (a.uv.to_vec2() * size).round();
    let span = (egui::vec2(b.uv.x - a.uv.x, bottom_left.uv.y - a.uv.y) * size).round();
    let dx = (b.pos - a.pos) * (scale / span.x);
    let dy = (bottom_left.pos - a.pos) * (scale / span.y);
    let mut ink = egui::Rect::NOTHING;
    for y in 0..span.y as usize {
        for x in 0..span.x as usize {
            let alpha = uploads
                .iter()
                .rev()
                .find_map(|delta| {
                    let [left, top] = delta.pos.unwrap_or_default();
                    let col = (start.x as usize + x).checked_sub(left)?;
                    let row = (start.y as usize + y).checked_sub(top)?;
                    let [w, h] = delta.image.size();
                    if col >= w || row >= h {
                        return None;
                    }
                    let i = row * w + col;
                    Some(match &delta.image {
                        egui::ImageData::Alpha(mask) => mask.pixels[i],
                        egui::ImageData::Color(image) => image.pixels[i].a(),
                    })
                })
                .unwrap();
            if alpha >= 96 {
                let pos = (a.pos.to_vec2() * scale + dx * x as f32 + dy * y as f32).to_pos2();
                for offset in [egui::Vec2::ZERO, dx, dy, dx + dy] {
                    ink.extend_with(pos + offset);
                }
            }
        }
    }
    assert!(ink.is_positive(), "{uv:?} {start:?} {span:?} {size:?}");
    ink
}

pub(crate) fn icon_axis(mesh: &egui::Mesh, frame: &egui::FullOutput, scale: f32) -> f32 {
    icon_ink(mesh, frame, scale).center().y
}
