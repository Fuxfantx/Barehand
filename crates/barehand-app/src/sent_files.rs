//! Standalone absolute file paths in sent messages, shown as file pills the way FreeHand does.

use crate::math_render::CodeFence;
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
    let mut body = String::with_capacity(text.len());
    let mut fence = CodeFence::default();
    let mut files = Vec::new();
    for (separator, block) in paragraphs(text) {
        let mut code = false;
        for line in block.lines() {
            // Always advance the fence, even if an earlier line was already code.
            code |= fence.scan_line(line) || line.starts_with("    ") || line.trim_start_matches(' ').starts_with('\t');
        }
        if code || !extract_files(block, &mut files) {
            body.push_str(separator);
            body.push_str(block);
        }
    }
    if !files.is_empty() {
        // Match the reference's trim after removing file paragraphs, without a second copy.
        body.truncate(body.trim_end().len());
        let leading = body.len() - body.trim_start().len();
        body.drain(..leading);
    }
    (body, files)
}

/// Borrow each paragraph and its preceding `\r?\n[ \t]*\r?\n` separator, including the
/// empty final paragraph after a trailing separator. Removing a file drops its separator too.
fn paragraphs(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut next = Some(("", text));
    std::iter::from_fn(move || {
        let (separator, text) = next.take()?;
        for (at, _) in text.match_indices('\n') {
            let after = text[at + 1..].trim_start_matches([' ', '\t']);
            let Some(rest) = after.strip_prefix("\r\n").or_else(|| after.strip_prefix('\n')) else {
                continue;
            };
            let block = text[..at].strip_suffix('\r').unwrap_or(&text[..at]);
            next = Some((&text[block.len()..text.len() - rest.len()], rest));
            return Some((separator, block));
        }
        Some((separator, text))
    })
}

fn extract_files(block: &str, files: &mut Vec<SentFile>) -> bool {
    let start = files.len();
    let mut rest = block.trim();
    while !rest.is_empty() {
        let Some((file, tail)) = take_file(rest) else {
            // A mixed paragraph is prose, even if it starts with a valid path.
            files.truncate(start);
            return false;
        };
        files.push(file);
        rest = tail.trim_start();
    }
    files.len() > start
}

fn take_file(text: &str) -> Option<(SentFile, &str)> {
    if text.starts_with('"') {
        // Let the JSON decoder find the closing quote as well as unescape the path.
        let mut quoted = serde_json::Deserializer::from_str(text).into_iter::<String>();
        let path = quoted.next()?.ok()?;
        let tail = &text[quoted.byte_offset()..];
        if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
            return None;
        }
        Some((message_file(&path, true)?, tail))
    } else {
        let end = text.find(char::is_whitespace).unwrap_or(text.len());
        Some((message_file(&text[..end], false)?, &text[end..]))
    }
}

pub(crate) fn needs_quotes(token: &str) -> bool {
    token
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | '|' | '<' | '>' | ';' | '$'))
}

fn message_file(token: &str, quoted: bool) -> Option<SentFile> {
    if !is_absolute_message_path(token) || token.chars().any(char::is_control) || (!quoted && needs_quotes(token)) {
        return None;
    }
    let name = token.rsplit(['/', '\\']).next()?;
    if name.is_empty() {
        return None;
    }
    let (_stem, extension) = name.rsplit_once('.')?;
    if extension.is_empty() || extension.len() > 12 || !extension.chars().all(|ch| ch.is_ascii_alphanumeric()) {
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
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') {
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
        let (text, files) = split_message_files("hello\n\nC:\\work\\report.pdf\n\nC:\\work\\notes.txt");
        assert_eq!(text, "hello");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "report.pdf");
        assert_eq!(files[1].path, PathBuf::from("C:\\work\\notes.txt"));
    }

    #[test]
    fn quoted_paths_may_contain_spaces() {
        let (text, files) = split_message_files("look\n\n\"C:\\\\Program Files\\\\notes.txt\"");
        assert_eq!(text, "look");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "notes.txt");
        assert_eq!(files[0].path, PathBuf::from("C:\\Program Files\\notes.txt"));
    }

    #[test]
    fn borrowed_paragraphs_preserve_mixed_separators_and_trailing_empty_text() {
        let prose = "\r\n \t\r\n甲\r\n乙\n\n\n\n尾\n\t\r\n";
        assert_eq!(split_message_files(prose), (prose.to_owned(), Vec::new()));
        let source = "/first.pdf\r\n \t\r\n甲\n\n/a.txt /b.txt\r\n\r\n/c.txt\n \r\n乙\n\n/last.pdf";
        let (body, files) = split_message_files(source);
        assert_eq!(body, "甲\n \r\n乙");
        assert_eq!(
            files.iter().map(|file| file.name.as_str()).collect::<Vec<_>>(),
            ["first.pdf", "a.txt", "b.txt", "c.txt", "last.pdf"]
        );
    }

    #[test]
    fn quoted_tokens_must_end_at_whitespace_and_prose_rolls_back_the_whole_paragraph() {
        let mixed = [
            r#"/partial.txt "/a.pdf"suffix"#,
            r#""/a.pdf""/b.pdf""#,
            r#""/bad\q.pdf""#,
            r#""/bad\npath.pdf""#,
            "/a.txt /b.txt and prose",
            "/tmp/$raw.txt",
        ]
        .join("\n\n");
        let source =
            format!("/first.pdf\n\n{mixed}\n\n\"/a\\\"b.pdf\"\t\"C:\\\\工作\\\\$x.txt\" \\\\host\\share\\end.pdf");
        let (body, files) = split_message_files(&source);
        assert_eq!(body, mixed);
        assert_eq!(
            files.iter().map(|file| file.name.as_str()).collect::<Vec<_>>(),
            ["first.pdf", "a\"b.pdf", "$x.txt", "end.pdf"]
        );
    }

    #[test]
    fn attachment_detection_tracks_fence_state_across_blank_lines() {
        let fenced = "   ````rust\r\n\r\n/in.txt\r\n\r\n```\r\n~~~~\r\n```` tail\r\n\r\n/also-in.pdf\r\n\r\n  ````` ";
        let (body, files) = split_message_files(&format!("{fenced}\r\n\r\n/out.txt"));
        assert_eq!(body, fenced.trim());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "out.txt");
        let (body, files) = split_message_files("```bad`info\n\n/out.txt");
        assert_eq!(body, "```bad`info");
        assert_eq!(files.len(), 1);
        for protected in [" ~~~lang`ok\n\n/in.pdf", " \t/in.pdf", "    /in.pdf"] {
            assert_eq!(split_message_files(protected), (protected.to_owned(), Vec::new()));
        }
    }

    #[test]
    fn prose_and_code_keep_their_paths_verbatim() {
        let prose = "read C:\\work\\report.pdf first";
        assert_eq!(split_message_files(prose), (prose.to_owned(), Vec::new()));
        let code = "```\nC:\\work\\report.pdf\n```";
        assert_eq!(split_message_files(code), (code.to_owned(), Vec::new()));
        let indented = "    C:\\work\\report.pdf";
        assert_eq!(split_message_files(indented), (indented.to_owned(), Vec::new()));
    }

    #[test]
    fn rejects_relative_and_extensionless_paths() {
        let relative = "work\\report.pdf";
        assert_eq!(split_message_files(relative), (relative.to_owned(), Vec::new()));
        let no_extension = "C:\\work\\report";
        assert_eq!(split_message_files(no_extension), (no_extension.to_owned(), Vec::new()));
    }
}
