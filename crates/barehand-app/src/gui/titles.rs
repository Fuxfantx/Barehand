//! One small model call after the first reply to give a conversation a short name.

use super::conversation::ConvItem;

pub(crate) const PROMPT: &str = "You name conversations. Given the start of one, reply with a title for it and nothing else: at most six words, in the language the person writes in, without quotes, Markdown or a full stop. Do not call a tool.";
const MAX_TITLE_CHARS: usize = 80;
const ASKED_CHARS: usize = 2_000;
const SAID_CHARS: usize = 1_000;

/// The first non-queued user message and the first non-empty assistant text.
pub(crate) fn first_exchange(items: &[ConvItem]) -> Option<(String, String)> {
    let asked = items.iter().find_map(|item| match item {
        ConvItem::User {
            text, queued: false, ..
        } if !text.trim().is_empty() => Some(text.trim().to_owned()),
        _ => None,
    })?;
    let said = items
        .iter()
        .find_map(|item| match item {
            ConvItem::Assistant { text, .. } if !text.trim().is_empty() => Some(text.trim().to_owned()),
            _ => None,
        })
        .unwrap_or_default();
    Some((asked, said))
}

/// The single user message for the title request. It never includes tools, reasoning or project
/// instructions and clips both sides to the same small windows the reference uses.
pub(crate) fn request_text(asked: &str, said: &str) -> String {
    let asked: String = asked.trim().chars().take(ASKED_CHARS).collect();
    let mut text = format!("The person wrote:\n{asked}");
    if !said.trim().is_empty() {
        let said: String = said.trim().chars().take(SAID_CHARS).collect();
        text.push_str("\n\nThe reply began:\n");
        text.push_str(&said);
    }
    text
}

/// Replace a still-derived title, but never a title the person changed, and never a title from a
/// different generated request.
pub(crate) fn apply(meta: &mut barehand_core::session::SessionMeta, expected_title: &str, title: &str) -> bool {
    if !meta.title_auto || meta.title != expected_title || title.trim().is_empty() {
        return false;
    }
    meta.title = title.to_owned();
    meta.title_auto = false;
    true
}

/// Keep one clean line, unwrap bold/heading/quotes and drop a leading "Title:" label.
pub(crate) fn clean(reply: &str) -> String {
    let Some(mut line) = reply
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_owned())
    else {
        return String::new();
    };
    for _ in 0..2 {
        line = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_matches(|ch| {
                matches!(
                    ch,
                    '*' | '_'
                        | '`'
                        | '"'
                        | '\''
                        | '\u{201c}'
                        | '\u{201d}'
                        | '\u{2018}'
                        | '\u{2019}'
                        | '\u{300c}'
                        | '\u{300d}'
                        | '\u{300e}'
                        | '\u{300f}'
                )
            })
            .trim()
            .to_owned();
        line = strip_title_label(&line).map(str::to_owned).unwrap_or(line);
    }
    let line = line.trim_end_matches(['.', '\u{3002}', '!', '\u{ff01}']).trim();
    line.chars().take(MAX_TITLE_CHARS).collect()
}

fn strip_title_label(line: &str) -> Option<&str> {
    let rest = if let Some(rest) = line.strip_prefix("\u{6807}\u{9898}") {
        rest
    } else if line.len() >= 5 && line.as_bytes()[..5].eq_ignore_ascii_case(b"title") {
        &line[5..]
    } else {
        return None;
    };
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':').or_else(|| rest.strip_prefix('\u{ff1a}'))?;
    Some(rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str, queued: bool) -> ConvItem {
        ConvItem::User {
            text: text.to_owned(),
            images: Vec::new(),
            audio: Vec::new(),
            queued,
            ts: 0.0,
            user_index: 0,
        }
    }

    fn assistant(text: &str) -> ConvItem {
        ConvItem::Assistant {
            text: text.to_owned(),
            ts: 0.0,
            final_reply: false,
        }
    }

    #[test]
    fn titles_are_cleaned_to_one_short_line() {
        assert_eq!(clean("**Title: \"Fix login\"**"), "Fix login");
        assert_eq!(clean("# Fix login."), "Fix login");
        assert_eq!(clean("Title: **Fix login**."), "Fix login**");
        assert_eq!(
            clean("\u{6807}\u{9898}\u{ff1a}\u{4fee}\u{590d}\u{767b}\u{5f55}\u{3002}"),
            "\u{4fee}\u{590d}\u{767b}\u{5f55}"
        );
        assert_eq!(
            clean("  \u{201c}Plan the release\u{201d}\nsecond line"),
            "Plan the release"
        );
        assert_eq!(clean("..."), "");
        assert_eq!(clean(""), "");
        assert_eq!(clean(&"x".repeat(100)), "x".repeat(80));
    }

    #[test]
    fn title_context_uses_the_first_public_exchange() {
        let items = vec![
            user("queued context", true),
            user("first question", false),
            assistant("first answer"),
            user("second question", false),
            assistant("second answer"),
        ];
        let (asked, said) = first_exchange(&items).unwrap();
        assert_eq!(asked, "first question");
        assert_eq!(said, "first answer");
        let text = request_text(&asked, &said);
        assert!(text.starts_with("The person wrote:\nfirst question"));
        assert!(text.ends_with("The reply began:\nfirst answer"));
        let long_asked = "q".repeat(2_500);
        let long_said = "z".repeat(1_500);
        let text = request_text(&long_asked, &long_said);
        assert_eq!(text.matches('q').count(), 2_000);
        assert_eq!(text.matches('z').count(), 1_000);
        assert!(first_exchange(&[user("", false)]).is_none());
    }

    #[test]
    fn generated_titles_do_not_overwrite_manual_names() {
        let mut meta = barehand_core::session::SessionMeta {
            id: "s".into(),
            title: "derived first line".into(),
            title_auto: true,
            ..barehand_core::session::SessionMeta::default()
        };
        assert!(!apply(&mut meta, "another title", "Generated"));
        assert_eq!(meta.title, "derived first line");
        assert!(apply(&mut meta, "derived first line", "Generated"));
        assert_eq!(meta.title, "Generated");
        assert!(!meta.title_auto);
        assert!(!apply(&mut meta, "Generated", "Second name"));

        let mut manual = barehand_core::session::SessionMeta {
            id: "s2".into(),
            title: "My name".into(),
            ..Default::default()
        };
        assert!(!apply(&mut manual, "My name", "Generated"));
        assert_eq!(manual.title, "My name");
    }
}
