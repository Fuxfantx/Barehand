//! Bounded title prompts and guarded title updates.

use barehand_core::config::AutoTitles;
use barehand_core::journal::JournalReader;
use barehand_core::session::{JournalEvent, SessionMeta, TitleSource};

pub(crate) const PROMPT: &str = "You name conversations. Given a conversation excerpt, reply with a title for it and nothing else: at most six words, in the language the person writes in, without quotes, Markdown or a full stop. Do not call a tool.";
const MAX_TITLE_CHARS: usize = 80;
const ASKED_CHARS: usize = 2_000;
const SAID_CHARS: usize = 1_000;

pub(super) fn eligible(source: TitleSource, mode: AutoTitles) -> bool {
    match mode {
        AutoTitles::Off => false,
        AutoTitles::FirstMessage => source == TitleSource::Fallback,
        AutoTitles::PerMessage => source != TitleSource::Manual,
    }
}

pub(super) fn excerpt(text: &str) -> &str {
    let text = text.trim();
    &text[..text.char_indices().nth(ASKED_CHARS).map_or(text.len(), |(i, _)| i)]
}

pub(super) fn latest(current: &str, input: &str) -> Option<String> {
    let input = excerpt(input);
    if input.is_empty() {
        return None;
    }
    let current = excerpt(current);
    Some(if input == current {
        format!("The person wrote:\n{input}")
    } else {
        format!("Current conversation title:\n{current}\n\nThe person now wrote:\n{input}")
    })
}

/// Read only through the first public exchange. Never construct UI rows for the rest of the log.
pub(crate) fn request_text(path: &std::path::Path) -> Option<String> {
    let mut asked = None;
    let mut said = String::new();
    JournalReader::open(path).visit(|event| {
        match event {
            JournalEvent::User {
                text, queued: false, ..
            } => {
                if asked.is_some() {
                    return false;
                }
                asked = Some(excerpt(&text).to_owned());
            }
            JournalEvent::Assistant { text, .. } if asked.is_some() => {
                said.extend(text.trim().chars().take(SAID_CHARS));
            }
            _ => {}
        }
        said.is_empty()
    });
    let asked = asked?;
    if asked.is_empty() {
        return None;
    }
    let mut request = String::with_capacity(asked.len() + said.len() + 40);
    request.push_str("The person wrote:\n");
    request.push_str(&asked);
    if !said.is_empty() {
        request.push_str("\n\nThe reply began:\n");
        request.push_str(&said);
    }
    Some(request)
}

/// Compare again inside the metadata writer: another window can rename the session.
pub(super) fn apply(meta: &mut SessionMeta, expected: &str, title: &str) -> bool {
    if meta.title_source == TitleSource::Manual
        || meta.title != expected
        || title.trim().is_empty()
        || (meta.title_source == TitleSource::Generated && meta.title == title)
    {
        return false;
    }
    title.clone_into(&mut meta.title);
    meta.title_source = TitleSource::Generated;
    true
}

/// Keep one clean line, unwrap bold/heading/quotes and drop a leading "Title:" label.
pub(crate) fn clean(reply: &str) -> String {
    let Some(mut line) = reply.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return String::new();
    };
    for _ in 0..2 {
        line = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_end_matches(['.', '。', '!', '！'])
            .trim_end()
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
            .trim();
        line = strip_title_label(line).unwrap_or(line);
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

    fn user(text: &str, queued: bool) -> JournalEvent {
        JournalEvent::User {
            text: text.to_owned(),
            images: Vec::new(),
            audio: Vec::new(),
            queued,
            ts: 0.0,
        }
    }

    fn assistant(text: &str) -> JournalEvent {
        JournalEvent::Assistant {
            text: text.to_owned(),
            ts: 0.0,
        }
    }

    #[test]
    fn titles_are_cleaned_to_one_short_line() {
        assert_eq!(clean("**Title: \"Fix login\"**"), "Fix login");
        assert_eq!(clean("# Fix login."), "Fix login");
        assert_eq!(clean("Title: **Fix login**."), "Fix login");
        assert_eq!(clean("标题：“工作区恢复”。"), "工作区恢复");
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
        let fixture = crate::test_support::TempSession::new();
        let path = fixture.files.journal();
        let read = |items: &[JournalEvent]| {
            std::fs::write(&path, serde_json::to_vec(items).unwrap()).unwrap();
            request_text(&path)
        };
        let items = vec![
            user("queued context", true),
            JournalEvent::Note {
                text: "not part of the exchange".into(),
                ts: 0.0,
            },
            assistant("  "),
            user("first question", false),
            assistant("first answer"),
            user("second question", false),
            assistant("second answer"),
        ];
        let text = read(&items).unwrap();
        assert_eq!(
            text,
            "The person wrote:\nfirst question\n\nThe reply began:\nfirst answer"
        );
        let long_asked = "q".repeat(2_500);
        let long_said = "z".repeat(1_500);
        let text = read(&[user(&long_asked, false), assistant(&long_said)]).unwrap();
        assert_eq!(text.matches('q').count(), 2_000);
        assert_eq!(text.matches('z').count(), 1_000);
        assert!(read(&[user("", false)]).is_none());
        assert_eq!(read(&[user(" hello ", false)]).unwrap(), "The person wrote:\nhello");
    }

    #[test]
    fn each_mode_uses_only_eligible_titles_and_a_bounded_current_message() {
        for source in [TitleSource::Fallback, TitleSource::Generated, TitleSource::Manual] {
            assert!(!eligible(source, AutoTitles::Off));
            assert_eq!(
                eligible(source, AutoTitles::FirstMessage),
                source == TitleSource::Fallback
            );
            assert_eq!(eligible(source, AutoTitles::PerMessage), source != TitleSource::Manual);
        }
        assert!(latest("prior", "  ").is_none());
        let prompt = latest("prior", &"北".repeat(5000)).unwrap();
        assert!(prompt.contains("prior"));
        assert_eq!(prompt.matches('北').count(), ASKED_CHARS);
    }

    #[test]
    fn generated_titles_do_not_overwrite_manual_names() {
        let mut meta = barehand_core::session::SessionMeta {
            id: "s".into(),
            title: "derived first line".into(),
            title_source: TitleSource::Fallback,
            ..barehand_core::session::SessionMeta::default()
        };
        assert!(!apply(&mut meta, "another title", "Generated"));
        assert_eq!(meta.title, "derived first line");
        assert!(apply(&mut meta, "derived first line", "Generated"));
        assert_eq!(meta.title, "Generated");
        assert_eq!(meta.title_source, TitleSource::Generated);
        assert!(!eligible(meta.title_source, AutoTitles::FirstMessage));
        assert!(eligible(meta.title_source, AutoTitles::PerMessage));
        assert!(apply(&mut meta, "Generated", "Second name"));
        assert!(meta.rename("Second name", 1.0));
        assert!(!eligible(meta.title_source, AutoTitles::PerMessage));
        assert!(!apply(&mut meta, "Second name", "Stale"));

        let mut manual = barehand_core::session::SessionMeta {
            id: "s2".into(),
            title: "My name".into(),
            ..Default::default()
        };
        assert!(!apply(&mut manual, "My name", "Generated"));
        assert_eq!(manual.title, "My name");
    }
}
