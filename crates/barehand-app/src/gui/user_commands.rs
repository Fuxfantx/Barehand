//! Personal Markdown commands expand to messages. Never scan the project for commands.

use std::collections::BTreeMap;
use std::path::Path;

use barehand_core::CancelToken;

const MAX_COMMAND_BYTES: usize = 2 * 1024 * 1024;
const ARGUMENTS: &str = "$ARGUMENTS";

pub(super) struct Command {
    /// Includes the slash, just like an application command.
    pub name: String,
    pub description: String,
    pub body: String,
}

const BUILTINS: &[(&str, &str, &str)] = &[
    (
        "/init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and the conventions and rules that matter here. Keep it short and specific to this repository. If there is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "/review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

pub(super) fn load(dir: &Path, cancel: &CancelToken) -> Vec<Command> {
    let mut found = BTreeMap::new();
    for &(name, description, body) in BUILTINS {
        found.insert(name.to_owned(), (description.to_owned(), body.to_owned()));
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut files: Vec<_> = entries
            .take_while(|_| !cancel.is_cancelled())
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md")))
            .collect();
        files.sort_unstable();
        for file in files {
            if cancel.is_cancelled() {
                return Vec::new();
            }
            let Some(stem) = file.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if !valid_name(stem) {
                continue;
            }
            let mut name = format!("/{stem}");
            name.make_ascii_lowercase();
            if super::slash::lookup(&name).is_some() {
                continue;
            }
            let Ok(bytes) = crate::read_bounded(&file, MAX_COMMAND_BYTES) else {
                // A broken personal override must not silently run a different prompt.
                found.remove(&name);
                continue;
            };
            let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
            found.insert(name, command_parts(&text));
        }
    }
    found
        .into_iter()
        .map(|(name, (description, body))| Command {
            name,
            description,
            body,
        })
        .collect()
}

fn valid_name(name: &str) -> bool {
    name.len() <= 40
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Only a complete, leading front matter block is metadata. Keep Markdown rules
/// and unterminated blocks in the body rather than interpreting their contents.
fn command_parts(text: &str) -> (String, String) {
    let mut lines = text.split_inclusive('\n');
    let header = lines.next().filter(|line| line.trim() == "---").and_then(|first| {
        let mut offset = first.len();
        for line in lines {
            if line.trim() == "---" {
                return Some((&text[first.len()..offset], &text[offset + line.len()..]));
            }
            offset += line.len();
        }
        None
    });
    let (header, body) = header.unwrap_or(("", text));
    let mut description = String::new();
    let mut continuation = false;
    for line in header.lines() {
        if line.starts_with([' ', '\t']) {
            if continuation && !line.trim().is_empty() {
                description.push(' ');
                description.push_str(line.trim());
            }
            continue;
        }
        continuation = false;
        if let Some((key, value)) = line.split_once(':')
            && key.trim() == "description"
        {
            continuation = true;
            let value = value.trim();
            description.clear();
            if !matches!(value, ">" | "|" | ">-" | "|-") {
                description.push_str(value.trim_matches(['"', '\'']));
            }
        }
    }
    let detail = if description.trim().is_empty() {
        first_line(body).unwrap_or_default()
    } else {
        &description
    };
    (crate::compact_chars(detail).take(200).collect(), body.trim().to_owned())
}

#[derive(Debug)]
pub(super) struct TooLarge;

/// Check the expanded size *before* replacing: many placeholders and a large
/// paste can multiply two individually small inputs into gigabytes on the UI thread.
pub(super) fn expand(commands: &[Command], text: &str) -> Result<Option<String>, TooLarge> {
    let text = text.trim();
    let (name, args) = text
        .split_once(char::is_whitespace)
        .map_or((text, ""), |(name, args)| (name, args.trim()));
    let Some(command) = commands.iter().find(|c| c.name.eq_ignore_ascii_case(name)) else {
        return Ok(None);
    };
    let body = command.body.trim();
    let count = body.matches(ARGUMENTS).count();
    let fixed = body.len() - count * ARGUMENTS.len();
    let separator = if count == 0 && !args.is_empty() && !body.is_empty() {
        2
    } else {
        0
    };
    if fixed
        .saturating_add(separator)
        .saturating_add(args.len().saturating_mul(count.max(1)))
        > MAX_COMMAND_BYTES
    {
        return Err(TooLarge);
    }
    let expanded = if count > 0 {
        let mut expanded = body.replace(ARGUMENTS, args);
        expanded.truncate(expanded.trim_end().len());
        let start = expanded.len() - expanded.trim_start().len();
        expanded.drain(..start);
        expanded
    } else if args.is_empty() {
        body.to_owned()
    } else if body.is_empty() {
        args.to_owned()
    } else {
        format!("{body}\n\n{args}")
    };
    Ok(Some(expanded))
}

fn first_line(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.trim_start_matches('#').trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir as scratch;
    use std::fs;

    #[test]
    fn only_a_closed_header_supplies_the_description() {
        let (desc, body) =
            command_parts("---\r\ndescription: >\r\n  one   two\r\n  三\r\nother: ignored\r\n---\r\n# Title\r\ntext");
        assert_eq!(desc, "one two 三");
        assert_eq!(body, "# Title\r\ntext");
        let text = "---\ndescription: not a header";
        assert_eq!(command_parts(text), ("---".into(), text.into()));
        let (desc, _) = command_parts(&"字".repeat(300));
        assert_eq!(desc.chars().count(), 200);
    }

    #[test]
    fn oversized_commands_cannot_shadow_an_error_or_multiply_a_paste() {
        let root = scratch("oversized-command");
        fs::create_dir_all(&root).unwrap();
        fs::File::create(root.join("review.md"))
            .unwrap()
            .set_len(MAX_COMMAND_BYTES as u64 + 1)
            .unwrap();
        fs::write(root.join("big.md"), ARGUMENTS.repeat(4096)).unwrap();
        let commands = load(&root, &CancelToken::new());
        assert!(expand(&commands, "/review").unwrap().is_none());
        assert!(expand(&commands, &format!("/big {}", "x".repeat(513))).is_err());
        assert_eq!(expand(&commands, "/big a").unwrap().unwrap(), "a".repeat(4096));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_the_personal_commands_folder_is_read() {
        let root = scratch("scope");
        let commands = root.join(".barehand").join("commands");
        let project = root.join("project");
        fs::create_dir_all(&commands).unwrap();
        fs::create_dir_all(project.join(".freehand").join("commands")).unwrap();
        fs::create_dir_all(project.join(".barehand").join("commands")).unwrap();
        fs::write(commands.join("personal.md"), "personal body").unwrap();
        fs::write(
            project.join(".freehand").join("commands").join("freehand.md"),
            "project freehand body",
        )
        .unwrap();
        fs::write(
            project.join(".barehand").join("commands").join("local.md"),
            "project barehand body",
        )
        .unwrap();
        let found = load(&commands, &CancelToken::new());
        assert!(found.iter().any(|command| command.name == "/personal"));
        assert!(!found.iter().any(|command| command.name == "/freehand"));
        assert!(!found.iter().any(|command| command.name == "/local"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn files_replace_builtins_and_skip_bad_or_taken_names() {
        let root = scratch("files");
        let home = root.join("home");
        fs::create_dir_all(home.join("commands")).unwrap();
        fs::write(home.join("commands").join("both.md"), "home body").unwrap();
        fs::write(
            home.join("commands").join("review.md"),
            "---\ndescription: custom review\n---\nCustom $ARGUMENTS",
        )
        .unwrap();
        fs::write(home.join("commands").join("Bad Name.md"), "ignored").unwrap();
        fs::write(home.join("commands").join("new.md"), "ignored").unwrap();
        let commands = load(&home.join("commands"), &CancelToken::new());
        let both = commands.iter().find(|command| command.name == "/both").unwrap();
        assert_eq!(both.body, "home body");
        let review = commands.iter().find(|command| command.name == "/review").unwrap();
        assert_eq!(review.description, "custom review");
        assert_eq!(review.body, "Custom $ARGUMENTS");
        assert!(!commands.iter().any(|command| command.name == "/Bad Name"));
        assert!(!commands.iter().any(|command| command.name == "/new"));
        assert!(commands.iter().any(|command| command.name == "/init"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn expansion_fills_or_appends_arguments_and_keeps_builtins() {
        let root = scratch("expand");
        let dir = root.join("commands");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("one.md"),
            "---\ndescription: first line\n---\n# Not the body\n\nAsk $ARGUMENTS now.",
        )
        .unwrap();
        fs::write(dir.join("plain.md"), "Just a prompt").unwrap();
        fs::write(
            dir.join("bom.md"),
            "\u{feff}---\r\ndescription: Windows\r\n---\r\n$ARGUMENTS\r\n  hello\r\n",
        )
        .unwrap();
        let commands = load(&dir, &CancelToken::new());
        assert_eq!(expand(&commands, "/BOM").unwrap().as_deref(), Some("hello"));
        assert_eq!(
            commands
                .iter()
                .find(|command| command.name == "/bom")
                .unwrap()
                .description,
            "Windows"
        );
        let one = commands.iter().find(|command| command.name == "/one").unwrap();
        assert_eq!(one.description, "first line");
        assert_eq!(one.body, "# Not the body\n\nAsk $ARGUMENTS now.");
        assert_eq!(
            expand(&commands, "/one the tests").unwrap().as_deref(),
            Some("# Not the body\n\nAsk the tests now.")
        );
        assert_eq!(
            expand(&commands, "/plain more words").unwrap().as_deref(),
            Some("Just a prompt\n\nmore words")
        );
        assert_eq!(expand(&commands, "/plain").unwrap().as_deref(), Some("Just a prompt"));
        assert!(expand(&commands, "/missing").unwrap().is_none());
        assert_eq!(
            expand(&commands, "/init add tests").unwrap().unwrap(),
            "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and the conventions and rules that matter here. Keep it short and specific to this repository. If there is an AGENTS.md already, improve it rather than starting over.\n\nadd tests"
        );
        let _ = fs::remove_dir_all(root);
    }
}
