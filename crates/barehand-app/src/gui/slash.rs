//! Built-in slash commands and the composer's command completion.

use barehand_ui::fonts;
use barehand_ui::theme::Palette;
use std::sync::Arc;

use barehand_ui::widgets::line;
use egui::{Context, FontId, Id, Rect};

use super::char_to_byte;
use super::folders::Edit;
use super::mentions::{Selection, completion_parts};
use super::user_commands::Command as UserCommand;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    New,
    Folder(Edit),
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

#[derive(Clone, Copy)]
enum Candidate {
    Builtin(&'static Info),
    Message(usize),
}

impl Candidate {
    fn label(self, messages: &[UserCommand]) -> (&str, &str) {
        match self {
            Self::Builtin(info) => (info.name, info.detail),
            Self::Message(index) => {
                let command = &messages[index];
                (&command.name, &command.description)
            }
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
        command: Command::Folder(Edit::Add),
        name: "/add-dir",
        detail: "include a folder in this project's @ suggestions",
    },
    Info {
        command: Command::Folder(Edit::Remove),
        name: "/remove-dir",
        detail: "remove a folder from @ suggestions and revoke its link previews",
    },
    Info {
        command: Command::Folder(Edit::Allow),
        name: "/allow-dir",
        detail: "allow local file previews from a folder for this project",
    },
    Info {
        command: Command::Folder(Edit::Revoke),
        name: "/revoke-dir",
        detail: "revoke folder previews without changing @ suggestions",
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

fn matching<'a>(prefix: &'a str, messages: &'a [UserCommand]) -> impl Iterator<Item = Candidate> + 'a {
    let matches = move |name: &str| {
        name.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    let builtins = COMMANDS
        .iter()
        .filter(move |info| matches(info.name))
        .map(Candidate::Builtin);
    builtins.chain(
        messages
            .iter()
            .enumerate()
            .filter_map(move |(index, command)| matches(&command.name).then_some(Candidate::Message(index))),
    )
}

pub enum Parsed<'a> {
    Command(Command),
    /// A slash string that is meant for the model rather than the command registry.
    Message,
    Unknown {
        name: &'a str,
        near: Option<&'static str>,
    },
}

/// Decide how a trimmed composer line that starts with `/` is handled.
pub fn parse(text: &str) -> Parsed<'_> {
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
    Parsed::Unknown { name, near }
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
    selection: Selection,
    dismissed: Option<String>,
    catalogue: Option<Arc<Vec<UserCommand>>>,
    name_width: Option<(f32, f32)>,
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
        self.catalogue = None;
        self.selection.index = 0;
    }

    pub fn dismiss(&mut self) {
        if !self.prefix.is_empty() {
            self.dismissed = Some(self.prefix.clone());
        }
        self.clear_active();
    }

    pub fn move_selection(&mut self, delta: isize) {
        self.selection.step(self.candidates.len(), delta);
    }

    fn messages(&self) -> &[UserCommand] {
        self.catalogue.as_deref().map_or(&[], Vec::as_slice)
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
        let same_catalogue = match (self.catalogue.as_ref(), messages) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        if same_prefix && same_catalogue {
            return;
        }
        // Candidate indices belong to the immutable snapshot. Only borrow the old
        // label until selection has been transferred to the replacement snapshot.
        let previous = self.catalogue.as_deref().map_or(&[][..], Vec::as_slice);
        let selected = self
            .candidates
            .get(self.selection.index)
            .filter(|_| same_prefix)
            .map(|c| c.label(previous).0);
        let entries = messages.map_or(&[][..], |entries| entries.as_slice());
        self.candidates.clear();
        self.candidates.extend(matching(before, entries));
        // A typed command must beat a longer prefix match, even across registries.
        // Keep the curated order for `/` and for equally short completions.
        if before != "/" {
            self.candidates
                .sort_by_key(|candidate| candidate.label(entries).0.len());
        }
        self.selection.index = selected
            .and_then(|name| self.candidates.iter().position(|c| c.label(entries).0 == name))
            .unwrap_or(0);
        if !same_catalogue {
            self.catalogue = messages.cloned();
        }
        self.name_width = None;
        before.clone_into(&mut self.prefix);
        self.selection.reveal = true;
    }

    pub fn accept_selected(&mut self, text: &mut String) -> Option<Accepted> {
        self.accept(text, self.selection.index)
    }

    pub fn accept(&mut self, text: &mut String, index: usize) -> Option<Accepted> {
        let candidate = self.candidates.get(index)?;
        let Some((_, rest)) = completion_parts(text, self.prefix.len()).filter(|(before, _)| *before == self.prefix)
        else {
            self.clear();
            return None;
        };
        let accepted = match candidate {
            Candidate::Builtin(info) => {
                text.drain(..text.len() - rest.trim_start().len());
                Accepted::Builtin(info.command)
            }
            Candidate::Message(index) => {
                let name = &self.messages()[*index].name;
                let caret = name.len() + 1; // message command names are ASCII
                super::mentions::replace_completion(text, 0..self.prefix.len(), name);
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
pub fn draw(ctx: &Context, anchor: Rect, state: &mut State, palette: Palette) -> Option<usize> {
    if !state.is_active() {
        return None;
    }
    let scale = ctx.pixels_per_point();
    let preferred_name_width = match state.name_width {
        Some((cached_scale, width)) if cached_scale == scale => width,
        _ => {
            let font = FontId::new(13.0, fonts::named(fonts::SEMIBOLD));
            let width = state
                .candidates
                .iter()
                .map(|candidate| {
                    line(
                        ctx,
                        candidate.label(state.messages()).0,
                        font.clone(),
                        egui::Color32::WHITE,
                    )
                    .size()
                    .x
                })
                .fold(86.0_f32, f32::max);
            state.name_width = Some((scale, width));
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
            selected: state.selection.index,
            scroll_to_selected: std::mem::take(&mut state.selection.reveal),
            limits: [280.0, 460.0, 330.0],
        },
        |ui, index, row, emphasis| {
            let (name, detail) = state.candidates[index].label(state.messages());
            super::mentions::completion_label(
                ui,
                row.shrink2(egui::vec2(10.0, 0.0)),
                palette,
                emphasis,
                name,
                detail,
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
        let selected = state.selection.index;
        state.refresh("/", Some(1), true, None);
        assert_eq!(state.candidates.as_ptr(), pointer);
        assert_eq!(state.selection.index, selected);
        assert!(std::mem::take(&mut state.selection.reveal));
        assert!(!state.selection.reveal);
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
                        name: format!("/{name}"),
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
        assert_eq!(matching("/", &[]).count(), COMMANDS.len());
        let names: Vec<_> = matching("/CO", &[]).map(|candidate| candidate.label(&[]).0).collect();
        assert_eq!(names, vec!["/context", "/copy"]);
        assert!(matching("/zzz", &[]).next().is_none());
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
            name: "/init".to_owned(),
            description: "write instructions".to_owned(),
            body: "Ask $ARGUMENTS".to_owned(),
        }];
        let mut state = State::default();
        let mut text = "/in hello".to_owned();
        state.refresh(&text, Some(3), true, Some(&Arc::new(messages)));
        assert!(state.is_active());
        assert_eq!(state.accept_selected(&mut text), Some(Accepted::Message { caret: 6 }));
        assert_eq!(text, "/init hello");
        let mut text = "/in\n    keep indentation".to_owned();
        let messages = Arc::new(vec![UserCommand {
            name: "/init".into(),
            description: String::new(),
            body: String::new(),
        }]);
        state.refresh(&text, Some(3), true, Some(&messages));
        assert_eq!(state.accept_selected(&mut text), Some(Accepted::Message { caret: 6 }));
        assert_eq!(text, "/init \n    keep indentation");
    }
}
