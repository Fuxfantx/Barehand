//! Slash commands that are messages: the person's own Markdown files in `~/.barehand/commands`
//! plus the reference's `/init` and `/review`. They only write text for the model; nothing is
//! executed and project folders are never scanned.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Command {
    pub name: String,
    pub description: String,
    pub body: String,
}

const BUILTINS: &[(&str, &str, &str)] = &[
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and the conventions and rules that matter here. Keep it short and specific to this repository. If there is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

/// Load built-in message commands and the `.md` files in the personal commands folder. App slash
/// commands in `taken` are never replaced; a file command may replace `/init` or `/review`.
pub(crate) fn load(dir: &Path, taken: &[&str], cancel: &barehand_core::CancelToken) -> Vec<Command> {
    let mut found: BTreeMap<String, Command> = BTreeMap::new();
    for (name, description, body) in BUILTINS {
        if !taken.contains(name) {
            found.insert(
                (*name).to_owned(),
                Command {
                    name: (*name).to_owned(),
                    description: (*description).to_owned(),
                    body: (*body).to_owned(),
                },
            );
        }
    }
    if let Ok(entries) = fs::read_dir(dir) {
        let mut files: Vec<PathBuf> = entries
            .take_while(|_| !cancel.is_cancelled())
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
            })
            .collect();
        files.sort();
        for file in files {
            if cancel.is_cancelled() {
                break;
            }
            let Some(name) = file
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_ascii_lowercase)
            else {
                continue;
            };
            if !valid_name(&name) || taken.contains(&name.as_str()) {
                continue;
            }
            let Ok(bytes) = fs::read(&file) else {
                continue;
            };
            let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
            let body = without_front_matter(&text);
            let description = front_matter(&text)
                .remove("description")
                .filter(|description| !description.trim().is_empty())
                .or_else(|| first_line(&body).map(str::to_owned))
                .unwrap_or_default();
            let description: String = description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(200)
                .collect();
            found.insert(
                name.clone(),
                Command {
                    name,
                    description,
                    body,
                },
            );
        }
    }
    found.into_values().collect()
}

/// Replace the `$ARGUMENTS` placeholder or append the arguments to the command body.
pub(crate) fn expand(commands: &[Command], text: &str) -> Option<String> {
    let text = text.trim();
    let mut parts = text.splitn(2, char::is_whitespace);
    let head = parts.next()?;
    let args = parts.next().unwrap_or("").trim();
    let name = head.strip_prefix('/')?;
    let body = commands
        .iter()
        .find(|command| command.name.eq_ignore_ascii_case(name))?
        .body
        .trim();
    if body.contains("$ARGUMENTS") {
        let mut expanded = body.replace("$ARGUMENTS", args);
        expanded.truncate(expanded.trim_end().len());
        let start = expanded.len() - expanded.trim_start().len();
        expanded.drain(..start);
        Some(expanded)
    } else if args.is_empty() {
        Some(body.to_owned())
    } else if body.is_empty() {
        Some(args.to_owned())
    } else {
        Some(format!("{body}\n\n{args}"))
    }
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && name.chars().count() <= 40
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn front_matter(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return out;
    }
    let mut key: Option<String> = None;
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some(current) = key.as_ref()
            && (line.starts_with(' ') || line.starts_with('\t'))
        {
            let value = out.entry(current.clone()).or_default();
            if !value.is_empty() {
                value.push(' ');
            }
            value.push_str(line.trim());
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            key = None;
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name.starts_with('#') {
            key = None;
            continue;
        }
        let value = value.trim();
        let value = if matches!(value, ">" | "|" | ">-" | "|-") {
            String::new()
        } else {
            value
                .trim_matches(|ch| ch == '"' || ch == '\'')
                .to_owned()
        };
        out.insert(name.to_owned(), value);
        key = Some(name.to_owned());
    }
    out
}

fn without_front_matter(text: &str) -> String {
    let mut lines = text.lines();
    if lines.next().map(str::trim) == Some("---") && lines.any(|line| line.trim() == "---") {
        let mut body = String::from(lines.next().unwrap_or_default());
        for line in lines {
            body.push('\n');
            body.push_str(line);
        }
        return body;
    }
    text.to_owned()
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

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "barehand-commands-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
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
        let found = load(&commands, &[], &barehand_core::CancelToken::new());
        assert!(found.iter().any(|command| command.name == "personal"));
        assert!(!found.iter().any(|command| command.name == "freehand"));
        assert!(!found.iter().any(|command| command.name == "local"));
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
        let commands = load(&home.join("commands"), &["new"], &barehand_core::CancelToken::new());
        let both = commands.iter().find(|command| command.name == "both").unwrap();
        assert_eq!(both.body, "home body");
        let review = commands.iter().find(|command| command.name == "review").unwrap();
        assert_eq!(review.description, "custom review");
        assert_eq!(review.body, "Custom $ARGUMENTS");
        assert!(!commands.iter().any(|command| command.name == "Bad Name"));
        assert!(!commands.iter().any(|command| command.name == "new"));
        assert!(commands.iter().any(|command| command.name == "init"));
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
        let commands = load(&dir, &["new"], &barehand_core::CancelToken::new());
        assert_eq!(expand(&commands, "/BOM").as_deref(), Some("hello"));
        assert_eq!(
            commands
                .iter()
                .find(|command| command.name == "bom")
                .unwrap()
                .description,
            "Windows"
        );
        let one = commands.iter().find(|command| command.name == "one").unwrap();
        assert_eq!(one.description, "first line");
        assert_eq!(one.body, "# Not the body\n\nAsk $ARGUMENTS now.");
        assert_eq!(
            expand(&commands, "/one the tests").as_deref(),
            Some("# Not the body\n\nAsk the tests now.")
        );
        assert_eq!(
            expand(&commands, "/plain more words").as_deref(),
            Some("Just a prompt\n\nmore words")
        );
        assert_eq!(expand(&commands, "/plain").as_deref(), Some("Just a prompt"));
        assert!(expand(&commands, "/missing").is_none());
        assert_eq!(
            expand(&commands, "/init add tests").unwrap(),
            "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and the conventions and rules that matter here. Keep it short and specific to this repository. If there is an AGENTS.md already, improve it rather than starting over.\n\nadd tests"
        );
        let _ = fs::remove_dir_all(root);
    }
}
