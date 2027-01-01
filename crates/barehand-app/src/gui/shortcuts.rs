//! Remappable application shortcuts and the key recording used by Settings → Shortcuts.

use std::collections::BTreeMap;

use barehand_core::config::Language;
use egui::{Event, InputState, Key, Modifiers};

use crate::gui::i18n::t;

/// The actions whose shortcuts can be changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShortcutAction {
    New,
    Switcher,
    Settings,
    Find,
    Menubar,
    Workbench,
    Files,
    Git,
    Terminal,
    Tasks,
    Health,
}

impl ShortcutAction {
    pub const ALL: [Self; 11] = [
        Self::New,
        Self::Switcher,
        Self::Settings,
        Self::Find,
        Self::Menubar,
        Self::Workbench,
        Self::Files,
        Self::Git,
        Self::Terminal,
        Self::Tasks,
        Self::Health,
    ];

    /// Keep the original `config.json` keys so existing remaps survive display-name changes.
    fn config_key(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Switcher => "switcher",
            Self::Settings => "settings",
            Self::Find => "find",
            Self::Menubar => "menubar",
            Self::Workbench => "workbench",
            Self::Files => "files",
            Self::Git => "git",
            Self::Terminal => "terminal",
            Self::Tasks => "tasks",
            Self::Health => "health",
        }
    }

    /// Label in Settings → Shortcuts.
    pub fn label(self, language: Language) -> &'static str {
        match self {
            Self::New => t(language, "New conversation", "新对话"),
            Self::Switcher => t(language, "Go anywhere", "快速跳转"),
            Self::Settings => t(language, "Settings", "设置"),
            Self::Find => t(language, "Find in conversation", "在对话中查找"),
            Self::Menubar => t(language, "Show or hide the menu", "显示或隐藏菜单"),
            Self::Workbench => t(language, "Show or hide the workbench", "显示或隐藏工作台"),
            Self::Files => t(language, "Files", "文件"),
            Self::Git => t(language, "Git", "Git"),
            Self::Terminal => t(language, "Shell", "Shell"),
            Self::Tasks => t(language, "Activity", "活动"),
            Self::Health => t(language, "About", "关于"),
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    fn default_chord(self) -> Chord {
        match self {
            Self::New => chord(true, false, false, Key::N),
            Self::Switcher => chord(true, false, false, Key::K),
            Self::Settings => chord(true, false, false, Key::Comma),
            Self::Find => chord(true, false, false, Key::F),
            Self::Menubar => chord(true, false, false, Key::B),
            Self::Workbench => chord(true, true, false, Key::B),
            Self::Files => chord(false, true, false, Key::Num1),
            Self::Git => chord(false, true, false, Key::Num2),
            Self::Terminal => chord(true, false, false, Key::J),
            Self::Tasks => chord(false, true, false, Key::Num4),
            Self::Health => chord(false, true, false, Key::Num5),
        }
    }
}

fn chord(ctrl: bool, alt: bool, shift: bool, key: Key) -> Chord {
    Chord {
        modifiers: Modifiers {
            alt,
            ctrl,
            shift,
            mac_cmd: false,
            command: false,
        },
        key,
    }
}

/// A single modified key combination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    modifiers: Modifiers,
    key: Key,
}

impl Chord {
    /// Text shown in Settings and stored in `config.json`.
    pub fn label(self) -> String {
        let mut label = String::with_capacity(20);
        if self.modifiers.ctrl {
            label.push_str("Ctrl+");
        }
        if self.modifiers.alt {
            label.push_str("Alt+");
        }
        if self.modifiers.shift {
            label.push_str("Shift+");
        }
        label.push_str(self.key.symbol_or_name());
        label
    }

    /// Parse the form produced by [`Chord::label`], such as `Ctrl+Alt+B`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let (modifiers, key) = if let Some(prefix) = text.strip_suffix("++") {
            (prefix, "+")
        } else {
            let (modifiers, key) = text.rsplit_once('+')?;
            (modifiers, key.trim())
        };
        if key.is_empty() {
            return None;
        }
        let key = Key::from_name(key)?;
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        for part in modifiers.split('+') {
            match part.trim() {
                "Ctrl" | "Control" | "Mod" if !ctrl => ctrl = true,
                "Alt" if !alt => alt = true,
                "Shift" if !shift => shift = true,
                _ => return None,
            }
        }
        let chord = chord(ctrl, alt, shift, key);
        chord.is_allowed().then_some(chord)
    }

    fn from_press(modifiers: Modifiers, key: Key) -> Option<Self> {
        let chord = chord(modifiers.ctrl || modifiers.command, modifiers.alt, modifiers.shift, key);
        chord.is_allowed().then_some(chord)
    }

    fn is_allowed(self) -> bool {
        if !self.modifiers.ctrl && !self.modifiers.alt {
            return false;
        }
        if !is_allowed_key(self.key) {
            return false;
        }
        if self.modifiers.ctrl && !self.modifiers.alt && !self.modifiers.shift && is_reserved_key(self.key) {
            return false;
        }
        !self.modifiers.mac_cmd
    }
}

fn is_allowed_key(key: Key) -> bool {
    matches!(
        key,
        Key::A
            | Key::B
            | Key::C
            | Key::D
            | Key::E
            | Key::F
            | Key::G
            | Key::H
            | Key::I
            | Key::J
            | Key::K
            | Key::L
            | Key::M
            | Key::N
            | Key::O
            | Key::P
            | Key::Q
            | Key::R
            | Key::S
            | Key::T
            | Key::U
            | Key::V
            | Key::W
            | Key::X
            | Key::Y
            | Key::Z
            | Key::Num0
            | Key::Num1
            | Key::Num2
            | Key::Num3
            | Key::Num4
            | Key::Num5
            | Key::Num6
            | Key::Num7
            | Key::Num8
            | Key::Num9
            | Key::Space
            | Key::Colon
            | Key::Comma
            | Key::Backslash
            | Key::Slash
            | Key::Pipe
            | Key::Questionmark
            | Key::Exclamationmark
            | Key::OpenBracket
            | Key::CloseBracket
            | Key::OpenCurlyBracket
            | Key::CloseCurlyBracket
            | Key::Backtick
            | Key::Minus
            | Key::Period
            | Key::Plus
            | Key::Equals
            | Key::Semicolon
            | Key::Quote
    )
}

fn is_reserved_key(key: Key) -> bool {
    matches!(
        key,
        Key::Q | Key::W | Key::R | Key::L | Key::T | Key::C | Key::V | Key::X | Key::Z | Key::A | Key::Y | Key::Slash
    )
}

/// What the key recorder saw.
pub enum Capture {
    /// Esc: keep the current binding.
    Cancel,
    /// A valid combination.
    Chord(Chord),
    /// An unmodified, unsupported, or reserved combination.
    Invalid,
}

/// Consume key events while a shortcut is being recorded.
pub fn capture(input: &mut InputState) -> Option<Capture> {
    capture_events(&mut input.events)
}

fn capture_events(events: &mut Vec<Event>) -> Option<Capture> {
    let mut result = None;
    events.retain(|event| match event {
        Event::Key { .. } => {
            if let Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } = event
                && result.is_none()
                && !is_modifier_key(*key)
            {
                result = Some(if *key == Key::Escape {
                    Capture::Cancel
                } else {
                    match Chord::from_press(*modifiers, *key) {
                        Some(chord) => Capture::Chord(chord),
                        None => Capture::Invalid,
                    }
                });
            }
            false
        }
        Event::Text(_) => false,
        Event::Copy | Event::Cut | Event::Paste(_) | Event::PasteImage(_) => {
            if result.is_none() {
                result = Some(Capture::Invalid);
            }
            false
        }
        _ => true,
    });
    result
}

fn is_modifier_key(key: Key) -> bool {
    matches!(
        key,
        Key::ShiftLeft
            | Key::ShiftRight
            | Key::ControlLeft
            | Key::ControlRight
            | Key::AltLeft
            | Key::AltRight
            | Key::SuperLeft
            | Key::SuperRight
    )
}

/// Current chords for every action, with configured overrides applied.
#[derive(Clone)]
pub struct KeyBindings {
    chords: [Chord; ShortcutAction::ALL.len()],
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self {
            chords: ShortcutAction::ALL.map(ShortcutAction::default_chord),
        }
    }
}

impl KeyBindings {
    /// Apply valid configured overrides over the defaults.
    pub fn from_config(overrides: &BTreeMap<String, String>) -> Self {
        if overrides.is_empty() {
            return Self::default();
        }
        let mut chords = ShortcutAction::ALL.map(|action| {
            overrides
                .get(action.config_key())
                .and_then(|text| Chord::parse(text))
                .unwrap_or_else(|| action.default_chord())
        });
        // Resolve the entire map, not one override at a time: swapping two bindings is valid.
        // Restoring a default can expose another collision, but each pass retires an override.
        loop {
            let mut changed = false;
            for (i, action) in ShortcutAction::ALL.into_iter().enumerate() {
                if chords[i] != action.default_chord()
                    && chords
                        .iter()
                        .enumerate()
                        .any(|(j, other)| i != j && *other == chords[i])
                {
                    chords[i] = action.default_chord();
                    changed = true;
                }
            }
            if !changed {
                return Self { chords };
            }
        }
    }

    /// The chord currently assigned to an action.
    pub fn chord(&self, action: ShortcutAction) -> Chord {
        self.chords[action.index()]
    }

    /// Validate uniqueness and replace one action's chord.
    pub fn set_checked(&mut self, action: ShortcutAction, chord: Chord) -> Result<(), &'static str> {
        if !chord.is_allowed() {
            return Err(INVALID_CHORD);
        }
        if ShortcutAction::ALL
            .into_iter()
            .any(|other| other != action && self.chord(other) == chord)
        {
            return Err(INVALID_CHORD);
        }
        self.chords[action.index()] = chord;
        Ok(())
    }

    /// Only chords that differ from the defaults are persisted.
    pub fn overrides(&self) -> BTreeMap<String, String> {
        let mut overrides = BTreeMap::new();
        for action in ShortcutAction::ALL {
            let chord = self.chord(action);
            if chord != action.default_chord() {
                overrides.insert(action.config_key().to_owned(), chord.label());
            }
        }
        overrides
    }
}

/// Consume and report the first exact remappable shortcut pressed this frame.
pub fn take_pressed(
    input: &mut InputState,
    bindings: &KeyBindings,
    actions: &[ShortcutAction],
) -> Option<ShortcutAction> {
    let mut pressed = None;
    input.events.retain(|event| {
        let Event::Key {
            key,
            pressed: true,
            modifiers,
            repeat,
            ..
        } = event
        else {
            return true;
        };
        for &action in actions {
            let chord = bindings.chord(action);
            if *key == chord.key && modifiers.matches_exact(chord.modifiers) {
                if !repeat {
                    pressed.get_or_insert(action);
                }
                return false;
            }
        }
        true
    });
    pressed
}

/// The message shown for unmodified, duplicate, or reserved combinations.
pub const INVALID_CHORD: &str = "Choose a unique modified shortcut. Editing and system shortcuts are reserved.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_round_trips_through_its_label() {
        let bindings = KeyBindings::default();
        for action in ShortcutAction::ALL {
            let chord = bindings.chord(action);
            assert_eq!(Chord::parse(&chord.label()), Some(chord));
        }
        assert_eq!(bindings.chord(ShortcutAction::New).label(), "Ctrl+N");
        assert_eq!(bindings.chord(ShortcutAction::Files).label(), "Alt+1");
        assert_eq!(bindings.chord(ShortcutAction::Workbench).label(), "Ctrl+Alt+B");
    }

    #[test]
    fn menu_and_workbench_remaps_round_trip() {
        let overrides = BTreeMap::from([
            ("menubar".into(), "Alt+B".into()),
            ("workbench".into(), "Ctrl+Shift+B".into()),
        ]);
        let bindings = KeyBindings::from_config(&overrides);
        assert_eq!(bindings.chord(ShortcutAction::Menubar).label(), "Alt+B");
        assert_eq!(bindings.chord(ShortcutAction::Workbench).label(), "Ctrl+Shift+B");
        assert_eq!(bindings.overrides(), overrides);
    }

    #[test]
    fn overrides_only_store_non_defaults() {
        let mut bindings = KeyBindings::default();
        let chord = chord(false, true, false, Key::F);
        bindings.set_checked(ShortcutAction::Files, chord).unwrap();
        let overrides = bindings.overrides();
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides.get("files").map(String::as_str), Some("Alt+F"));
    }

    #[test]
    fn invalid_modifiers_duplicates_and_reserved_combos_are_rejected() {
        let mut bindings = KeyBindings::default();
        assert!(
            bindings
                .set_checked(ShortcutAction::Files, chord(false, false, false, Key::F))
                .is_err()
        );
        assert!(
            bindings
                .set_checked(ShortcutAction::Files, chord(false, false, true, Key::F))
                .is_err()
        );
        assert!(
            bindings
                .set_checked(ShortcutAction::Files, chord(true, false, false, Key::C))
                .is_err()
        );
        assert!(
            bindings
                .set_checked(ShortcutAction::Files, chord(true, false, false, Key::Slash))
                .is_err()
        );
        assert!(
            bindings
                .set_checked(ShortcutAction::Files, chord(true, false, false, Key::Y))
                .is_err()
        );
        assert!(
            bindings
                .set_checked(ShortcutAction::Files, chord(true, false, false, Key::N))
                .is_err()
        );
        assert!(
            bindings
                .set_checked(ShortcutAction::Files, chord(true, false, false, Key::F1))
                .is_err()
        );
        assert_eq!(bindings.chord(ShortcutAction::Files).label(), "Alt+1");
    }

    #[test]
    fn malformed_overrides_cannot_shadow_defaults_but_a_swap_is_valid() {
        for malformed in ["Ctrl+", "Ctrl++K", "Ctrl+Ctrl+B", "Alt+Shift+Shift+X"] {
            assert_eq!(Chord::parse(malformed), None);
        }
        assert_eq!(Chord::parse("Ctrl++"), Some(chord(true, false, false, Key::Plus)));
        let mut overrides = BTreeMap::from([("new".into(), "Ctrl+K".into()), ("switcher".into(), "Ctrl+B".into())]);
        assert!(KeyBindings::from_config(&overrides).overrides().is_empty());
        overrides.insert("switcher".into(), "Ctrl+N".into());
        assert_eq!(KeyBindings::from_config(&overrides).overrides(), overrides);
    }

    #[test]
    fn a_config_override_replaces_the_default() {
        let overrides = BTreeMap::from([("files".to_owned(), "Ctrl+Shift+O".to_owned())]);
        let bindings = KeyBindings::from_config(&overrides);
        assert_eq!(bindings.chord(ShortcutAction::Files).label(), "Ctrl+Shift+O");
        assert_eq!(bindings.chord(ShortcutAction::Git).label(), "Alt+2");
    }

    fn press(key: Key, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn recording_ignores_modifier_presses_and_accepts_the_modified_key() {
        let mut events = vec![
            press(Key::ControlLeft, Modifiers::CTRL),
            press(Key::N, Modifiers::CTRL),
            Event::Text("n".to_owned()),
        ];
        let capture = capture_events(&mut events);
        assert!(matches!(capture, Some(Capture::Chord(Chord { key: Key::N, .. }))));
        assert!(events.is_empty());
    }

    #[test]
    fn recording_escape_cancels_and_unmodified_keys_are_invalid() {
        let mut events = vec![press(Key::Escape, Modifiers::NONE)];
        assert!(matches!(capture_events(&mut events), Some(Capture::Cancel)));
        let mut events = vec![press(Key::N, Modifiers::NONE)];
        assert!(matches!(capture_events(&mut events), Some(Capture::Invalid)));
        let mut events = vec![Event::Copy];
        assert!(matches!(capture_events(&mut events), Some(Capture::Invalid)));
    }

    #[test]
    fn a_held_key_neither_records_nor_leaks_to_the_next_surface() {
        let mut repeat = press(Key::N, Modifiers::CTRL);
        if let Event::Key { repeat, .. } = &mut repeat {
            *repeat = true;
        }
        let mut events = vec![repeat.clone(), press(Key::B, Modifiers::ALT)];
        assert!(matches!(
            capture_events(&mut events),
            Some(Capture::Chord(Chord { key: Key::B, .. }))
        ));
        let mut input = InputState::default();
        input.events = vec![
            press(Key::N, Modifiers::CTRL),
            repeat,
            press(Key::K, Modifiers::CTRL),
            press(Key::A, Modifiers::NONE),
        ];
        assert_eq!(
            take_pressed(&mut input, &KeyBindings::default(), &ShortcutAction::ALL),
            Some(ShortcutAction::New)
        );
        assert_eq!(input.events, [press(Key::A, Modifiers::NONE)]);
    }

    #[test]
    fn matching_requires_exact_modifiers_and_consumes_the_event() {
        let mut input = InputState::default();
        input.events.push(press(Key::N, Modifiers::CTRL));
        assert_eq!(
            take_pressed(&mut input, &KeyBindings::default(), &ShortcutAction::ALL),
            Some(ShortcutAction::New)
        );
        assert!(input.events.is_empty());

        let mut input = InputState::default();
        input.events.push(press(
            Key::N,
            Modifiers {
                command: true,
                ..Modifiers::CTRL
            },
        ));
        assert_eq!(
            take_pressed(&mut input, &KeyBindings::default(), &ShortcutAction::ALL),
            Some(ShortcutAction::New)
        );

        let mut input = InputState::default();
        input.events.push(press(Key::N, Modifiers::CTRL | Modifiers::SHIFT));
        assert_eq!(
            take_pressed(&mut input, &KeyBindings::default(), &ShortcutAction::ALL),
            None
        );

        let mut bindings = KeyBindings::default();
        bindings
            .set_checked(ShortcutAction::Files, chord(true, false, true, Key::N))
            .unwrap();
        let mut input = InputState::default();
        input.events.push(press(Key::N, Modifiers::CTRL | Modifiers::SHIFT));
        assert_eq!(
            take_pressed(&mut input, &bindings, &ShortcutAction::ALL),
            Some(ShortcutAction::Files)
        );
    }
}
