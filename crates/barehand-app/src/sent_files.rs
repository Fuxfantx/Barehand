//! Standalone absolute file paths in sent messages, shown as file pills the way FreeHand does.

use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentFile {
    pub name: String,
    pub path: PathBuf,
}

/// Pull paragraphs that consist only of absolute file paths out of a sent message.
///
/// The message text is not changed on disk; this is only for display. Prose, code blocks and
/// indented code keep their paths verbatim.
pub fn split_message_files(text: &str) -> (String, Vec<SentFile>) {
    let mut parts = split_blank_line_chunks(text);
    let mut fence: Option<(char, usize)> = None;
    let mut files = Vec::new();
    for index in (0..parts.len()).step_by(2) {
        let in_code = fence.is_some();
        for line in parts[index].lines() {
            scan_fence(&mut fence, line);
        }
        if in_code || fence.is_some() || has_indented_code(&parts[index]) {
            continue;
        }
        let Some(found) = extract_files(&parts[index]) else {
            continue;
        };
        files.extend(found);
        parts[index].clear();
        if index > 0 {
            parts[index - 1].clear();
        } else if index + 1 < parts.len() {
            parts[index + 1].clear();
        }
    }
    if files.is_empty() {
        return (text.to_owned(), files);
    }
    (parts.concat().trim().to_owned(), files)
}

/// Split on blank lines the way the reference's `split(/(\r?\n[ \t]*\r?\n)/)` does.
fn split_blank_line_chunks(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        let first = if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            2
        } else if bytes[index] == b'\n' {
            1
        } else {
            index += 1;
            continue;
        };
        let mut next = index + first;
        while matches!(bytes.get(next), Some(b' ' | b'\t')) {
            next += 1;
        }
        let second = if bytes.get(next) == Some(&b'\r') && bytes.get(next + 1) == Some(&b'\n') {
            2
        } else if bytes.get(next) == Some(&b'\n') {
            1
        } else {
            index += 1;
            continue;
        };
        parts.push(text[start..index].to_owned());
        parts.push(text[index..next + second].to_owned());
        index = next + second;
        start = index;
    }
    parts.push(text[start..].to_owned());
    parts
}

fn has_indented_code(block: &str) -> bool {
    block
        .lines()
        .any(|line| line.starts_with("    ") || line.starts_with('\t'))
}

fn scan_fence(fence: &mut Option<(char, usize)>, raw_line: &str) {
    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let spaces = line.chars().take_while(|ch| *ch == ' ').count();
    if spaces > 3 {
        return;
    }
    let rest = &line[spaces..];
    let Some(marker) = rest.chars().next().filter(|ch| *ch == '`' || *ch == '~') else {
        return;
    };
    let run = rest.chars().take_while(|ch| *ch == marker).count();
    if run < 3 {
        return;
    }
    let trailing = &rest[run..];
    match *fence {
        None => *fence = Some((marker, run)),
        Some((open, open_len)) if marker == open && run >= open_len && trailing.trim().is_empty() => {
            *fence = None;
        }
        Some(_) => {}
    }
}

fn extract_files(block: &str) -> Option<Vec<SentFile>> {
    let mut rest = block.trim();
    if rest.is_empty() {
        return None;
    }
    let mut files = Vec::new();
    while !rest.is_empty() {
        if rest.starts_with('"') {
            let mut escaped = false;
            let mut close = None;
            for (index, ch) in rest.char_indices().skip(1) {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    close = Some(index);
                    break;
                }
            }
            let close = close?;
            let consumed = close + 1;
            if let Some(next) = rest[consumed..].chars().next()
                && !next.is_whitespace()
            {
                return None;
            }
            let path: String = serde_json::from_str(&rest[..consumed]).ok()?;
            files.push(message_file(&path, true)?);
            rest = rest[consumed..].trim_start();
        } else {
            let end = rest
                .find(char::is_whitespace)
                .unwrap_or(rest.len());
            let token = &rest[..end];
            if token.chars().any(|ch| {
                matches!(ch, '"' | '\'' | '`' | '|' | '<' | '>' | ';' | '$') || ch.is_control()
            }) {
                return None;
            }
            files.push(message_file(token, false)?);
            rest = rest[end..].trim_start();
        }
    }
    if files.is_empty() { None } else { Some(files) }
}

fn message_file(token: &str, quoted: bool) -> Option<SentFile> {
    if token.chars().any(char::is_control) || !is_absolute_message_path(token) {
        return None;
    }
    if !quoted
        && token
            .chars()
            .any(|ch| matches!(ch, '"' | '\'' | '`' | '|' | '<' | '>' | ';' | '$'))
    {
        return None;
    }
    let name = token.rsplit(['/', '\\']).next()?;
    if name.is_empty() {
        return None;
    }
    let (_stem, extension) = name.rsplit_once('.')?;
    if extension.is_empty()
        || extension.len() > 12
        || !extension.chars().all(|ch| ch.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(SentFile {
        name: name.to_owned(),
        path: PathBuf::from(token),
    })
}

fn is_absolute_message_path(token: &str) -> bool {
    if token.starts_with('/') {
        return !token.starts_with("//");
    }
    let bytes = token.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    if let Some(rest) = token.strip_prefix("\\\\") {
        let mut parts = rest.splitn(3, '\\');
        return parts.next().is_some_and(|server| !server.is_empty())
            && parts.next().is_some_and(|share| !share.is_empty())
            && parts.next().is_some();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_file_only_paragraphs_and_keeps_prose() {
        let (text, files) =
            split_message_files("hello\n\nC:\\work\\report.pdf\n\nC:\\work\\notes.txt");
        assert_eq!(text, "hello");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "report.pdf");
        assert_eq!(files[1].path, PathBuf::from("C:\\work\\notes.txt"));
    }

    #[test]
    fn quoted_paths_may_contain_spaces() {
        let (text, files) =
            split_message_files("look\n\n\"C:\\\\Program Files\\\\notes.txt\"");
        assert_eq!(text, "look");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "notes.txt");
        assert_eq!(files[0].path, PathBuf::from("C:\\Program Files\\notes.txt"));
    }

    #[test]
    fn prose_and_code_keep_their_paths_verbatim() {
        let prose = "read C:\\work\\report.pdf first";
        assert_eq!(split_message_files(prose), (prose.to_owned(), Vec::new()));
        let code = "```\nC:\\work\\report.pdf\n```";
        assert_eq!(split_message_files(code), (code.to_owned(), Vec::new()));
        let indented = "    C:\\work\\report.pdf";
        assert_eq!(
            split_message_files(indented),
            (indented.to_owned(), Vec::new())
        );
    }

    #[test]
    fn rejects_relative_and_extensionless_paths() {
        let relative = "work\\report.pdf";
        assert_eq!(
            split_message_files(relative),
            (relative.to_owned(), Vec::new())
        );
        let no_extension = "C:\\work\\report";
        assert_eq!(
            split_message_files(no_extension),
            (no_extension.to_owned(), Vec::new())
        );
    }
}
