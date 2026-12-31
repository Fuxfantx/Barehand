//! Built-in slash commands and the composer's command completion.

use barehand_ui::fonts;
use barehand_ui::theme::Palette;
use std::cell::Cell;
use std::sync::{Arc, Weak};

use barehand_ui::widgets::line;
use egui::{Context, FontId, Id, Rect};

use super::char_to_byte;
use super::mentions::completion_parts;
use super::user_commands::Command as UserCommand;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    New,
    AddDir,
    RemoveDir,
    Model,
    Effort,
    Diff,
    Undo,
    Rewind,
    Context,
    Rename,
    Export,
    Copy,
    Pin,
    Archive,
    Mcp,
    Skills,
    Login,
    Settings,
    Help,
}

#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub command: Command,
    pub name: &'static str,
    pub detail: &'static str,
}

#[derive(Clone, Debug)]
enum Candidate {
    Builtin(&'static Info),
    Message { name: String, detail: String },
}

impl Candidate {
    fn name(&self) -> &str {
        match self {
            Self::Builtin(info) => info.name,
            Self::Message { name, .. } => name,
        }
    }

    fn detail(&self) -> &str {
        match self {
            Self::Builtin(info) => info.detail,
            Self::Message { detail, .. } => detail,
        }
    }
}

pub const COMMANDS: &[Info] = &[
    Info {
        command: Command::New,
        name: "/new",
        detail: "start a new session in this folder",
    },
    Info {
        command: Command::AddDir,
        name: "/add-dir",
        detail: "include a folder in this project's @ suggestions",
    },
    Info {
        command: Command::RemoveDir,
        name: "/remove-dir",
        detail: "remove a folder from this project's @ suggestions",
    },
    Info {
        command: Command::Model,
        name: "/model",
        detail: "switch the model",
    },
    Info {
        command: Command::Effort,
        name: "/effort",
        detail: "reasoning effort",
    },
    Info {
        command: Command::Diff,
        name: "/diff",
        detail: "what the files changed since your last message",
    },
    Info {
        command: Command::Undo,
        name: "/undo",
        detail: "put the files back as they were before your last message",
    },
    Info {
        command: Command::Rewind,
        name: "/rewind",
        detail: "go back to before one of your messages",
    },
    Info {
        command: Command::Context,
        name: "/context",
        detail: "look inside the model's context",
    },
    Info {
        command: Command::Rename,
        name: "/rename",
        detail: "give this session a title",
    },
    Info {
        command: Command::Export,
        name: "/export",
        detail: "save this session as a web page",
    },
    Info {
        command: Command::Copy,
        name: "/copy",
        detail: "copy the model's last reply",
    },
    Info {
        command: Command::Pin,
        name: "/pin",
        detail: "pin this session to the top of its project, or unpin it",
    },
    Info {
        command: Command::Archive,
        name: "/archive",
        detail: "archive this session (search still finds it)",
    },
    Info {
        command: Command::Mcp,
        name: "/mcp",
        detail: "MCP servers",
    },
    Info {
        command: Command::Skills,
        name: "/skills",
        detail: "the skills a session here is told about",
    },
    Info {
        command: Command::Login,
        name: "/login",
        detail: "sign in, or add an API key",
    },
    Info {
        command: Command::Settings,
        name: "/settings",
        detail: "theme, notifications and the rest",
    },
    Info {
        command: Command::Help,
        name: "/help",
        detail: "keys and commands",
    },
];

pub fn lookup(name: &str) -> Option<Command> {
    COMMANDS.iter().find(|info| info.name == name).map(|info| info.command)
}

fn matching(prefix: &str, messages: &[UserCommand]) -> Vec<Candidate> {
    let lower = prefix.to_ascii_lowercase();
    let mut candidates: Vec<Candidate> = COMMANDS
        .iter()
        .filter(|info| info.name.starts_with(&lower))
        .map(Candidate::Builtin)
        .collect();
    let stem = lower.strip_prefix('/').unwrap_or(&lower);
    for message in messages {
        if message.name.starts_with(stem) && !COMMANDS.iter().any(|info| info.name[1..] == message.name) {
            candidates.push(Candidate::Message {
                name: format!("/{}", message.name),
                detail: message.description.clone(),
            });
        }
    }
    candidates
}

pub enum Parsed {
    Command(Command),
    /// A slash string that is meant for the model rather than the command registry.
    Message,
    Unknown {
        name: String,
        near: Option<&'static str>,
    },
}

/// Decide how a trimmed composer line that starts with `/` is handled.
pub fn parse(text: &str) -> Parsed {
    let name = text.split_whitespace().next().unwrap_or("");
    if let Some(command) = lookup(name) {
        return Parsed::Command(command);
    }
    if name == "/" || name.trim_start_matches('/').contains('/') {
        return Parsed::Message;
    }
    let stem = name.trim_start_matches('/');
    let near = COMMANDS
        .iter()
        .find(|info| !stem.is_empty() && info.name[1..].chars().take(2).eq(stem.chars().take(2)))
        .map(|info| info.name);
    Parsed::Unknown {
        name: name.to_owned(),
        near,
    }
}

pub fn unknown_message(name: &str, near: Option<&str>) -> String {
    let hint = near.map(|near| format!(" ({near}?)")).unwrap_or_default();
    format!(
        "{name} is not a command here{hint}. Type / to see them; start with a space to send it to the model as it is."
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accepted {
    Builtin(Command),
    Message { caret: usize },
}

#[derive(Default)]
pub struct State {
    prefix: String,
    candidates: Vec<Candidate>,
    selected: usize,
    dismissed: Option<String>,
    scroll_to_selected: Cell<bool>,
    catalogue: Weak<Vec<UserCommand>>,
    name_width: Cell<Option<(f32, f32)>>,
}

impl State {
    pub fn is_active(&self) -> bool {
        !self.prefix.is_empty() && !self.candidates.is_empty()
    }

    pub fn clear(&mut self) {
        self.clear_active();
        self.dismissed = None;
    }

    fn clear_active(&mut self) {
        self.prefix.clear();
        self.candidates.clear();
        self.selected = 0;
    }

    pub fn dismiss(&mut self) {
        if !self.prefix.is_empty() {
            self.dismissed = Some(self.prefix.clone());
        }
        self.clear_active();
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.candidates.is_empty() {
            return;
        }
        let count = self.candidates.len() as isize;
        self.selected = ((self.selected as isize + delta).rem_euclid(count)) as usize;
        self.scroll_to_selected.set(true);
    }

    /// Refresh from the text before the caret. A command only completes from the start of the draft.
    pub fn refresh(
        &mut self,
        text: &str,
        caret: Option<usize>,
        focused: bool,
        messages: Option<&Arc<Vec<UserCommand>>>,
    ) {
        if !focused || !text.starts_with('/') {
            self.clear();
            return;
        }
        let Some((before, _)) = caret
            .and_then(|caret| completion_parts(text, char_to_byte(text, caret)))
            .filter(|(before, _)| command_prefix(before))
        else {
            self.clear();
            return;
        };
        if self.dismissed.as_deref() == Some(before) {
            return;
        }
        self.dismissed = None;
        let same_prefix = self.prefix == before;
        let catalogue = messages.map(Arc::downgrade).unwrap_or_default();
        if same_prefix && self.catalogue.ptr_eq(&catalogue) {
            return;
        }
        let candidates = matching(before, messages.map_or(&[], |entries| entries.as_slice()));
        self.selected = self
            .candidates
            .get(self.selected)
            .filter(|_| same_prefix)
            .and_then(|old| candidates.iter().position(|entry| entry.name() == old.name()))
            .unwrap_or(0);
        self.candidates = candidates;
        self.catalogue = catalogue;
        self.name_width.set(None);
        before.clone_into(&mut self.prefix);
        self.scroll_to_selected.set(true);
    }

    pub fn accept_selected(&mut self, text: &mut String) -> Option<Accepted> {
        self.accept(text, self.selected)
    }

    pub fn accept(&mut self, text: &mut String, index: usize) -> Option<Accepted> {
        let candidate = self.candidates.get(index)?;
        let Some((_, rest)) = completion_parts(text, self.prefix.len()).filter(|(before, _)| *before == self.prefix)
        else {
            self.clear();
            return None;
        };
        let rest_start = text.len() - rest.trim_start().len();
        let accepted = match candidate {
            Candidate::Builtin(info) => {
                text.drain(..rest_start);
                Accepted::Builtin(info.command)
            }
            Candidate::Message { name, .. } => {
                let caret = name.len() + 1; // message command names are ASCII
                text.replace_range(..rest_start, &format!("{name} "));
                Accepted::Message { caret }
            }
        };
        self.clear();
        Some(accepted)
    }
}

fn command_prefix(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('/') else {
        return false;
    };
    rest.chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

/// Draw the command completion above the composer and return the clicked index.
pub fn draw(ctx: &Context, anchor: Rect, state: &State, palette: Palette) -> Option<usize> {
    if !state.is_active() {
        return None;
    }
    let scale = ctx.pixels_per_point();
    let preferred_name_width = match state.name_width.get() {
        Some((cached_scale, width)) if cached_scale == scale => width,
        _ => {
            let font = FontId::new(13.0, fonts::named(fonts::SEMIBOLD));
            let width = state
                .candidates
                .iter()
                .map(|candidate| line(ctx, candidate.name(), font.clone(), egui::Color32::WHITE).size().x)
                .fold(86.0_f32, f32::max);
            state.name_width.set(Some((scale, width)));
            width
        }
    };
    super::mentions::completion_popup(
        ctx,
        anchor,
        Id::unique("composer-slash-popup"),
        palette,
        super::mentions::CompletionList {
            count: state.candidates.len(),
            selected: state.selected,
            scroll_to_selected: state.scroll_to_selected.replace(false),
            limits: [280.0, 460.0, 330.0],
        },
        |ui, index, row, emphasis| {
            let candidate = &state.candidates[index];
            super::mentions::completion_label(
                ui,
                row.shrink2(egui::vec2(10.0, 0.0)),
                palette,
                emphasis,
                candidate.name(),
                candidate.detail(),
                Some(preferred_name_width),
            );
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_refresh_reuses_candidates_and_keeps_keyboard_selection() {
        let mut state = State::default();
        state.refresh("/", Some(1), true, None);
        state.move_selection(-1);
        let pointer = state.candidates.as_ptr();
        let selected = state.selected;
        state.refresh("/", Some(1), true, None);
        assert_eq!(state.candidates.as_ptr(), pointer);
        assert_eq!(state.selected, selected);
        assert!(state.scroll_to_selected.replace(false));
        assert!(!state.scroll_to_selected.get());
    }

    #[test]
    fn parsing_separates_commands_unknowns_and_message_paths() {
        assert!(matches!(parse("/new"), Parsed::Command(Command::New)));
        assert!(matches!(parse("/new something"), Parsed::Command(Command::New)));
        assert!(matches!(parse("/"), Parsed::Message));
        assert!(matches!(parse("/folder/file.txt"), Parsed::Message));
        assert!(matches!(parse("/NEW"), Parsed::Unknown { .. }));
        match parse("/ne") {
            Parsed::Unknown { name, near } => {
                assert_eq!(name, "/ne");
                assert_eq!(near, Some("/new"));
            }
            _ => panic!("expected an unknown command"),
        }
    }

    #[test]
    fn refreshing_the_catalogue_keeps_the_selected_command_not_its_slot() {
        let catalogue = |names: &[&str]| {
            Arc::new(
                names
                    .iter()
                    .map(|&name| UserCommand {
                        name: name.into(),
                        description: String::new(),
                        body: String::new(),
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let mut state = State::default();
        let first = catalogue(&["xyz"]);
        state.refresh("/x", Some(2), true, Some(&first));
        let updated = catalogue(&["xx", "xyz"]);
        state.refresh("/x", Some(2), true, Some(&updated));
        let mut draft = "/x".to_owned();
        assert_eq!(state.accept_selected(&mut draft), Some(Accepted::Message { caret: 5 }));
        assert_eq!(draft, "/xyz ");
    }

    #[test]
    fn a_prefix_in_the_middle_of_a_path_is_not_a_command() {
        let mut state = State::default();
        let mut text = "/new/project".to_owned();
        state.refresh(&text, Some(4), true, None);
        assert!(!state.is_active());
        state.refresh("/new", Some(4), true, None);
        assert!(state.accept_selected(&mut text).is_none());
        assert_eq!(text, "/new/project");
    }

    #[test]
    fn completion_matches_command_prefixes() {
        assert_eq!(matching("/", &[]).len(), COMMANDS.len());
        let names: Vec<_> = matching("/co", &[])
            .into_iter()
            .map(|candidate| candidate.name().to_owned())
            .collect();
        assert_eq!(names, vec!["/context", "/copy"]);
        assert!(matching("/zzz", &[]).is_empty());
    }

    #[test]
    fn accepting_a_command_removes_its_word_and_keeps_text_after_the_caret() {
        let mut state = State::default();
        let mut text = "/ne hello".to_owned();
        state.refresh(&text, Some(3), true, None);
        assert!(state.is_active());
        assert_eq!(state.accept_selected(&mut text), Some(Accepted::Builtin(Command::New)));
        assert_eq!(text, "hello");
    }

    #[test]
    fn dismissal_sticks_until_the_prefix_changes() {
        let mut state = State::default();
        let mut text = "/ne".to_owned();
        state.refresh(&text, Some(3), true, None);
        state.dismiss();
        state.refresh(&text, Some(3), true, None);
        assert!(!state.is_active());
        text.push('w');
        state.refresh(&text, Some(4), true, None);
        assert!(state.is_active());
        text.pop();
        state.refresh(&text, Some(3), true, None);
        assert!(
            state.is_active(),
            "editing back to an old prefix must not revive dismissal"
        );
    }

    #[test]
    fn accepting_a_stale_completion_cannot_split_or_overwrite_new_text() {
        let mut state = State::default();
        for new_text in ["/你好", "/mo changed"] {
            state.refresh("/ne", Some(3), true, None);
            let mut draft = new_text.to_owned();
            assert_eq!(state.accept_selected(&mut draft), None);
            assert_eq!(draft, new_text);
            assert!(!state.is_active());
        }
    }

    #[test]
    fn message_commands_complete_and_keep_arguments_after_the_caret() {
        let messages = vec![UserCommand {
            name: "init".to_owned(),
            description: "write instructions".to_owned(),
            body: "Ask $ARGUMENTS".to_owned(),
        }];
        let mut state = State::default();
        let mut text = "/in hello".to_owned();
        state.refresh(&text, Some(3), true, Some(&Arc::new(messages)));
        assert!(state.is_active());
        assert_eq!(state.accept_selected(&mut text), Some(Accepted::Message { caret: 6 }));
        assert_eq!(text, "/init hello");
    }
}
