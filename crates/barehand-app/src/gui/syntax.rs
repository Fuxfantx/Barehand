//! A small language-aware lexer for fenced code blocks.
//!
//! It follows the reference highlighter's shape: per-language keyword sets, line and block
//! comments, strings, numbers, function calls and type-like names. Unknown languages and very long
//! blocks are left plain. Spans borrow the source line; only the owned conversions allocate.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyntaxKind {
    Plain,
    Comment,
    String,
    Number,
    Keyword,
    Function,
    Type,
    Punctuation,
}

#[rustfmt::skip]
const PYTHON: &[&str] = &["False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield"];
#[rustfmt::skip]
const JAVASCRIPT: &[&str] = &["async", "await", "break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do", "else", "export", "extends", "false", "finally", "for", "from", "function", "get", "if", "import", "in", "instanceof", "let", "new", "null", "of", "return", "set", "static", "super", "switch", "this", "throw", "true", "try", "typeof", "undefined", "var", "void", "while", "with", "yield"];
#[rustfmt::skip]
const TYPESCRIPT: &[&str] = &["abstract", "any", "as", "asserts", "boolean", "constructor", "declare", "enum", "implements", "infer", "interface", "is", "keyof", "module", "namespace", "never", "number", "override", "private", "protected", "public", "readonly", "require", "satisfies", "string", "symbol", "type", "unknown", "using"];
#[rustfmt::skip]
const BASH: &[&str] = &["alias", "break", "case", "continue", "coproc", "declare", "do", "done", "elif", "else", "esac", "eval", "exec", "export", "fi", "for", "function", "if", "in", "local", "readonly", "return", "select", "set", "shift", "source", "then", "time", "trap", "unalias", "unset", "until", "while"];
#[rustfmt::skip]
const C: &[&str] = &["auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else", "enum", "extern", "float", "for", "goto", "if", "inline", "int", "long", "register", "restrict", "return", "short", "signed", "sizeof", "static", "struct", "switch", "typedef", "union", "unsigned", "void", "volatile", "while"];
#[rustfmt::skip]
const CPP: &[&str] = &["alignas", "alignof", "and", "asm", "bool", "catch", "class", "concept", "consteval", "constexpr", "constinit", "decltype", "delete", "explicit", "export", "false", "friend", "mutable", "namespace", "new", "noexcept", "not", "nullptr", "operator", "or", "private", "protected", "public", "requires", "static_assert", "template", "this", "thread_local", "throw", "true", "try", "typename", "using", "virtual", "wchar_t"];
#[rustfmt::skip]
const JAVA: &[&str] = &["abstract", "assert", "boolean", "break", "byte", "case", "catch", "char", "class", "const", "continue", "default", "do", "double", "else", "enum", "extends", "false", "final", "finally", "float", "for", "if", "implements", "import", "instanceof", "int", "interface", "long", "native", "new", "null", "package", "private", "protected", "public", "record", "return", "sealed", "short", "static", "strictfp", "super", "switch", "synchronized", "this", "throw", "throws", "transient", "true", "try", "var", "void", "volatile", "while"];
#[rustfmt::skip]
const CSHARP: &[&str] = &["abstract", "as", "async", "await", "base", "bool", "break", "byte", "case", "catch", "char", "checked", "class", "const", "continue", "decimal", "default", "delegate", "do", "double", "else", "enum", "event", "explicit", "extern", "false", "finally", "fixed", "float", "for", "foreach", "get", "if", "implicit", "in", "int", "interface", "internal", "is", "lock", "long", "namespace", "new", "null", "object", "operator", "out", "override", "params", "private", "protected", "public", "readonly", "record", "ref", "return", "sbyte", "sealed", "set", "short", "sizeof", "stackalloc", "static", "string", "struct", "switch", "this", "throw", "true", "try", "typeof", "uint", "ulong", "unchecked", "unsafe", "ushort", "using", "var", "virtual", "void", "volatile", "while", "yield"];
#[rustfmt::skip]
const GO: &[&str] = &["break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "false", "for", "func", "go", "goto", "if", "import", "interface", "iota", "map", "nil", "package", "range", "return", "select", "struct", "switch", "true", "type", "var"];
#[rustfmt::skip]
const RUST: &[&str] = &["Self", "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while"];
#[rustfmt::skip]
const RUBY: &[&str] = &["alias", "and", "begin", "break", "case", "class", "def", "defined", "do", "else", "elsif", "end", "ensure", "false", "for", "if", "in", "module", "next", "nil", "not", "or", "redo", "rescue", "retry", "return", "self", "super", "then", "true", "undef", "unless", "until", "when", "while", "yield"];
#[rustfmt::skip]
const SWIFT: &[&str] = &["actor", "any", "as", "associatedtype", "async", "await", "break", "case", "catch", "class", "continue", "default", "defer", "deinit", "do", "else", "enum", "extension", "fallthrough", "false", "fileprivate", "for", "func", "guard", "if", "import", "in", "init", "inout", "internal", "is", "let", "nil", "open", "operator", "private", "protocol", "public", "repeat", "rethrows", "return", "self", "some", "static", "struct", "subscript", "super", "switch", "throw", "throws", "true", "try", "typealias", "var", "where", "while"];
#[rustfmt::skip]
const KOTLIN: &[&str] = &["abstract", "actual", "annotation", "as", "break", "by", "catch", "class", "companion", "const", "constructor", "continue", "crossinline", "data", "delegate", "do", "dynamic", "else", "enum", "expect", "external", "false", "field", "final", "finally", "for", "fun", "get", "if", "import", "in", "infix", "init", "inline", "inner", "interface", "internal", "is", "lateinit", "noinline", "null", "object", "open", "operator", "out", "override", "package", "private", "protected", "public", "reified", "return", "sealed", "set", "super", "suspend", "tailrec", "this", "throw", "true", "try", "typealias", "val", "var", "when", "while"];
#[rustfmt::skip]
const SQL: &[&str] = &["all", "alter", "and", "as", "asc", "begin", "between", "by", "case", "commit", "constraint", "create", "cross", "default", "delete", "desc", "distinct", "drop", "else", "end", "exists", "explain", "false", "foreign", "from", "full", "group", "having", "ilike", "in", "index", "inner", "insert", "into", "is", "join", "key", "left", "like", "limit", "not", "null", "offset", "on", "or", "order", "outer", "over", "partition", "primary", "recursive", "references", "returning", "right", "rollback", "select", "set", "table", "then", "true", "union", "update", "values", "view", "when", "where", "with"];
#[rustfmt::skip]
const LUA: &[&str] = &["and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while"];
#[rustfmt::skip]
const R_WORDS: &[&str] = &["FALSE", "Inf", "NA", "NULL", "NaN", "TRUE", "break", "else", "for", "function", "if", "in", "next", "repeat", "while"];
#[rustfmt::skip]
const PHP: &[&str] = &["abstract", "and", "array", "as", "break", "callable", "case", "catch", "class", "clone", "const", "continue", "declare", "default", "die", "do", "echo", "else", "elseif", "empty", "endfor", "endforeach", "endif", "endwhile", "eval", "exit", "extends", "false", "final", "finally", "fn", "for", "foreach", "function", "global", "goto", "if", "implements", "include", "instanceof", "interface", "isset", "list", "namespace", "new", "null", "or", "print", "private", "protected", "public", "require", "return", "static", "switch", "throw", "trait", "true", "try", "unset", "use", "var", "while", "xor", "yield"];
#[rustfmt::skip]
const DOCKERFILE: &[&str] = &["ADD", "ARG", "CMD", "COPY", "ENTRYPOINT", "ENV", "EXPOSE", "FROM", "HEALTHCHECK", "LABEL", "MAINTAINER", "ONBUILD", "RUN", "SHELL", "STOPSIGNAL", "USER", "VOLUME", "WORKDIR"];
#[rustfmt::skip]
const MAKE: &[&str] = &["define", "else", "endef", "endif", "export", "ifdef", "ifeq", "ifndef", "ifneq", "include", "override", "private", "unexport", "vpath"];
#[rustfmt::skip]
const JSON: &[&str] = &["false", "null", "true"];
#[rustfmt::skip]
const YAML: &[&str] = &["false", "no", "null", "off", "on", "true", "yes"];
#[rustfmt::skip]
const TOML: &[&str] = &["false", "true"];
#[rustfmt::skip]
const INI: &[&str] = &["false", "true"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    Python,
    Javascript,
    Typescript,
    Bash,
    C,
    Cpp,
    Java,
    Csharp,
    Go,
    Rust,
    Ruby,
    Swift,
    Kotlin,
    Sql,
    Lua,
    R,
    Php,
    Dockerfile,
    Make,
    Css,
    Json,
    Jsonc,
    Yaml,
    Toml,
    Ini,
    Markup,
    Latex,
    Bibtex,
}

impl Language {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let mut lower = [0u8; 32];
        if raw.len() > lower.len() || !raw.is_ascii() {
            return None;
        }
        for (out, byte) in lower.iter_mut().zip(raw.bytes()) {
            *out = byte.to_ascii_lowercase();
        }
        Some(match std::str::from_utf8(&lower[..raw.len()]).ok()? {
            "py" | "python" | "python3" => Self::Python,
            "js" | "javascript" | "node" | "nodejs" | "jsx" => Self::Javascript,
            "ts" | "typescript" | "tsx" => Self::Typescript,
            "sh" | "shell" | "zsh" | "bash" => Self::Bash,
            "c" | "h" => Self::C,
            "cpp" | "cxx" | "c++" | "cc" => Self::Cpp,
            "java" => Self::Java,
            "cs" | "c#" | "csharp" => Self::Csharp,
            "go" | "golang" => Self::Go,
            "rs" | "rust" => Self::Rust,
            "rb" | "ruby" => Self::Ruby,
            "swift" => Self::Swift,
            "kt" | "kotlin" => Self::Kotlin,
            "sql" => Self::Sql,
            "lua" => Self::Lua,
            "r" | "rscript" => Self::R,
            "php" => Self::Php,
            "docker" | "dockerfile" => Self::Dockerfile,
            "make" | "makefile" => Self::Make,
            "css" | "scss" | "less" => Self::Css,
            "json" => Self::Json,
            "jsonc" => Self::Jsonc,
            "yaml" | "yml" => Self::Yaml,
            "toml" => Self::Toml,
            "ini" | "conf" => Self::Ini,
            "html" | "xml" | "svg" | "markup" | "vue" | "svelte" => Self::Markup,
            "tex" | "latex" => Self::Latex,
            "bib" | "bibtex" => Self::Bibtex,
            _ => return None,
        })
    }

    fn keyword_words(self) -> (&'static [&'static str], bool) {
        match self {
            Self::Python => (PYTHON, false),
            Self::Javascript => (JAVASCRIPT, false),
            Self::Typescript => (TYPESCRIPT, false),
            Self::Bash => (BASH, false),
            Self::C => (C, false),
            Self::Cpp => (CPP, false),
            Self::Java => (JAVA, false),
            Self::Csharp => (CSHARP, false),
            Self::Go => (GO, false),
            Self::Rust => (RUST, false),
            Self::Ruby => (RUBY, false),
            Self::Swift => (SWIFT, false),
            Self::Kotlin => (KOTLIN, false),
            Self::Sql => (SQL, true),
            Self::Lua => (LUA, false),
            Self::R => (R_WORDS, false),
            Self::Php => (PHP, false),
            Self::Dockerfile => (DOCKERFILE, false),
            Self::Make => (MAKE, false),
            Self::Css => (&[], false),
            Self::Json | Self::Jsonc => (JSON, false),
            Self::Yaml => (YAML, true),
            Self::Toml => (TOML, false),
            Self::Ini => (INI, false),
            Self::Markup | Self::Latex | Self::Bibtex => (&[], false),
        }
    }

    fn is_keyword(self, word: &str) -> bool {
        let (words, insensitive) = self.keyword_words();
        let contains = |words: &[&str]| {
            if insensitive {
                words
                    .binary_search_by(|known| {
                        known
                            .bytes()
                            .map(|b| b.to_ascii_lowercase())
                            .cmp(word.bytes().map(|b| b.to_ascii_lowercase()))
                    })
                    .is_ok()
            } else {
                words.binary_search(&word).is_ok()
            }
        };
        contains(words) || (self == Self::Typescript && contains(JAVASCRIPT)) || (self == Self::Cpp && contains(C))
    }

    fn data_language(self) -> bool {
        matches!(self, Self::Json | Self::Jsonc | Self::Yaml | Self::Toml | Self::Ini)
    }

    fn key_colon(self) -> bool {
        self.data_language()
    }

    fn backtick(self) -> bool {
        matches!(self, Self::Javascript | Self::Typescript | Self::Bash | Self::Go)
    }

    fn identifier_dash(self) -> bool {
        matches!(self, Self::Css | Self::Yaml | Self::Toml | Self::Ini)
    }

    fn dollar_identifier(self) -> bool {
        matches!(self, Self::Javascript | Self::Typescript)
    }

    fn comment_style(self) -> CommentStyle {
        match self {
            Self::Python
            | Self::Bash
            | Self::Ruby
            | Self::R
            | Self::Yaml
            | Self::Toml
            | Self::Ini
            | Self::Make
            | Self::Dockerfile => CommentStyle::Hash,
            Self::Sql => CommentStyle::Sql,
            Self::Lua => CommentStyle::Lua,
            Self::Css => CommentStyle::Css,
            Self::Markup => CommentStyle::Markup,
            Self::Latex | Self::Bibtex => CommentStyle::Latex,
            Self::Json => CommentStyle::None,
            _ => CommentStyle::C,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommentStyle {
    C,
    Hash,
    Sql,
    Lua,
    Css,
    Markup,
    Latex,
    None,
}

#[derive(Default, Clone, Copy)]
pub(crate) struct LexState {
    pub(crate) block_end: Option<&'static str>,
    pub(crate) in_tag: bool,
    pub(crate) expect_tag: bool,
}

/// The lexer for a fenced block, or `None` when the block stays plain (unknown language or too
/// long to tokenise).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Highlighter(Language);

impl Highlighter {
    pub(crate) fn new(lang: &str, code: &str) -> Option<Self> {
        let language = Language::parse(lang)?;
        (code.len() <= LONGEST_HIGHLIGHTED).then_some(Self(language))
    }

    /// Append the UTF-8 byte lengths of one line's spans. `state` carries
    /// an unterminated block comment or markup tag into the next line.
    pub(crate) fn spans(
        &self,
        line: &str,
        state: &mut LexState,
        spans: &mut Vec<(u32, SyntaxKind)>,
    ) {
        if self.0 == Language::Markup {
            lex_markup(line, state, spans)
        } else {
            lex_line(line, self.0, state, spans)
        }
    }
}

/// Longer blocks are not tokenised at all.
const LONGEST_HIGHLIGHTED: usize = 60_000;

#[cfg(test)]
pub(crate) fn highlight_lines(code: &str, lang: &str) -> Vec<Vec<(String, SyntaxKind)>> {
    let mut state = LexState::default();
    match Highlighter::new(lang, code) {
        Some(highlighter) => code
            .split('\n')
            .map(|line| {
                let mut spans = Vec::new();
                highlighter.spans(line, &mut state, &mut spans);
                text_lines(line, spans)
            })
            .collect(),
        None => plain_lines(code),
    }
}

#[cfg(test)]
fn plain_lines(code: &str) -> Vec<Vec<(String, SyntaxKind)>> {
    code.split('\n')
        .map(|line| {
            if line.is_empty() {
                Vec::new()
            } else {
                vec![(line.to_owned(), SyntaxKind::Plain)]
            }
        })
        .collect()
}

// Count bytes once, when the lexer already knows each disjoint span. This
// needs neither a per-token String nor a repeated walk from the line start.
fn push_range(
    spans: &mut Vec<(u32, SyntaxKind)>,
    kind: SyntaxKind,
    chars: &[char],
    start: usize,
    end: usize,
) {
    if start >= end {
        return;
    }
    let bytes: usize = chars[start..end].iter().map(|ch| ch.len_utf8()).sum();
    spans.push((bytes as u32, kind));
}

// The owned tokens of one line, rebuilt from the spans and the text pieces in line order. Adjacent
// spans of one kind merge across the separator they spanned, which is what the old lexer did.
#[cfg(test)]
fn text_lines(mut line: &str, spans: Vec<(u32, SyntaxKind)>) -> Vec<(String, SyntaxKind)> {
    let mut out: Vec<(String, SyntaxKind)> = Vec::with_capacity(spans.len());
    for (bytes, kind) in spans {
        let (text, rest) = line.split_at(bytes as usize);
        line = rest;
        match out.last_mut() {
            Some((last, last_kind)) if *last_kind == kind => last.push_str(text),
            _ => out.push((text.into(), kind)),
        }
    }
    assert!(line.is_empty());
    out
}

fn slice(chars: &[char], start: usize, end: usize) -> String {
    chars[start.min(chars.len())..end.min(chars.len())].iter().collect()
}

// All lexer markers are ASCII: do not allocate a Vec<char> for every test.
fn starts_with(chars: &[char], at: usize, pattern: &str) -> bool {
    chars.get(at..at.saturating_add(pattern.len())).is_some_and(|slice| {
        slice
            .iter()
            .zip(pattern.bytes())
            .all(|(&ch, byte)| ch == char::from(byte))
    })
}

fn find_pattern(chars: &[char], from: usize, pattern: &str) -> Option<usize> {
    if pattern.is_empty() || from > chars.len() {
        return None;
    }
    chars[from..]
        .windows(pattern.len())
        .position(|window| {
            window
                .iter()
                .zip(pattern.bytes())
                .all(|(&ch, byte)| ch == char::from(byte))
        })
        .map(|at| from + at)
}

fn next_nonspace(chars: &[char], mut at: usize) -> Option<char> {
    while at < chars.len() {
        if !chars[at].is_whitespace() {
            return Some(chars[at]);
        }
        at += 1;
    }
    None
}

fn looks_like_type(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase()
        && word.chars().all(|ch| ch.is_ascii_alphanumeric())
        && word.chars().any(|ch| ch.is_ascii_lowercase())
}

fn is_identifier_start(ch: char, language: Language) -> bool {
    ch.is_alphabetic()
        || ch == '_'
        || (language.dollar_identifier() && ch == '$')
        || (language == Language::Bibtex && ch == '@')
}

fn is_identifier_continue(ch: char, language: Language) -> bool {
    ch.is_alphanumeric()
        || ch == '_'
        || (language.dollar_identifier() && ch == '$')
        || (language.identifier_dash() && ch == '-')
}

fn flush_plain(
    spans: &mut Vec<(u32, SyntaxKind)>,
    chars: &[char],
    start: &mut usize,
    end: usize,
) {
    if *start < end {
        push_range(spans, SyntaxKind::Plain, chars, *start, end);
    }
    *start = end;
}

fn lex_line(
    line: &str,
    language: Language,
    state: &mut LexState,
    spans: &mut Vec<(u32, SyntaxKind)>,
) {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut plain_start = 0;
    let style = language.comment_style();

    while i < chars.len() {
        if let Some(end) = state.block_end {
            if let Some(at) = find_pattern(&chars, i, end) {
                flush_plain(spans, &chars, &mut plain_start, i);
                push_range(spans, SyntaxKind::Comment, &chars, i, at + end.len());
                i = at + end.len();
                plain_start = i;
                state.block_end = None;
                continue;
            }
            flush_plain(spans, &chars, &mut plain_start, i);
            push_range(spans, SyntaxKind::Comment, &chars, i, chars.len());
            plain_start = chars.len();
            break;
        }

        let ch = chars[i];
        let comment_start = match style {
            CommentStyle::C => starts_with(&chars, i, "//") || starts_with(&chars, i, "/*"),
            CommentStyle::Hash => ch == '#',
            CommentStyle::Sql => starts_with(&chars, i, "--") || starts_with(&chars, i, "/*"),
            CommentStyle::Lua => starts_with(&chars, i, "--") || starts_with(&chars, i, "--[["),
            CommentStyle::Css => starts_with(&chars, i, "/*"),
            CommentStyle::Latex => ch == '%',
            CommentStyle::Markup | CommentStyle::None => false,
        };
        if comment_start {
            flush_plain(spans, &chars, &mut plain_start, i);
            let (line_comment, block) = match style {
                CommentStyle::C => (
                    starts_with(&chars, i, "//"),
                    starts_with(&chars, i, "/*").then_some("*/"),
                ),
                CommentStyle::Hash => (true, None),
                CommentStyle::Sql => (
                    starts_with(&chars, i, "--"),
                    starts_with(&chars, i, "/*").then_some("*/"),
                ),
                CommentStyle::Lua => (
                    starts_with(&chars, i, "--") && !starts_with(&chars, i, "--[["),
                    starts_with(&chars, i, "--[[").then_some("]]"),
                ),
                CommentStyle::Css => (false, Some("*/")),
                CommentStyle::Latex => (true, None),
                CommentStyle::Markup | CommentStyle::None => (false, None),
            };
            if let Some(end) = block {
                if let Some(at) = find_pattern(&chars, i + 2, end) {
                    push_range(spans, SyntaxKind::Comment, &chars, i, at + end.len());
                    i = at + end.len();
                } else {
                    push_range(spans, SyntaxKind::Comment, &chars, i, chars.len());
                    state.block_end = Some(end);
                    i = chars.len();
                }
            } else if line_comment {
                push_range(spans, SyntaxKind::Comment, &chars, i, chars.len());
                i = chars.len();
            }
            plain_start = i;
            continue;
        }

        if language == Language::Latex && ch == '\\' {
            flush_plain(spans, &chars, &mut plain_start, i);
            let start = i;
            i += 1;
            if i < chars.len() && chars[i].is_alphabetic() {
                while i < chars.len() && chars[i].is_alphabetic() {
                    i += 1;
                }
            } else if i < chars.len() {
                i += 1;
            }
            push_range(spans, SyntaxKind::Keyword, &chars, start, i);
            plain_start = i;
            continue;
        }

        let quote_ok = ch == '"' || ch == '\'' || (ch == '`' && language.backtick());
        if quote_ok {
            flush_plain(spans, &chars, &mut plain_start, i);
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i = (i + 2).min(chars.len());
                    continue;
                }
                if chars[i] == ch {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let key = language.key_colon()
                && matches!(
                    next_nonspace(&chars, i),
                    Some(':') | Some('=') if language != Language::Json
                )
                || (language == Language::Json && next_nonspace(&chars, i) == Some(':'));
            push_range(
                spans,
                if key { SyntaxKind::Type } else { SyntaxKind::String },
                &chars,
                start,
                i,
            );
            plain_start = i;
            continue;
        }

        if matches!(language, Language::Bash | Language::Php | Language::Make) && ch == '$' {
            flush_plain(spans, &chars, &mut plain_start, i);
            let start = i;
            i += 1;
            if i < chars.len() && (chars[i] == '{' || chars[i] == '(') {
                let close = if chars[i] == '{' { '}' } else { ')' };
                i += 1;
                while i < chars.len() && chars[i] != close {
                    i += 1;
                }
                if i < chars.len() {
                    i += 1;
                }
            } else {
                while i < chars.len()
                    && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '@' | '#' | '?' | '$' | '*' | '!' | '-'))
                {
                    i += 1;
                }
            }
            push_range(spans, SyntaxKind::Type, &chars, start, i);
            plain_start = i;
            continue;
        }

        if language == Language::Python && ch == '@' {
            flush_plain(spans, &chars, &mut plain_start, i);
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.') {
                i += 1;
            }
            push_range(spans, SyntaxKind::Type, &chars, start, i);
            plain_start = i;
            continue;
        }

        if language == Language::Css && ch == '#' {
            flush_plain(spans, &chars, &mut plain_start, i);
            let start = i;
            i += 1;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            push_range(spans, SyntaxKind::Number, &chars, start, i);
            plain_start = i;
            continue;
        }

        if is_identifier_start(ch, language) && !(language == Language::Bibtex && ch == '@') {
            flush_plain(spans, &chars, &mut plain_start, i);
            let start = i;
            i += 1;
            while i < chars.len() && is_identifier_continue(chars[i], language) {
                i += 1;
            }
            let word = slice(&chars, start, i);
            let keyword = language.is_keyword(&word);
            let kind = if language == Language::Bibtex && ch == '@' {
                SyntaxKind::Keyword
            } else if (language.data_language()
                && !matches!(language, Language::Json)
                && matches!(next_nonspace(&chars, i), Some(':') | Some('=')))
                || (language == Language::Css && next_nonspace(&chars, i) == Some(':'))
            {
                SyntaxKind::Type
            } else if keyword {
                SyntaxKind::Keyword
            } else if language.data_language() {
                SyntaxKind::Plain
            } else if next_nonspace(&chars, i) == Some('(') {
                SyntaxKind::Function
            } else if looks_like_type(&word) {
                SyntaxKind::Type
            } else {
                SyntaxKind::Plain
            };
            push_range(spans, kind, &chars, start, i);
            plain_start = i;
            continue;
        }

        if language == Language::Bibtex && ch == '@' {
            flush_plain(spans, &chars, &mut plain_start, i);
            let start = i;
            i += 1;
            while i < chars.len() && chars[i].is_alphabetic() {
                i += 1;
            }
            push_range(spans, SyntaxKind::Keyword, &chars, start, i);
            plain_start = i;
            continue;
        }

        if ch.is_ascii_digit() {
            flush_plain(spans, &chars, &mut plain_start, i);
            let start = i;
            if ch == '0' && i + 1 < chars.len() && matches!(chars[i + 1], 'x' | 'X' | 'b' | 'B' | 'o' | 'O') {
                i += 2;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
            } else {
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                    i += 1;
                }
                if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                    i += 1;
                    while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                        i += 1;
                    }
                }
                if i < chars.len() && matches!(chars[i], 'e' | 'E') {
                    let mut exponent = i + 1;
                    if exponent < chars.len() && matches!(chars[exponent], '+' | '-') {
                        exponent += 1;
                    }
                    if exponent < chars.len() && chars[exponent].is_ascii_digit() {
                        i = exponent + 1;
                        while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                            i += 1;
                        }
                    }
                }
            }
            let before = chars[..start].iter().rev().find(|ch| !ch.is_whitespace());
            push_range(
                spans,
                if before.is_some_and(|ch| ch.is_alphabetic() || *ch == '_') {
                    SyntaxKind::Plain
                } else {
                    SyntaxKind::Number
                },
                &chars,
                start,
                i,
            );
            plain_start = i;
            continue;
        }

        i += 1;
    }
    flush_plain(spans, &chars, &mut plain_start, chars.len());
}

fn lex_markup(
    line: &str,
    state: &mut LexState,
    spans: &mut Vec<(u32, SyntaxKind)>,
) {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if let Some(end) = state.block_end {
            if let Some(at) = find_pattern(&chars, i, end) {
                push_range(spans, SyntaxKind::Comment, &chars, i, at + end.len());
                i = at + end.len();
                state.block_end = None;
                continue;
            }
            push_range(spans, SyntaxKind::Comment, &chars, i, chars.len());
            break;
        }
        if starts_with(&chars, i, "<!--") {
            if let Some(at) = find_pattern(&chars, i + 4, "-->") {
                push_range(spans, SyntaxKind::Comment, &chars, i, at + 3);
                i = at + 3;
            } else {
                push_range(spans, SyntaxKind::Comment, &chars, i, chars.len());
                state.block_end = Some("-->");
                break;
            }
            continue;
        }
        let ch = chars[i];
        if state.in_tag {
            if ch == '>' {
                push_range(spans, SyntaxKind::Punctuation, &chars, i, i + 1);
                state.in_tag = false;
                state.expect_tag = false;
                i += 1;
                continue;
            }
            if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '>' {
                push_range(spans, SyntaxKind::Punctuation, &chars, i, i + 2);
                state.in_tag = false;
                state.expect_tag = false;
                i += 2;
                continue;
            }
            if ch.is_whitespace() {
                let start = i;
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
                push_range(spans, SyntaxKind::Plain, &chars, start, i);
                continue;
            }
            if ch == '"' || ch == '\'' {
                let start = i;
                i += 1;
                while i < chars.len() {
                    if chars[i] == ch {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                push_range(spans, SyntaxKind::String, &chars, start, i);
                continue;
            }
            if ch.is_alphabetic() || matches!(ch, '_' | '-' | ':' | '.') {
                let start = i;
                i += 1;
                while i < chars.len() && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '-' | ':' | '.')) {
                    i += 1;
                }
                let kind = if state.expect_tag {
                    state.expect_tag = false;
                    SyntaxKind::Keyword
                } else {
                    SyntaxKind::Type
                };
                // The attribute name is its own span; punctuation stays transparent to it.
                push_range(spans, kind, &chars, start, i);
                continue;
            }
            push_range(
                spans,
                if ch.is_ascii_punctuation() {
                    SyntaxKind::Punctuation
                } else {
                    SyntaxKind::Plain
                },
                &chars,
                i,
                i + 1,
            );
            i += 1;
            continue;
        }
        if ch == '<' {
            if i + 1 < chars.len() && chars[i + 1] == '/' {
                push_range(spans, SyntaxKind::Punctuation, &chars, i, i + 2);
                i += 2;
            } else {
                push_range(spans, SyntaxKind::Punctuation, &chars, i, i + 1);
                i += 1;
            }
            state.in_tag = true;
            state.expect_tag = true;
            continue;
        }
        if ch == '&' {
            let start = i;
            i += 1;
            while i < chars.len() && chars[i] != ';' && i - start < 12 {
                i += 1;
            }
            if i < chars.len() && chars[i] == ';' {
                i += 1;
            }
            push_range(spans, SyntaxKind::Number, &chars, start, i);
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i] != '<' && chars[i] != '&' {
            i += 1;
        }
        push_range(spans, SyntaxKind::Plain, &chars, start, i);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The original owner-based lexer, kept verbatim as the reference of the borrowed one.
    #[allow(clippy::if_same_then_else, clippy::collapsible_if)]
    fn reference_push_span(spans: &mut Vec<(String, SyntaxKind)>, kind: SyntaxKind, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some((last, last_kind)) = spans.last_mut()
            && *last_kind == kind
        {
            last.push_str(&text);
            return;
        }
        spans.push((text, kind));
    }

    fn reference_push_range(
        spans: &mut Vec<(String, SyntaxKind)>,
        kind: SyntaxKind,
        chars: &[char],
        start: usize,
        end: usize,
    ) {
        if start >= end {
            return;
        }
        let text = &chars[start..end];
        if let Some((last, last_kind)) = spans.last_mut()
            && *last_kind == kind
        {
            last.extend(text.iter());
        } else {
            spans.push((text.iter().collect(), kind));
        }
    }

    fn slice(chars: &[char], start: usize, end: usize) -> String {
        chars[start.min(chars.len())..end.min(chars.len())].iter().collect()
    }

    fn starts_with(chars: &[char], at: usize, pattern: &str) -> bool {
        chars.get(at..at.saturating_add(pattern.len())).is_some_and(|slice| {
            slice
                .iter()
                .zip(pattern.bytes())
                .all(|(&ch, byte)| ch == char::from(byte))
        })
    }

    fn find_pattern(chars: &[char], from: usize, pattern: &str) -> Option<usize> {
        if pattern.is_empty() || from > chars.len() {
            return None;
        }
        chars[from..]
            .windows(pattern.len())
            .position(|window| {
                window
                    .iter()
                    .zip(pattern.bytes())
                    .all(|(&ch, byte)| ch == char::from(byte))
            })
            .map(|at| from + at)
    }

    fn next_nonspace(chars: &[char], mut at: usize) -> Option<char> {
        while at < chars.len() {
            if !chars[at].is_whitespace() {
                return Some(chars[at]);
            }
            at += 1;
        }
        None
    }

    fn looks_like_type(word: &str) -> bool {
        let mut chars = word.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        first.is_ascii_uppercase()
            && word.chars().all(|ch| ch.is_ascii_alphanumeric())
            && word.chars().any(|ch| ch.is_ascii_lowercase())
    }

    fn is_identifier_start(ch: char, language: Language) -> bool {
        ch.is_alphabetic()
            || ch == '_'
            || (language.dollar_identifier() && ch == '$')
            || (language == Language::Bibtex && ch == '@')
    }

    fn is_identifier_continue(ch: char, language: Language) -> bool {
        ch.is_alphanumeric()
            || ch == '_'
            || (language.dollar_identifier() && ch == '$')
            || (language.identifier_dash() && ch == '-')
    }

    fn reference_lex_line(line: &str, language: Language, state: &mut LexState) -> Vec<(String, SyntaxKind)> {
        let chars: Vec<char> = line.chars().collect();
        let mut spans = Vec::new();
        let mut i = 0;
        let mut plain_start = 0;
        let style = language.comment_style();

        let flush_plain = |spans: &mut Vec<(String, SyntaxKind)>, chars: &[char], start: &mut usize, end: usize| {
            if *start < end {
                reference_push_range(spans, SyntaxKind::Plain, chars, *start, end);
            }
            *start = end;
        };

        while i < chars.len() {
            if let Some(end) = state.block_end {
                if let Some(at) = find_pattern(&chars, i, end) {
                    flush_plain(&mut spans, &chars, &mut plain_start, i);
                    reference_push_span(&mut spans, SyntaxKind::Comment, slice(&chars, i, at + end.len()));
                    i = at + end.len();
                    plain_start = i;
                    state.block_end = None;
                    continue;
                }
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                reference_push_range(&mut spans, SyntaxKind::Comment, &chars, i, chars.len());
                plain_start = chars.len();
                break;
            }

            let ch = chars[i];
            let comment_start = match style {
                CommentStyle::C => starts_with(&chars, i, "//") || starts_with(&chars, i, "/*"),
                CommentStyle::Hash => ch == '#',
                CommentStyle::Sql => starts_with(&chars, i, "--") || starts_with(&chars, i, "/*"),
                CommentStyle::Lua => starts_with(&chars, i, "--") || starts_with(&chars, i, "--[["),
                CommentStyle::Css => starts_with(&chars, i, "/*"),
                CommentStyle::Latex => ch == '%',
                CommentStyle::Markup | CommentStyle::None => false,
            };
            if comment_start {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let (line_comment, block) = match style {
                    CommentStyle::C => (
                        starts_with(&chars, i, "//"),
                        starts_with(&chars, i, "/*").then_some("*/"),
                    ),
                    CommentStyle::Hash => (true, None),
                    CommentStyle::Sql => (
                        starts_with(&chars, i, "--"),
                        starts_with(&chars, i, "/*").then_some("*/"),
                    ),
                    CommentStyle::Lua => (
                        starts_with(&chars, i, "--") && !starts_with(&chars, i, "--[["),
                        starts_with(&chars, i, "--[[").then_some("]]"),
                    ),
                    CommentStyle::Css => (false, Some("*/")),
                    CommentStyle::Latex => (true, None),
                    CommentStyle::Markup | CommentStyle::None => (false, None),
                };
                if let Some(end) = block {
                    if let Some(at) = find_pattern(&chars, i + 2, end) {
                        reference_push_span(&mut spans, SyntaxKind::Comment, slice(&chars, i, at + end.len()));
                        i = at + end.len();
                    } else {
                        reference_push_range(&mut spans, SyntaxKind::Comment, &chars, i, chars.len());
                        state.block_end = Some(end);
                        i = chars.len();
                    }
                } else if line_comment {
                    reference_push_range(&mut spans, SyntaxKind::Comment, &chars, i, chars.len());
                    i = chars.len();
                }
                plain_start = i;
                continue;
            }

            if language == Language::Latex && ch == '\\' {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let start = i;
                i += 1;
                if i < chars.len() && chars[i].is_alphabetic() {
                    while i < chars.len() && chars[i].is_alphabetic() {
                        i += 1;
                    }
                } else if i < chars.len() {
                    i += 1;
                }
                reference_push_range(&mut spans, SyntaxKind::Keyword, &chars, start, i);
                plain_start = i;
                continue;
            }

            let quote_ok = ch == '"' || ch == '\'' || (ch == '`' && language.backtick());
            if quote_ok {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let start = i;
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' {
                        i = (i + 2).min(chars.len());
                        continue;
                    }
                    if chars[i] == ch {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let text = slice(&chars, start, i);
                let key = language.key_colon()
                    && matches!(
                        next_nonspace(&chars, i),
                        Some(':') | Some('=') if language != Language::Json
                    )
                    || (language == Language::Json && next_nonspace(&chars, i) == Some(':'));
                reference_push_span(
                    &mut spans,
                    if key { SyntaxKind::Type } else { SyntaxKind::String },
                    text,
                );
                plain_start = i;
                continue;
            }

            if (language == Language::Bash || language == Language::Php || language == Language::Make)
                && ch == '$'
            {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let start = i;
                i += 1;
                if i < chars.len() && (chars[i] == '{' || chars[i] == '(') {
                    let close = if chars[i] == '{' { '}' } else { ')' };
                    i += 1;
                    while i < chars.len() && chars[i] != close {
                        i += 1;
                    }
                    if i < chars.len() {
                        i += 1;
                    }
                } else {
                    while i < chars.len()
                        && (chars[i].is_alphanumeric()
                            || matches!(chars[i], '_' | '@' | '#' | '?' | '$' | '*' | '!' | '-'))
                    {
                        i += 1;
                    }
                }
                reference_push_range(&mut spans, SyntaxKind::Type, &chars, start, i);
                plain_start = i;
                continue;
            }

            if language == Language::Python && ch == '@' {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let start = i;
                i += 1;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.') {
                    i += 1;
                }
                reference_push_range(&mut spans, SyntaxKind::Type, &chars, start, i);
                plain_start = i;
                continue;
            }

            if language == Language::Css && ch == '#' {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let start = i;
                i += 1;
                while i < chars.len() && chars[i].is_ascii_hexdigit() {
                    i += 1;
                }
                reference_push_range(&mut spans, SyntaxKind::Number, &chars, start, i);
                plain_start = i;
                continue;
            }

            if is_identifier_start(ch, language) && !(language == Language::Bibtex && ch == '@') {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let start = i;
                i += 1;
                while i < chars.len() && is_identifier_continue(chars[i], language) {
                    i += 1;
                }
                let word = slice(&chars, start, i);
                let keyword = language.is_keyword(&word);
                let kind = if language == Language::Bibtex && ch == '@' {
                    SyntaxKind::Keyword
                } else if (language.data_language()
                    && !matches!(language, Language::Json)
                    && matches!(next_nonspace(&chars, i), Some(':') | Some('=')))
                    || (language == Language::Css && next_nonspace(&chars, i) == Some(':'))
                {
                    SyntaxKind::Type
                } else if keyword {
                    SyntaxKind::Keyword
                } else if language.data_language() {
                    SyntaxKind::Plain
                } else if next_nonspace(&chars, i) == Some('(') {
                    SyntaxKind::Function
                } else if looks_like_type(&word) {
                    SyntaxKind::Type
                } else {
                    SyntaxKind::Plain
                };
                reference_push_span(&mut spans, kind, word);
                plain_start = i;
                continue;
            }

            if language == Language::Bibtex && ch == '@' {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let start = i;
                i += 1;
                while i < chars.len() && chars[i].is_alphabetic() {
                    i += 1;
                }
                reference_push_range(&mut spans, SyntaxKind::Keyword, &chars, start, i);
                plain_start = i;
                continue;
            }

            if ch.is_ascii_digit() {
                flush_plain(&mut spans, &chars, &mut plain_start, i);
                let start = i;
                if ch == '0' && i + 1 < chars.len() && matches!(chars[i + 1], 'x' | 'X' | 'b' | 'B' | 'o' | 'O') {
                    i += 2;
                    while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                        i += 1;
                    }
                } else {
                    while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                        i += 1;
                    }
                    if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                        i += 1;
                        while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                            i += 1;
                        }
                    }
                    if i < chars.len() && matches!(chars[i], 'e' | 'E') {
                        let mut exponent = i + 1;
                        if exponent < chars.len() && matches!(chars[exponent], '+' | '-') {
                            exponent += 1;
                        }
                        if exponent < chars.len() && chars[exponent].is_ascii_digit() {
                            i = exponent + 1;
                            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                                i += 1;
                            }
                        }
                    }
                }
                let text = slice(&chars, start, i);
                let before = chars[..start].iter().rev().find(|ch| !ch.is_whitespace());
                reference_push_span(
                    &mut spans,
                    if before.is_some_and(|ch| ch.is_alphabetic() || *ch == '_') {
                        SyntaxKind::Plain
                    } else {
                        SyntaxKind::Number
                    },
                    text,
                );
                plain_start = i;
                continue;
            }

            i += 1;
        }
        flush_plain(&mut spans, &chars, &mut plain_start, chars.len());
        spans
    }

    fn reference_lex_markup(line: &str, state: &mut LexState) -> Vec<(String, SyntaxKind)> {
        let chars: Vec<char> = line.chars().collect();
        let mut spans = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            if let Some(end) = state.block_end {
                if let Some(at) = find_pattern(&chars, i, end) {
                    reference_push_span(&mut spans, SyntaxKind::Comment, slice(&chars, i, at + end.len()));
                    i = at + end.len();
                    state.block_end = None;
                    continue;
                }
                reference_push_range(&mut spans, SyntaxKind::Comment, &chars, i, chars.len());
                break;
            }
            if starts_with(&chars, i, "<!--") {
                if let Some(at) = find_pattern(&chars, i + 4, "-->") {
                    reference_push_range(&mut spans, SyntaxKind::Comment, &chars, i, at + 3);
                    i = at + 3;
                } else {
                    reference_push_range(&mut spans, SyntaxKind::Comment, &chars, i, chars.len());
                    state.block_end = Some("-->");
                    break;
                }
                continue;
            }
            let ch = chars[i];
            if state.in_tag {
                if ch == '>' {
                    reference_push_span(&mut spans, SyntaxKind::Punctuation, ">".to_owned());
                    state.in_tag = false;
                    state.expect_tag = false;
                    i += 1;
                    continue;
                }
                if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '>' {
                    reference_push_span(&mut spans, SyntaxKind::Punctuation, "/>".to_owned());
                    state.in_tag = false;
                    state.expect_tag = false;
                    i += 2;
                    continue;
                }
                if ch.is_whitespace() {
                    let start = i;
                    while i < chars.len() && chars[i].is_whitespace() {
                        i += 1;
                    }
                    reference_push_range(&mut spans, SyntaxKind::Plain, &chars, start, i);
                    continue;
                }
                if ch == '"' || ch == '\'' {
                    let start = i;
                    i += 1;
                    while i < chars.len() {
                        if chars[i] == ch {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    reference_push_range(&mut spans, SyntaxKind::String, &chars, start, i);
                    continue;
                }
                if ch.is_alphabetic() || matches!(ch, '_' | '-' | ':' | '.') {
                    let start = i;
                    i += 1;
                    while i < chars.len() && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '-' | ':' | '.')) {
                        i += 1;
                    }
                    let word = slice(&chars, start, i);
                    let kind = if state.expect_tag {
                        state.expect_tag = false;
                        SyntaxKind::Keyword
                    } else {
                        SyntaxKind::Type
                    };
                    reference_push_span(&mut spans, kind, word);
                    continue;
                }
                reference_push_range(
                    &mut spans,
                    if ch.is_ascii_punctuation() {
                        SyntaxKind::Punctuation
                    } else {
                        SyntaxKind::Plain
                    },
                    &chars,
                    i,
                    i + 1,
                );
                i += 1;
                continue;
            }
            if ch == '<' {
                if i + 1 < chars.len() && chars[i + 1] == '/' {
                    reference_push_span(&mut spans, SyntaxKind::Punctuation, "</".to_owned());
                    i += 2;
                } else {
                    reference_push_span(&mut spans, SyntaxKind::Punctuation, "<".to_owned());
                    i += 1;
                }
                state.in_tag = true;
                state.expect_tag = true;
                continue;
            }
            if ch == '&' {
                let start = i;
                i += 1;
                while i < chars.len() && chars[i] != ';' && i - start < 12 {
                    i += 1;
                }
                if i < chars.len() && chars[i] == ';' {
                    i += 1;
                }
                reference_push_range(&mut spans, SyntaxKind::Number, &chars, start, i);
                continue;
            }
            let start = i;
            while i < chars.len() && chars[i] != '<' && chars[i] != '&' {
                i += 1;
            }
            reference_push_range(&mut spans, SyntaxKind::Plain, &chars, start, i);
        }
        spans
    }

    fn kinds(spans: &[(String, SyntaxKind)]) -> Vec<SyntaxKind> {
        spans.iter().map(|(_, kind)| *kind).collect()
    }

    fn reference_lines(code: &str, lang: &str) -> Vec<Vec<(String, SyntaxKind)>> {
        let Some(language) = Language::parse(lang) else {
            return plain_lines(code);
        };
        if code.len() > 60_000 {
            return plain_lines(code);
        }
        let mut state = LexState::default();
        code.split('\n')
            .map(|line| {
                if language == Language::Markup {
                    reference_lex_markup(line, &mut state)
                } else {
                    reference_lex_line(line, language, &mut state)
                }
            })
            .collect()
    }

    #[test]
    fn borrowed_tokens_match_the_original_lexer_across_languages_and_constructs() {
        let samples = [
            "fn main() { let x = 1; // note\n/* a\nb */ let y = \"s\"; }",
            "def f(x):\n    return x # c\n@dec\nclass A: pass",
            "const s = `a ${b} c`; let n = 0x1f + 1.5e3; // x",
            "echo \"$HOME\" ${VAR} $x # hi",
            "SELECT 'it''s', a FROM t -- x\n/* y */ select",
            "local x = 1 --[[ note\nspan ]] return x",
            "<div class=\"x\" data-y='z'>a &amp; b <!-- hi\n--> </div>",
            "\\section{Ü} % comment",
            "@article{key, title={A}}",
            "{\"name\": \"value\", \"n\": 1, \"b\": true}",
            "key: value\nother: 'x' # c",
            "k = 1\nk2 = \"s\"\n[tbl]\nflag = true",
            "[sec]\nkey = val",
            "a { color: #fff; } /* c */ b: c",
            "# heading in makefile\nall: ; @echo $@",
            "FROM x\nRUN echo \"$HOME\" # c",
            "<!--\nunterminated --> x",
            "<\n<div>é</é>",
            "let 日本 = 2; /*中文*/ fn x() {}",
            "x = a1 + 2b + 3_e + .5 + 1.",
            "f(g(1)) A::b(C) ::x",
            "{{}} (( )) ]] // \"unterminated",
            "",
        ];
        let langs = [
            "rust",
            "python",
            "javascript",
            "typescript",
            "bash",
            "c",
            "cpp",
            "java",
            "csharp",
            "go",
            "ruby",
            "swift",
            "kotlin",
            "sql",
            "lua",
            "r",
            "php",
            "dockerfile",
            "make",
            "css",
            "json",
            "jsonc",
            "yaml",
            "toml",
            "ini",
            "markup",
            "latex",
            "bibtex",
            "not-a-language",
        ];
        for lang in langs {
            for sample in samples {
                assert_eq!(
                    highlight_lines(sample, lang),
                    reference_lines(sample, lang),
                    "{lang}: {sample:?}"
                );
            }
        }
    }
    #[test]
    fn static_keyword_tables_are_sorted_complete_and_keep_language_case_rules() {
        let languages = [
            Language::Python,
            Language::Javascript,
            Language::Typescript,
            Language::Bash,
            Language::C,
            Language::Cpp,
            Language::Java,
            Language::Csharp,
            Language::Go,
            Language::Rust,
            Language::Ruby,
            Language::Swift,
            Language::Kotlin,
            Language::Sql,
            Language::Lua,
            Language::R,
            Language::Php,
            Language::Dockerfile,
            Language::Make,
            Language::Css,
            Language::Json,
            Language::Jsonc,
            Language::Yaml,
            Language::Toml,
            Language::Ini,
            Language::Markup,
            Language::Latex,
            Language::Bibtex,
        ];
        for language in languages {
            let (words, insensitive) = language.keyword_words();
            assert!(words.windows(2).all(|pair| pair[0] < pair[1]), "{language:?}");
            for word in words {
                assert!(language.is_keyword(word), "{language:?}: {word}");
                if insensitive {
                    assert!(language.is_keyword(&word.to_ascii_uppercase()));
                }
            }
        }
        assert!(Language::Typescript.is_keyword("const"));
        assert!(Language::Cpp.is_keyword("typedef"));
        assert!(Language::Sql.is_keyword("SeLeCt"));
        assert!(!Language::Rust.is_keyword("LET"));
        assert_eq!(Language::parse(" RuSt "), Some(Language::Rust));
        assert_eq!(Language::parse(&"x".repeat(100)), None);
    }

    #[test]
    fn ascii_marker_scans_work_at_unicode_and_end_boundaries() {
        let chars: Vec<_> = "日本<!-- note -->".chars().collect();
        assert!(starts_with(&chars, 2, "<!--"));
        assert!(!starts_with(&chars, chars.len(), "<!--"));
        assert_eq!(find_pattern(&chars, 2, "-->"), Some(chars.len() - 3));
        assert_eq!(find_pattern(&chars, chars.len() + 1, "-->"), None);
        assert_eq!(find_pattern(&chars, 0, ""), None);
        for (lang, code) in [
            ("rust", "let 日本 = 2; /*中文*/ fn x() {}"),
            ("html", "<日本 data-x='語'>日本&amp;日本</日本>"),
            ("lua", "--[[日本\n日本]] local x = 1"),
            ("sql", "SeLeCt 日本 FrOm t -- 日本"),
        ] {
            let reconstructed = highlight_lines(code, lang)
                .iter()
                .map(|line| line.iter().map(|(text, _)| text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(reconstructed, code);
        }
        let long = "日".repeat(20_001);
        assert_eq!(highlight_lines(&long, "rust"), vec![vec![(long, SyntaxKind::Plain)]]);
    }

    #[test]
    fn rust_code_is_highlighted() {
        let lines = highlight_lines("fn main() {\n    // note\n    let x = 42;\n}\n", "rust");
        assert_eq!(lines.len(), 5);
        assert!(
            lines[0]
                .iter()
                .any(|(text, kind)| text == "fn" && *kind == SyntaxKind::Keyword)
        );
        assert!(
            lines[0]
                .iter()
                .any(|(text, kind)| text == "main" && *kind == SyntaxKind::Function)
        );
        assert!(lines[1].iter().any(|(_, kind)| *kind == SyntaxKind::Comment));
        assert!(
            lines[2]
                .iter()
                .any(|(text, kind)| text == "42" && *kind == SyntaxKind::Number)
        );
        assert!(
            lines[2]
                .iter()
                .any(|(text, kind)| text == "let" && *kind == SyntaxKind::Keyword)
        );
    }

    #[test]
    fn strings_and_comments_do_not_leak_keywords() {
        let lines = highlight_lines(
            "let s = \"fn not code\"; // let\n/* block\nlet inside\n*/\nlet after = 1;",
            "rust",
        );
        let string = lines[0].iter().find(|(text, _)| text.contains("fn not code")).unwrap();
        assert_eq!(string.1, SyntaxKind::String);
        assert!(lines[2].iter().all(|(_, kind)| *kind == SyntaxKind::Comment));
        assert!(lines[3].iter().all(|(_, kind)| *kind == SyntaxKind::Comment));
        assert!(
            lines[4]
                .iter()
                .any(|(text, kind)| text == "let" && *kind == SyntaxKind::Keyword)
        );
    }

    #[test]
    fn json_keys_and_python_decorators_are_types() {
        let json = highlight_lines("{\"name\": \"value\", \"n\": 1}", "json");
        assert!(
            json[0]
                .iter()
                .any(|(text, kind)| text == "\"name\"" && *kind == SyntaxKind::Type)
        );
        assert!(
            json[0]
                .iter()
                .any(|(text, kind)| text == "\"value\"" && *kind == SyntaxKind::String)
        );
        let python = highlight_lines("@decorator\ndef f():\n    return 1", "python");
        assert!(
            python[0]
                .iter()
                .any(|(text, kind)| text == "@decorator" && *kind == SyntaxKind::Type)
        );
        assert!(
            python[1]
                .iter()
                .any(|(text, kind)| text == "def" && *kind == SyntaxKind::Keyword)
        );
        assert!(
            python[2]
                .iter()
                .any(|(text, kind)| text == "return" && *kind == SyntaxKind::Keyword)
        );
    }

    #[test]
    fn markup_tags_attributes_comments_and_unknown_languages() {
        let html = highlight_lines("<div class=\"x\">ok &amp; <!-- hi --></div>", "html");
        assert!(
            html[0]
                .iter()
                .any(|(text, kind)| text == "div" && *kind == SyntaxKind::Keyword)
        );
        assert!(
            html[0]
                .iter()
                .any(|(text, kind)| text == "class" && *kind == SyntaxKind::Type)
        );
        assert!(html[0].iter().any(|(_, kind)| *kind == SyntaxKind::Comment));
        let plain = highlight_lines("fn main() {}", "not-a-language");
        assert_eq!(plain.len(), 1);
        assert_eq!(kinds(&plain[0]), vec![SyntaxKind::Plain]);
    }

    #[test]
    fn every_language_preserves_its_text_and_line_count() {
        let samples = [
            ("rust", "fn main() { let x = 1; }"),
            ("python", "def f(x):\n    return \"é\" # 注释"),
            ("javascript", "const s = `x ${y}`;"),
            ("bash", "echo \"$HOME\" # hi"),
            ("sql", "SELECT 'it''s' FROM t -- x"),
            ("markup", "<a href=\"/x\">é</a>"),
        ];
        for (lang, code) in samples {
            let lines = highlight_lines(code, lang);
            assert_eq!(lines.len(), code.split('\n').count(), "{lang}");
            let joined: String = lines
                .iter()
                .flatten()
                .map(|(text, _)| text.as_str())
                .collect::<Vec<_>>()
                .join("");
            assert_eq!(joined, code.replace('\n', ""), "{lang}");
        }
    }
}
