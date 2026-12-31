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
/// Single and double quotes group words. Before a delimiter a pair of backslashes
/// represents one literal slash and an odd trailing slash escapes the quote.
pub fn parse_command_line(text: &str) -> Result<(String, Vec<String>), String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote = None;
    let mut slashes = 0;
    for ch in text.chars() {
        if ch == '\\' {
            slashes += 1;
            started = true;
            continue;
        }
        let delimiter = ch == quote.unwrap_or('"');
        let escaped = delimiter && slashes % 2 == 1;
        current.extend(std::iter::repeat_n('\\', if delimiter { slashes / 2 } else { slashes }));
        slashes = 0;
        if quote.is_none() && ch.is_whitespace() {
            if started {
                parts.push(std::mem::take(&mut current));
                started = false;
            }
            continue;
        }
        started = true;
        if !escaped && quote == Some(ch) {
            quote = None;
        } else if !escaped && quote.is_none() && matches!(ch, '"' | '\'') {
            quote = Some(ch);
        } else {
            current.push(ch);
        }
    }
    current.extend(std::iter::repeat_n('\\', slashes));
    if let Some(active) = quote {
        return Err(format!("The command line has an unclosed {active} quote."));
    }
    if started {
        parts.push(current);
    }
    let mut parts = parts.into_iter();
    let Some(command) = parts.next().filter(|name| !name.trim().is_empty()) else {
        return Err("The command line is empty.".to_owned());
    };
    Ok((command, parts.collect()))
}

/// Parse `NAME=VALUE` lines, for an environment or headers editor.
pub fn parse_pairs(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut pairs = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            return Err(format!("Line {} is not NAME=VALUE.", index + 1));
        };
        if name.trim().is_empty() {
            return Err(format!("Line {} has an empty name.", index + 1));
        }
        if pairs.insert(name.trim().to_owned(), value.trim().to_owned()).is_some() {
            return Err(format!("Line {} repeats an earlier name.", index + 1));
        }
    }
    Ok(pairs)
}

/// Render a command and its arguments for the settings editor.
pub fn format_command_line(command: &str, args: &[String]) -> String {
    let mut line = String::new();
    push_argument(&mut line, command);
    for arg in args {
        line.push(' ');
        push_argument(&mut line, arg);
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

fn push_argument(line: &mut String, arg: &str) {
    if !arg.is_empty() && !arg.contains(['"', '\'']) && !arg.contains(char::is_whitespace) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '"' {
            line.extend(std::iter::repeat_n('\\', slashes + 1));
        }
        line.push(ch);
        slashes = if ch == '\\' { slashes + 1 } else { 0 };
    }
    line.extend(std::iter::repeat_n('\\', slashes));
    line.push('"');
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
    fn editor_round_trips_empty_args_quotes_and_trailing_windows_separators() {
        let command = r"C:\O'Brien\My Server.exe";
        let args = [
            "",
            "a'b",
            r"C:\My Work\",
            r"\\host\path\",
            r#"a\\"b"#,
            "a\u{3000}b",
            "\"",
            "\\",
        ]
        .map(String::from);
        let line = format_command_line(command, &args);
        assert_eq!(parse_command_line(&line).unwrap(), (command.to_owned(), args.to_vec()));
        assert!(parse_command_line(r#""" arg"#).is_err());
    }

    #[test]
    fn pairs_are_trimmed_and_errors_do_not_echo_values() {
        let pairs = parse_pairs(" A = 1 \n\nB=two=three").unwrap();
        assert_eq!(pairs.get("A").map(String::as_str), Some("1"));
        assert_eq!(pairs.get("B").map(String::as_str), Some("two=three"));
        for line in ["private", "=private", "A=1\nA=private"] {
            assert!(!parse_pairs(line).unwrap_err().contains("private"));
        }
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
