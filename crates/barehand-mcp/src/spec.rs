//! Config-level helpers shared by the settings editor and the client.

use std::collections::BTreeMap;

/// Expand `${NAME}` from the process environment. An unset name becomes empty, matching FreeHand.
pub fn expand(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some(end) = tail.find('}') else {
            out.push_str("${");
            rest = tail;
            continue;
        };
        let name = &tail[..end];
        let valid = !name.is_empty()
            && name
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
            && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if valid {
            if let Ok(found) = std::env::var(name) {
                out.push_str(&found);
            }
        } else {
            out.push_str("${");
            out.push_str(name);
            out.push('}');
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Split one command line into the program and its arguments.
///
/// Whitespace separates arguments; single or double quotes group; a backslash is literal except
/// before a quote, so Windows paths stay intact.
pub fn parse_command_line(text: &str) -> Result<(String, Vec<String>), String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else if ch == '\\' && chars.peek().is_some_and(|next| *next == active) {
                    current.push(chars.next().unwrap_or(active));
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if started {
                        parts.push(std::mem::take(&mut current));
                        started = false;
                    }
                } else if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    started = true;
                } else if ch == '\\' && chars.peek().is_some_and(|next| *next == '"') {
                    current.push(chars.next().unwrap_or('"'));
                    started = true;
                } else {
                    current.push(ch);
                    started = true;
                }
            }
        }
    }
    if let Some(active) = quote {
        return Err(format!("The command line has an unclosed {active} quote."));
    }
    if started {
        parts.push(current);
    }
    let mut parts = parts.into_iter();
    let Some(command) = parts.next() else {
        return Err("The command line is empty.".to_owned());
    };
    Ok((command, parts.collect()))
}

/// Parse `NAME=VALUE` lines, for an environment or headers editor.
pub fn parse_pairs(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut pairs = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            return Err(format!("`{line}` is not NAME=VALUE."));
        };
        if name.trim().is_empty() {
            return Err(format!("`{line}` has an empty name."));
        }
        pairs.insert(name.trim().to_owned(), value.trim().to_owned());
    }
    Ok(pairs)
}

/// Render a command and its arguments for the settings editor.
pub fn format_command_line(command: &str, args: &[String]) -> String {
    let mut line = quote_display(command);
    for arg in args {
        line.push(' ');
        line.push_str(&quote_display(arg));
    }
    line
}

/// Render pairs as one `NAME=VALUE` per line, for the settings editor.
pub fn format_pairs(pairs: &BTreeMap<String, String>) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn quote_display(arg: &str) -> String {
    if arg.is_empty() || arg.contains([' ', '\t', '"']) {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_owned()
    }
}

/// A server name is letters, digits, `_`, `.` and `-`, starting with a letter or digit.
pub fn is_valid_server_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphanumeric()) && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines_keep_windows_paths_and_group_quotes() {
        let (command, args) =
            parse_command_line(r#"npx -y @modelcontextprotocol/server-filesystem "C:\My Work" plain"#).unwrap();
        assert_eq!(command, "npx");
        assert_eq!(
            args,
            vec!["-y", "@modelcontextprotocol/server-filesystem", r"C:\My Work", "plain"]
        );
        assert!(parse_command_line("npx 'unclosed").is_err());
        assert!(parse_command_line("  ").is_err());
    }

    #[test]
    fn pairs_are_trimmed_and_bad_lines_are_named() {
        let pairs = parse_pairs(" A = 1 \n\nB=two=three").unwrap();
        assert_eq!(pairs.get("A").map(String::as_str), Some("1"));
        assert_eq!(pairs.get("B").map(String::as_str), Some("two=three"));
        assert!(parse_pairs("NO_EQUALS").is_err());
        assert_eq!(
            format_command_line("npx", &["-y".into(), "C:\\My Work".into()]),
            r#"npx -y "C:\My Work""#
        );
        assert_eq!(format_pairs(&pairs), "A=1\nB=two=three");
    }

    #[test]
    fn expansion_reads_the_environment_and_leaves_malformed_names_alone() {
        let path = std::env::var("PATH").unwrap_or_default();
        assert_eq!(expand("x${PATH}"), format!("x{path}"));
        assert_eq!(expand("${SURELY_MISSING_BAREHAND_MCP_TEST}"), "");
        assert_eq!(expand("${1BAD} and ${also bad}"), "${1BAD} and ${also bad}");
    }

    #[test]
    fn server_names_are_boring() {
        assert!(is_valid_server_name("files"));
        assert!(is_valid_server_name("a.b-c_1"));
        assert!(!is_valid_server_name(""));
        assert!(!is_valid_server_name("-bad"));
        assert!(!is_valid_server_name("has space"));
    }
}
