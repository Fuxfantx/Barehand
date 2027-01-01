//! An append-only run of messages shares one transcript. Its cuts ride along with
//! the existing counter checkpoint; only an edit that would destroy those cuts
//! needs to spill the displaced prefix. No per-message transcript copies.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};

use barehand_core::{
    paths,
    session::{RunState, SessionFiles},
    transcript,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize, Serialize)]
struct Span<C = Vec<(f64, usize)>, I = Vec<Value>> {
    cuts: C,
    items: I,
}

impl Span {
    fn cut(&self, ts: f64) -> Option<usize> {
        self.cuts.iter().find(|(time, _)| *time == ts).map(|&(_, n)| n)
    }

    fn revise(&mut self, changes: &HashMap<&Value, Option<&Value>>) {
        let mut cuts = self.cuts.iter_mut().peekable();
        let mut kept = 0;
        let mut index = 0;
        self.items.retain_mut(|item| {
            while let Some((_, cut)) = cuts.next_if(|(_, cut)| *cut == index) {
                *cut = kept;
            }
            index += 1;
            match changes.get(item) {
                Some(None) => return false,
                Some(Some(replacement)) => item.clone_from(replacement),
                None => {}
            }
            kept += 1;
            true
        });
        for (_, cut) in cuts {
            *cut = kept;
        }
    }
}

// Prefixes are taken before wire conversion: every dialect, including Copilot, shares
// the transcript's original media. For adjacent redactions there may be no unchanged
// neighbour to anchor a rewrite. Only accept a subsequence with media removed.
fn media_redaction(before: &Value, after: &Value) -> bool {
    let (Some(a), Some(b)) = (before.as_object(), after.as_object()) else {
        return false;
    };
    if !transcript::is_message(before, "user")
        || a.len() != b.len()
        || a.iter()
            .any(|(key, value)| key != "content" && b.get(key) != Some(value))
    {
        return false;
    }
    let (Some(old), Some(new)) = (before["content"].as_array(), after["content"].as_array()) else {
        return false;
    };
    if new.len() >= old.len() || new.is_empty() {
        return false;
    }
    let mut kept = new.iter().peekable();
    for part in old {
        if kept.next_if_eq(&part).is_none() && !matches!(part["type"].as_str(), Some("input_image" | "input_audio")) {
            return false;
        }
    }
    kept.next().is_none()
}

/// Loaded only for a rewind, branch, or manual edit. Never sent to the model.
#[derive(Default)]
pub struct Prefixes {
    spans: Vec<Span>,
}

impl Prefixes {
    fn read(files: &SessionFiles) -> io::Result<Self> {
        let file = match paths::open_reader(&files.rewind_contexts()) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut spans = Vec::new();
        let mut input = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            if input.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            // A torn last append cannot supply a boundary. Do not guess an index.
            if let Ok(span) = serde_json::from_slice::<Span>(&line)
                && span.cuts.windows(2).all(|pair| pair[0].1 <= pair[1].1)
                && span.cuts.last().is_some_and(|&(_, n)| n == span.items.len())
            {
                spans.push(span);
            }
        }
        Ok(Self { spans })
    }

    /// A change made outside a turn belongs to the person, not to the agent.
    /// Apply deletions to every older copy, even to duplicates. Carry a rewrite
    /// only across an unambiguous single-item gap or a verified media redaction.
    fn revise(&mut self, before: &[Value], after: &[Value]) -> bool {
        let positions: HashMap<_, _> = after.iter().enumerate().map(|(i, v)| (v, i)).collect();
        let changes: HashMap<_, _> = before
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                if positions.contains_key(item) {
                    return None;
                }
                let left = if i == 0 {
                    Some(0)
                } else {
                    positions.get(&before[i - 1]).map(|j| j + 1)
                };
                let right = if i + 1 == before.len() {
                    Some(after.len())
                } else {
                    positions.get(&before[i + 1]).copied()
                };
                let replacement = left
                    .filter(|j| Some(j + 1) == right)
                    .and_then(|j| after.get(j))
                    .or_else(|| after.get(i).filter(|candidate| media_redaction(item, candidate)));
                Some((item, replacement))
            })
            .collect();
        if changes.is_empty() {
            return false;
        }
        for span in &mut self.spans {
            span.revise(&changes);
        }
        true
    }

    fn freeze(&mut self, state: &mut RunState, items: &[Value]) {
        let cuts = std::mem::take(&mut state.rewind);
        if let Some(&(_, end)) = cuts.last()
            && let Some(prefix) = items.get(..end)
        {
            self.spans.push(Span {
                cuts,
                items: prefix.to_vec(),
            });
        }
    }

    pub(crate) fn edited(
        files: &SessionFiles,
        state: &mut RunState,
        before: &[Value],
        manual: Option<&[Value]>,
    ) -> io::Result<()> {
        if state.rewind.is_empty() && manual.is_none() {
            return Ok(());
        }
        let path = files.rewind_contexts();
        if let Some(after) = manual {
            if before == after {
                return Ok(());
            }
            let mut saved = Self::read(files)?;
            let had_cuts = !state.rewind.is_empty();
            saved.freeze(state, before);
            if saved.spans.is_empty() {
                return Ok(());
            }
            let revised = saved.revise(before, after);
            if had_cuts || revised {
                std::fs::create_dir_all(files.state())?;
                saved.stage(&path)?.commit()?;
            }
        } else {
            let cuts = std::mem::take(&mut state.rewind);
            if let Some(&(_, end)) = cuts.last()
                && let Some(items) = before.get(..end)
            {
                let mut bytes = serde_json::to_vec(&Span { cuts, items })?;
                bytes.push(b'\n');
                paths::create_append_log(&path)?.write_all(&bytes)?;
            }
        }
        Ok(())
    }

    /// Include edits made since the last completed turn, even if no further prompt was sent.
    pub fn open(files: &SessionFiles, state: &mut RunState, live: &transcript::TranscriptDocument) -> io::Result<Self> {
        let mut saved = Self::read(files)?;
        let provisional = state
            .provisional
            .take()
            .is_some_and(|digest| digest == barehand_core::digest::sha256(transcript::encode(live).as_bytes()));
        if !provisional
            && (!saved.spans.is_empty() || !state.rewind.is_empty())
            && files.accepted_transcript().try_exists()?
        {
            let accepted = transcript::load(&files.accepted_transcript()).map_err(io::Error::other)?;
            if accepted.items != live.items {
                saved.freeze(state, &accepted.items);
                saved.revise(&accepted.items, &live.items);
            }
        }
        Ok(saved)
    }

    /// Prefer the first displaced context, never a later copy of the same message.
    pub fn before(&self, ts: f64) -> Option<&[Value]> {
        self.spans.iter().find_map(|s| s.items.get(..s.cut(ts)?))
    }

    /// A branch and a rewind must not inherit contexts from the abandoned suffix.
    pub fn retain(&mut self, state: &mut RunState, kept: &HashSet<u64>) {
        state.rewind.retain(|(ts, _)| kept.contains(&ts.to_bits()));
        self.spans.retain_mut(|span| {
            span.cuts.retain(|(ts, _)| kept.contains(&ts.to_bits()));
            if let Some(&(_, end)) = span.cuts.last() {
                span.items.truncate(end);
                true
            } else {
                false
            }
        });
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn stage<'a>(&self, path: &'a std::path::Path) -> io::Result<paths::PendingReplace<'a>> {
        paths::PendingReplace::stage_stream(path, |output| {
            for span in &self.spans {
                serde_json::to_writer(&mut *output, span)?;
                output.write_all(b"\n")?;
            }
            Ok(())
        })
    }
}
