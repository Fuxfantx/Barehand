//! A small language-aware lexer for fenced code blocks.
//!
//! Both the renderer and HTML export consume the same borrowed UTF-8 runs.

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
const INI: &[&str] = TOML;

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

    fn is_key(self, after: &str) -> bool {
        match after.trim_start().as_bytes().first() {
            Some(b':') => true,
            Some(b'=') => !matches!(self, Self::Json | Self::Css),
            _ => false,
        }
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
            Self::Latex | Self::Bibtex => CommentStyle::Latex,
            Self::Json | Self::Markup => CommentStyle::None,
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
    Latex,
    None,
}

#[derive(Default, Clone, Copy)]
pub(crate) enum LexState {
    #[default]
    Normal,
    Comment(&'static str),
    RustComment(usize),
    TagName,
    Tag,
    Attribute(char),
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

    /// Emit complete UTF-8 slices, merging adjacent runs of the same color within this line only.
    pub(crate) fn spans<'a>(self, line: &'a str, state: &mut LexState, mut emit: impl FnMut(&'a str, SyntaxKind)) {
        let mut start = 0;
        let mut at = 0;
        let mut kind = SyntaxKind::Plain;
        while let Some(ch) = line[at..].chars().next() {
            let rest = &line[at..];
            let (len, next) = match *state {
                LexState::Comment(end) => state.comment(rest, 0, end),
                LexState::RustComment(depth) => state.rust_comment(rest, depth),
                LexState::Attribute(quote) => state.attribute(rest, 0, quote),
                _ if self.0 == Language::Markup => state.markup(rest, ch),
                _ => self.token(rest, ch, state),
            };
            debug_assert!(len > 0 && rest.is_char_boundary(len));
            if next != kind {
                if start != at {
                    emit(&line[start..at], kind);
                }
                (start, kind) = (at, next);
            }
            at += len;
        }
        if start != at {
            emit(&line[start..], kind);
        }
    }

    fn token(self, rest: &str, ch: char, state: &mut LexState) -> (usize, SyntaxKind) {
        let lang = self.0;
        let tail = &rest[ch.len_utf8()..];
        match (lang.comment_style(), ch) {
            (CommentStyle::C | CommentStyle::Sql | CommentStyle::Css, '/') if tail.starts_with('*') => {
                if lang == Language::Rust {
                    return state.rust_comment(rest, 0);
                }
                return state.comment(rest, 2, "*/");
            }
            (CommentStyle::Lua, '-') if tail.starts_with("-[[") => return state.comment(rest, 4, "]]"),
            (CommentStyle::C, '/') if tail.starts_with('/') => return (rest.len(), SyntaxKind::Comment),
            (CommentStyle::Lua | CommentStyle::Sql, '-') if tail.starts_with('-') => {
                return (rest.len(), SyntaxKind::Comment);
            }
            (CommentStyle::Hash, '#') | (CommentStyle::Latex, '%') => return (rest.len(), SyntaxKind::Comment),
            _ => {}
        }
        match ch {
            '\\' if lang == Language::Latex => {
                let len = prefix_len(tail, char::is_alphabetic);
                (
                    1 + len.max(tail.chars().next().map_or(0, char::len_utf8)),
                    SyntaxKind::Keyword,
                )
            }
            '\'' if lang == Language::Rust && is_lifetime(tail) => (
                1 + prefix_len(tail, |c| c.is_alphanumeric() || c == '_'),
                SyntaxKind::Type,
            ),
            '"' | '\'' | '`' if ch != '`' || lang.backtick() => {
                let len = quoted_len(rest, ch);
                let kind = if lang.data_language() && lang.is_key(&rest[len..]) {
                    SyntaxKind::Type
                } else {
                    SyntaxKind::String
                };
                (len, kind)
            }
            '$' if matches!(lang, Language::Bash | Language::Php | Language::Make) => {
                let count = match tail.as_bytes().first() {
                    Some(b'{') => through(tail, '}'),
                    Some(b'(') => through(tail, ')'),
                    _ => prefix_len(tail, |c| {
                        c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '?' | '$' | '*' | '!' | '-')
                    }),
                };
                (1 + count, SyntaxKind::Type)
            }
            '@' if lang == Language::Python => (
                1 + prefix_len(tail, |c| c.is_alphanumeric() || matches!(c, '_' | '.')),
                SyntaxKind::Type,
            ),
            '@' if lang == Language::Bibtex => (1 + prefix_len(tail, char::is_alphabetic), SyntaxKind::Keyword),
            '#' if lang == Language::Css => (1 + prefix_len(tail, |c| c.is_ascii_hexdigit()), SyntaxKind::Number),
            '0'..='9' => (number_len(rest), SyntaxKind::Number),
            _ if ch.is_alphabetic() || ch == '_' || (lang.dollar_identifier() && ch == '$') => {
                let after = tail.trim_start_matches(|c: char| {
                    c.is_alphanumeric()
                        || c == '_'
                        || (lang.dollar_identifier() && c == '$')
                        || (lang.identifier_dash() && c == '-')
                });
                let len = rest.len() - after.len();
                let word = &rest[..len];
                let kind = if ((lang.data_language() && lang != Language::Json) || lang == Language::Css)
                    && lang.is_key(after)
                {
                    SyntaxKind::Type
                } else if lang.is_keyword(word) {
                    SyntaxKind::Keyword
                } else if lang.data_language() {
                    SyntaxKind::Plain
                } else if after.trim_start().starts_with('(') {
                    SyntaxKind::Function
                } else if ch.is_ascii_uppercase()
                    && word.bytes().all(|b| b.is_ascii_alphanumeric())
                    && word.bytes().any(|b| b.is_ascii_lowercase())
                {
                    SyntaxKind::Type
                } else {
                    SyntaxKind::Plain
                };
                (len, kind)
            }
            _ => (ch.len_utf8(), SyntaxKind::Plain),
        }
    }
}

const LONGEST_HIGHLIGHTED: usize = 60_000;

fn prefix_len(text: &str, matches: impl Fn(char) -> bool) -> usize {
    text.len() - text.trim_start_matches(matches).len()
}

fn through(text: &str, end: char) -> usize {
    text.find(end).map_or(text.len(), |at| at + end.len_utf8())
}

fn is_lifetime(tail: &str) -> bool {
    let mut chars = tail.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_') && chars.next() != Some('\'')
}

fn quoted_len(text: &str, quote: char) -> usize {
    let mut chars = text[1..].chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            chars.next();
        } else if ch == quote {
            break;
        }
    }
    text.len() - chars.as_str().len()
}

fn number_len(text: &str) -> usize {
    if matches!(text.as_bytes(), [b'0', b'x' | b'X' | b'b' | b'B' | b'o' | b'O', ..]) {
        return prefix_len(text, |c| c.is_ascii_alphanumeric() || c == '_');
    }
    let digit = |c: char| c.is_ascii_digit() || c == '_';
    let mut rest = text.trim_start_matches(digit);
    if let Some(fraction) = rest.strip_prefix('.')
        && fraction.as_bytes().first().is_some_and(u8::is_ascii_digit)
    {
        rest = fraction.trim_start_matches(digit);
    }
    if let Some(exponent) = rest.strip_prefix(['e', 'E']) {
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if exponent.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            rest = exponent.trim_start_matches(digit);
        }
    }
    text.len() - rest.len()
}

impl LexState {
    fn comment(&mut self, text: &str, skip: usize, end: &'static str) -> (usize, SyntaxKind) {
        let len = if let Some(at) = text[skip..].find(end) {
            *self = Self::Normal;
            skip + at + end.len()
        } else {
            *self = Self::Comment(end);
            text.len()
        };
        (len, SyntaxKind::Comment)
    }

    fn rust_comment(&mut self, text: &str, mut depth: usize) -> (usize, SyntaxKind) {
        let mut rest = text;
        while let Some(i) = rest.find(['/', '*']) {
            let marker = &rest.as_bytes()[i..];
            if marker.starts_with(b"/*") {
                depth += 1;
            } else if marker.starts_with(b"*/") {
                depth -= 1;
                if depth == 0 {
                    *self = Self::Normal;
                    return (text.len() - rest.len() + i + 2, SyntaxKind::Comment);
                }
            } else {
                rest = &rest[i + 1..];
                continue;
            }
            rest = &rest[i + 2..];
        }
        *self = Self::RustComment(depth);
        (text.len(), SyntaxKind::Comment)
    }

    fn attribute(&mut self, text: &str, skip: usize, quote: char) -> (usize, SyntaxKind) {
        let len = if let Some(at) = text[skip..].find(quote) {
            *self = Self::Tag;
            skip + at + 1
        } else {
            *self = Self::Attribute(quote);
            text.len()
        };
        (len, SyntaxKind::String)
    }

    fn markup(&mut self, text: &str, ch: char) -> (usize, SyntaxKind) {
        if matches!(self, Self::Normal) {
            return match ch {
                '<' if text.starts_with("<!--") => self.comment(text, 4, "-->"),
                '<' => {
                    *self = Self::TagName;
                    (1 + usize::from(text.starts_with("</")), SyntaxKind::Punctuation)
                }
                '&' => {
                    let name = text[1..].strip_prefix('#').unwrap_or(&text[1..]);
                    let len = prefix_len(name, |c| c.is_ascii_alphanumeric());
                    if len > 0 && name[len..].starts_with(';') {
                        (text.len() - name.len() + len + 1, SyntaxKind::Number)
                    } else {
                        (1, SyntaxKind::Plain)
                    }
                }
                _ => (text.find(['<', '&']).unwrap_or(text.len()), SyntaxKind::Plain),
            };
        }
        if ch == '>' || text.starts_with("/>") {
            *self = Self::Normal;
            return (if ch == '>' { 1 } else { 2 }, SyntaxKind::Punctuation);
        }
        match ch {
            '"' | '\'' => self.attribute(text, 1, ch),
            _ if ch.is_whitespace() => (prefix_len(text, char::is_whitespace), SyntaxKind::Plain),
            _ if ch.is_alphabetic() || matches!(ch, '_' | '-' | ':' | '.') => {
                let len = prefix_len(text, |c| c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'));
                let kind = if matches!(self, Self::TagName) {
                    SyntaxKind::Keyword
                } else {
                    SyntaxKind::Type
                };
                *self = Self::Tag;
                (len, kind)
            }
            _ if ch.is_ascii_punctuation() => (1, SyntaxKind::Punctuation),
            _ => (ch.len_utf8(), SyntaxKind::Plain),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn highlight_lines(code: &str, lang: &str) -> Vec<Vec<(String, SyntaxKind)>> {
        let lexer = Highlighter::new(lang, code);
        let mut state = LexState::default();
        code.split('\n')
            .map(|line| {
                let mut spans = Vec::new();
                if let Some(lexer) = lexer {
                    lexer.spans(line, &mut state, |text, kind| spans.push((text.to_owned(), kind)));
                } else if !line.is_empty() {
                    spans.push((line.to_owned(), SyntaxKind::Plain));
                }
                spans
            })
            .collect()
    }

    fn kinds(spans: &[(String, SyntaxKind)]) -> Vec<SyntaxKind> {
        spans.iter().map(|(_, kind)| *kind).collect()
    }

    #[test]
    fn tokens_cover_each_source_line_once_across_languages_and_constructs() {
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
                let actual = highlight_lines(sample, lang);
                assert_eq!(actual.len(), sample.split('\n').count());
                for (line, spans) in sample.split('\n').zip(actual) {
                    assert!(spans.windows(2).all(|pair| pair[0].1 != pair[1].1));
                    assert!(spans.iter().all(|(text, _)| !text.is_empty()));
                    assert!(
                        spans.iter().flat_map(|(text, _)| text.bytes()).eq(line.bytes()),
                        "{lang}: {line:?}"
                    );
                }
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
    fn lifetimes_chars_nested_rust_comments_and_numeric_returns() {
        let lines = highlight_lines(
            "fn f<'a>(x: &'a str) -> char { '日' }\n/* /* nested */\nstill */ return 42;",
            "rs",
        );
        let has = |i: usize, text: &str, kind| lines[i].iter().any(|(s, k)| s == text && *k == kind);
        assert!(has(0, "'a", SyntaxKind::Type));
        assert!(has(0, "'日'", SyntaxKind::String));
        assert!(has(2, "still */", SyntaxKind::Comment));
        assert!(has(2, "return", SyntaxKind::Keyword));
        assert!(has(2, "42", SyntaxKind::Number));
    }

    #[test]
    fn bare_ampersand_cannot_eat_a_tag_and_quoted_attributes_cross_lines() {
        let lines = highlight_lines("A & <b title='one\n> two'>&#123;</b>", "html");
        assert_eq!(lines[0][0], ("A & ".into(), SyntaxKind::Plain));
        assert_eq!(lines[1][0], ("> two'".into(), SyntaxKind::String));
        assert!(lines[1].contains(&("&#123;".into(), SyntaxKind::Number)));
        assert!(lines[1].contains(&("b".into(), SyntaxKind::Keyword)));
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
}
