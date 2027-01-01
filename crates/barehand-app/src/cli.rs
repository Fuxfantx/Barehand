//! The `barehand` command line: the delegate, the ACP agent, the help command and the MCP helper.
//!
//! Nothing here opens a window, reads a credential or touches the transcript. It only turns
//! `argv` into a small action and writes the help text.

use std::borrow::Cow;
use std::path::Path;

use crate::connections::ResolvedConnection;
use crate::gui::i18n::t;
use barehand_core::config::Language;
use barehand_core::models::format_context_window;
use barehand_terminal::cell::char_width;

/// What the process was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    /// No arguments: start the window.
    Gui,
    /// `barehand -h` / `barehand --help`: print help plus the locally available models.
    Help,
    /// A headless run.
    Delegate {
        /// Transcript path exactly as typed; it is resolved later.
        transcript: String,
        /// Parent session used for activity attribution only.
        parent_id: Option<String>,
        /// Explicit model, when given.
        model: Option<String>,
        /// Explicit effort, when given.
        effort: Option<String>,
    },
    /// `barehand -u` / `barehand --use ...`: the shell tool's MCP helper.
    Use {
        /// Arguments after `-u` / `--use`.
        args: Vec<String>,
    },
    /// `barehand -a` / `barehand --acp`: the Agent Client Protocol agent on stdio.
    Acp {
        /// Explicit model, when given.
        model: Option<String>,
        /// Explicit effort, when given.
        effort: Option<String>,
    },
    /// The arguments were not the shape `barehand -d` accepts.
    UsageError(String),
}

/// Parse the arguments after the program name.
pub fn parse(args: &[String]) -> CliAction {
    parse_with(args, Language::English)
}

/// Parse the arguments after the program name, with usage errors in `language`.
pub fn parse_with(args: &[String], language: Language) -> CliAction {
    if args.is_empty() {
        return CliAction::Gui;
    }
    if args[0] == "-u" || args[0] == "--use" {
        return CliAction::Use {
            args: args[1..].to_vec(),
        };
    }
    if let Some(value) = args[0].strip_prefix("--use=").or_else(|| args[0].strip_prefix("-u=")) {
        let mut forwarded = Vec::with_capacity(args.len());
        forwarded.push(value.to_owned());
        forwarded.extend_from_slice(&args[1..]);
        return CliAction::Use { args: forwarded };
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return CliAction::Help;
    }
    if args.iter().any(|arg| arg == "-a" || arg == "--acp") {
        return parse_acp(args, language);
    }
    let mut transcript: Option<String> = None;
    let mut parent_id = None;
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        let (flag, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        let (slot, label_en, label_zh) = match flag {
            "-i" | "--id" => (&mut parent_id, "session ID", "会话 ID"),
            "-d" | "--delegate" => (&mut transcript, "transcript", "transcript"),
            "-m" | "--model" => (&mut model, "model", "模型"),
            "-e" | "--effort" => (&mut effort, "effort", "effort"),
            _ => {
                return usage(
                    language,
                    || format!("unexpected argument `{arg}`; run `barehand -h` for usage"),
                    || format!("无法识别的参数 `{arg}`；运行 `barehand -h` 查看用法"),
                );
            }
        };
        let value = match inline {
            Some(value) => {
                if value.is_empty() {
                    return usage(
                        language,
                        || format!("`{flag}` needs a value"),
                        || format!("`{flag}` 需要一个值"),
                    );
                }
                value.to_owned()
            }
            None => {
                let Some(next) = args.get(index + 1).filter(|value| !value.is_empty()) else {
                    return usage(
                        language,
                        || {
                            if matches!(flag, "-d" | "--delegate") {
                                "the delegate needs a transcript: `barehand -d <TRANSCRIPT>`".into()
                            } else {
                                format!("`{flag}` needs a value; run `barehand -h` for usage")
                            }
                        },
                        || {
                            if matches!(flag, "-d" | "--delegate") {
                                "delegate 需要 transcript：`barehand -d <TRANSCRIPT>`".into()
                            } else {
                                format!("`{flag}` 需要一个值；运行 `barehand -h` 查看用法")
                            }
                        },
                    );
                };
                if next.starts_with('-') {
                    return usage(
                        language,
                        || {
                            if matches!(flag, "-d" | "--delegate") {
                                "the delegate needs a transcript: `barehand -d <TRANSCRIPT>`".into()
                            } else {
                                format!(
                                    "`{flag}` needs a value (to name a file that starts with `-`, write `{flag}=<VALUE>`); run `barehand -h` for usage"
                                )
                            }
                        },
                        || {
                            if matches!(flag, "-d" | "--delegate") {
                                "delegate 需要 transcript：`barehand -d <TRANSCRIPT>`".into()
                            } else {
                                format!(
                                    "`{flag}` 需要一个值（文件名以 `-` 开头时写成 `{flag}=<VALUE>`）；运行 `barehand -h` 查看用法"
                                )
                            }
                        },
                    );
                }
                index += 1;
                next.clone()
            }
        };
        if slot.replace(value).is_some() {
            return duplicate_value(language, label_en, label_zh);
        }
        index += 1;
    }
    if parent_id
        .as_deref()
        .is_some_and(|id| !barehand_core::paths::is_safe_component(id))
    {
        return usage(
            language,
            || "--id needs a session ID, not a path".into(),
            || "--id 需要会话 ID，而非路径".into(),
        );
    }
    match transcript {
        Some(transcript) => CliAction::Delegate {
            transcript,
            parent_id,
            model,
            effort,
        },
        None => usage(
            language,
            || "the delegate needs a transcript: `barehand -d <TRANSCRIPT>`; run `barehand -h` for usage".into(),
            || "delegate 需要 transcript：`barehand -d <TRANSCRIPT>`；运行 `barehand -h` 查看用法".into(),
        ),
    }
}

fn duplicate_value(language: Language, en: &str, zh: &str) -> CliAction {
    usage(
        language,
        || format!("the {en} was given more than once"),
        || {
            let separator = if zh.is_ascii() { " " } else { "" };
            format!("{zh}{separator}被指定了多次")
        },
    )
}

/// A usage error in the requested language.
fn usage(language: Language, english: impl FnOnce() -> String, chinese: impl FnOnce() -> String) -> CliAction {
    CliAction::UsageError(match language {
        Language::English => english(),
        Language::Chinese => chinese(),
    })
}

/// Parse the ACP form: `-a`/`--acp` plus optional `-m` and `-e`. Nothing else is accepted, and
/// stdin/stdout belong to the protocol once it starts.
fn parse_acp(args: &[String], language: Language) -> CliAction {
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut seen_agent = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        let (flag, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        match flag {
            "-a" | "--acp" => {
                if inline.is_some() {
                    return usage(
                        language,
                        || format!("`{flag}` takes no value; run `barehand -h` for usage"),
                        || format!("`{flag}` 不接受值；运行 `barehand -h` 查看用法"),
                    );
                }
                if seen_agent {
                    return usage(
                        language,
                        || "the ACP flag was given more than once".into(),
                        || "ACP 参数被指定了多次".into(),
                    );
                }
                seen_agent = true;
            }
            "-m" | "--model" | "-e" | "--effort" => {
                let value = match inline {
                    Some(value) if !value.is_empty() => value.to_owned(),
                    Some(_) => {
                        return usage(
                            language,
                            || format!("`{flag}` needs a value"),
                            || format!("`{flag}` 需要一个值"),
                        );
                    }
                    None => {
                        let Some(next) = args.get(index + 1).filter(|value| !value.is_empty()) else {
                            return usage(
                                language,
                                || format!("`{flag}` needs a value; run `barehand -h` for usage"),
                                || format!("`{flag}` 需要一个值；运行 `barehand -h` 查看用法"),
                            );
                        };
                        if next.starts_with('-') {
                            return usage(
                                language,
                                || {
                                    format!(
                                        "`{flag}` needs a value (to name a value that starts with `-`, write `{flag}=<VALUE>`)",
                                    )
                                },
                                || format!("`{flag}` 需要一个值（值以 `-` 开头时写成 `{flag}=<VALUE>`）"),
                            );
                        }
                        index += 1;
                        next.clone()
                    }
                };
                let (slot, label_en, label_zh) = if matches!(flag, "-m" | "--model") {
                    (&mut model, "model", "模型")
                } else {
                    (&mut effort, "effort", "effort")
                };
                if slot.replace(value).is_some() {
                    return duplicate_value(language, label_en, label_zh);
                }
            }
            _ => {
                return usage(
                    language,
                    || format!("unexpected argument `{arg}` with --acp; only `-m` and `-e` are accepted"),
                    || format!("--acp 下无法识别的参数 `{arg}`；只接受 `-m` 与 `-e`"),
                );
            }
        }
        index += 1;
    }
    CliAction::Acp { model, effort }
}

/// Plain-text help and local models; never queries a service or prints credentials.
///
/// The text is assembled as one String buffer: every section, column and wrap appends into it
/// instead of returning its own temporary string.
pub fn help_text(connections: &[ResolvedConnection], config_path: &Path, language: Language) -> String {
    let mut out = String::from(concat!("Barehand v", env!("CARGO_PKG_VERSION"), "\n\n"));
    out.push_str(t(language, "Usage:\n", "用法：\n"));
    out.push_str("  barehand\n");
    out.push_str("  barehand -d <TRANSCRIPT> [-i <ID>] [-m <CONNECTION>/<MODEL>] [-e <LEVEL>]\n");
    out.push_str("  barehand -a [-m <CONNECTION>/<MODEL>] [-e <LEVEL>]\n");
    out.push_str("  barehand -u <SERVER> [TOOL] [JSON] [-t <SECONDS>]\n");
    out.push_str("  barehand -h\n\n");
    out.push_str(t(language, "Options:\n", "选项：\n"));
    let options = [
        (
            "-d, --delegate <TRANSCRIPT>",
            t(language, "one headless turn", "运行一次无界面回合"),
        ),
        (
            "-i, --id <ID>",
            t(
                language,
                "delegate: parent session ID for Activity",
                "委派：活动面板中归属的会话 ID",
            ),
        ),
        (
            "-a, --acp",
            t(
                language,
                "the ACP agent on stdin/stdout",
                "在 stdin/stdout 上提供 ACP 服务",
            ),
        ),
        (
            "-u, --use <SERVER> [TOOL] [JSON]",
            t(language, "MCP helper: list or call a tool", "MCP 助手：列出或调用工具"),
        ),
        (
            "-m, --model <CONNECTION>/<MODEL>",
            t(
                language,
                "delegate/ACP model; the default if omitted",
                "delegate/ACP 模型；省略则用默认值",
            ),
        ),
        (
            "-e, --effort <LEVEL>",
            t(language, "delegate/ACP reasoning effort", "delegate/ACP 推理强度"),
        ),
        (
            "-t, --timeout <SECONDS>",
            t(
                language,
                "MCP; 1-86400 s (default 120; login 300)",
                "仅 MCP；1-86400 秒（默认 120；登录 300）",
            ),
        ),
        (
            "-h, --help",
            t(language, "this help and the local models", "显示本帮助与本地模型"),
        ),
    ];
    let width = options.iter().map(|(flag, _)| text_width(flag)).max().unwrap_or(0);
    for (flag, description) in options {
        out.push_str("  ");
        push_cell(&mut out, flag, width);
        out.push_str("  ");
        out.push_str(description);
        out.push('\n');
    }
    out.push_str(t(language, "\nExamples:\n", "\n示例：\n"));
    out.push_str("  barehand\n");
    out.push_str("  barehand -d task.json -m custom/local-model\n");
    out.push_str("  barehand -u files\n");
    out.push_str("  barehand -u files read_file '{\"path\":\"README.md\"}' -t 30\n");
    out.push_str("  barehand -u docs bu-login '{\"port\":8484,\"no_browser\":false}'\n");
    out.push_str("  barehand -u docs bu-logout\n");
    out.push_str("  barehand -a\n");
    out.push_str(t(language, "\nNotes:\n", "\n说明：\n"));
    out.push_str(t(language,
        "  Delegate: the shell starts in the current directory and stdout stays empty.\n    Put instructions in a user message. Barehand manages the system prompt.\n\n",
        "  Delegate：shell 从当前目录启动，stdout 保持为空。请将任务写在用户消息里，\n    系统提示由 Barehand 管理。\n\n"));
    #[cfg(feature = "fiatlux")]
    out.push_str(t(
        language,
        "  Experimental: -d task.json -m fiatlux/default loads the local GGUF.\n    Inference is not implemented.\n\n",
        "  实验功能：-d task.json -m fiatlux/default 加载本地 GGUF。\n    尚未实现推理。\n\n",
    ));
    out.push_str(t(language,
        "  MCP: -u <SERVER> lists tools; add <TOOL> [JSON] to call (`-` reads stdin).\n    bu-login / bu-logout are built-in tools for OAuth sign-in / sign-out.\n    -u must come first; the only help entry is barehand -h.\n\n",
        "  MCP：-u <SERVER> 列出工具；加 <TOOL> [JSON] 调用（`-` 从 stdin 读取）。\n    bu-login / bu-logout 是登录与退出远程 OAuth 的内置工具。\n    -u 须为首个参数；唯一帮助入口是 barehand -h。\n\n"));
    out.push_str(t(language,
        "  ACP: newline-delimited JSON-RPC 2.0 on stdin; stdout carries protocol messages\n    only and diagnostics go to stderr. Supports initialize, session/new,\n    session/prompt, session/cancel and session/request_permission, and streams\n    session/update; session transcripts are created in Barehand's session store.\n",
        "  ACP：stdin 读取换行分隔的 JSON-RPC 2.0；stdout 仅写协议消息，诊断写入 stderr。\n    支持 initialize、session/new、session/prompt、session/cancel 与\n    session/request_permission，流式发送 session/update；每个会话的 transcript\n    创建在 Barehand 的会话存储中。\n"));
    out.push_str(t(language, "\nConfiguration:\n  ", "\n配置：\n  "));
    let mut column = 2;
    push_wrapped(&mut out, &plain_text(&config_path.to_string_lossy()), &mut column, 2);
    out.push_str(t(language,
        "\n  MCP server definitions and defaults are read from this file; edit it directly.\n  No arguments opens the desktop window; -m and -e apply to -d and --acp.\n\n",
        "\n  MCP 服务器定义与默认值由此文件读取，可直接编辑。\n  无参数时打开桌面窗口；-m 与 -e 适用于 -d 和 --acp。\n\n"));
    append_models(&mut out, connections, language);
    // A connected connection with no catalogue at all needs an explicit model id.
    let mut unlisted = connections
        .iter()
        .filter(|connection| connection.connected && connection.id != "fiatlux" && connection.models.is_empty())
        .peekable();
    if unlisted.peek().is_some() {
        out.push_str(t(
            language,
            "\nConnected with no local catalogue; pass a model id explicitly:\n  ",
            "\n已连接但本地目录中没有模型；请显式传入模型 id：\n  ",
        ));
        for (index, connection) in unlisted.enumerate() {
            if index != 0 {
                out.push_str("\n  ");
            }
            let mut column = 2;
            push_wrapped(&mut out, &plain_text(&connection.id), &mut column, 2);
        }
        out.push('\n');
    }
    out
}
// Reuse the native terminal's cell policy: CJK/fullwidth = 2, combining marks = 0.
// Complex emoji shaping remains dependent on the user's terminal and font.
fn text_width(text: &str) -> usize {
    text.chars().map(|c| usize::from(char_width(c))).sum()
}

fn push_cell(out: &mut String, text: &str, width: usize) {
    out.push_str(text);
    for _ in text_width(text)..width {
        out.push(' ');
    }
}

/// Keep imported data visible, never ellipsized. Wrap at Unicode scalar boundaries using
/// terminal cells; combining marks stay with the preceding glyph. No ANSI or terminal probing.
fn push_wrapped(out: &mut String, text: &str, column: &mut usize, indent: usize) {
    for character in text.chars() {
        let width = usize::from(char_width(character));
        if width > 0 && *column + width > 80 {
            out.push('\n');
            for _ in 0..indent {
                out.push(' ');
            }
            *column = indent;
        }
        out.push(character);
        *column += width;
    }
}

// Imported ids/paths are data, not terminal instructions (notably ESC and newlines).
fn plain_text(text: &str) -> Cow<'_, str> {
    let unsafe_char = |c: char| {
        c.is_control() || matches!(c, '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if text.chars().any(unsafe_char) {
        Cow::Owned(
            text.chars()
                .map(|c| if unsafe_char(c) { '\u{fffd}' } else { c })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}
fn append_models(out: &mut String, connections: &[ResolvedConnection], language: Language) {
    let [model_header, context_header, efforts_header] = match language {
        Language::English => ["MODEL", "CONTEXT", "EFFORTS"],
        Language::Chinese => ["模型", "上下文", "推理强度"],
    };
    let unknown = t(language, "unknown", "未知");
    let context_of = |window: Option<u32>| match window {
        Some(window) => format_context_window(Some(window)),
        None => unknown.to_owned(),
    };
    // Imported ids are data, not terminal instructions, and one long id cannot widen every row.
    let rows: Vec<(String, Option<u32>, &[String])> = connections
        .iter()
        .filter(|connection| connection.connected && connection.id != "fiatlux")
        .flat_map(|connection| {
            let provider = plain_text(&connection.id).into_owned();
            connection
                .models
                .iter()
                .filter(|model| model.delegate_allowed)
                .map(move |model| {
                    let id = plain_text(&model.id).into_owned();
                    (
                        format!("{provider}/{id}"),
                        model.context_window,
                        model.efforts.as_slice(),
                    )
                })
        })
        .collect();
    if rows.is_empty() {
        out.push_str(t(
            language,
            "Locally available models: none yet.\n",
            "本地可用模型：暂无。\n",
        ));
        out.push_str(t(language,
            "  Save an API key in Settings, or set the connection's environment variable\n  (e.g. ANTHROPIC_API_KEY / DEEPSEEK_API_KEY / XAI_API_KEY).\n",
            "  在设置中保存 API key，或设置连接的环境变量\n  （例如 ANTHROPIC_API_KEY / DEEPSEEK_API_KEY / XAI_API_KEY）。\n"));
        return;
    }
    out.push_str(t(
        language,
        "Models (local catalogue; no network request):\n",
        "模型（本地目录；不发起网络请求）：\n",
    ));
    // Column widths come from the same cell policy as the rows, so CJK headers stay aligned.
    let model_width = text_width(model_header)
        .max(
            rows.iter()
                .map(|(reference, _, _)| text_width(reference))
                .max()
                .unwrap_or(0),
        )
        .min(34);
    let context_width = text_width(context_header).max(
        rows.iter()
            .map(|(_, window, _)| text_width(&context_of(*window)))
            .max()
            .unwrap_or(0),
    );
    out.push_str("  ");
    push_cell(out, model_header, model_width);
    out.push_str("  ");
    push_cell(out, context_header, context_width);
    out.push_str("  ");
    out.push_str(efforts_header);
    out.push('\n');
    let indent = 2 + model_width + 2 + context_width + 2;
    for (reference, window, efforts) in rows {
        out.push_str("  ");
        if text_width(&reference) > model_width {
            let mut column = 2;
            push_wrapped(out, &reference, &mut column, 4);
            out.push_str("\n  ");
            push_cell(out, "", model_width);
        } else {
            push_cell(out, &reference, model_width);
        }
        out.push_str("  ");
        let context = context_of(window);
        for _ in text_width(&context)..context_width {
            out.push(' ');
        }
        out.push_str(&context);
        out.push_str("  ");
        let mut column = indent;
        if efforts.is_empty() {
            out.push('-');
        } else {
            for (index, effort) in efforts.iter().enumerate() {
                // The effort and the comma that follows it are one token: both must fit,
                // otherwise this effort starts the next line. A line never ends in a bare comma.
                let effort = plain_text(effort);
                // A short term wraps to the next line as a whole; that break stands in for
                // the separating space. Only a term longer than the line itself is cut.
                let token = text_width(&effort) + usize::from(index + 1 < efforts.len());
                if column + usize::from(index > 0) + token > 80 && column > indent {
                    out.push('\n');
                    for _ in 0..indent {
                        out.push(' ');
                    }
                    column = indent;
                } else if index > 0 {
                    out.push(' ');
                    column += 1;
                }
                push_wrapped(out, &effort, &mut column, indent);
                if index + 1 < efforts.len() {
                    // A long term can leave the column part-way through its indent, so the
                    // comma that follows it starts the next line instead of crossing the edge.
                    while column >= 80 {
                        out.push('\n');
                        for _ in 0..indent {
                            out.push(' ');
                        }
                        column = indent;
                    }
                    out.push(',');
                    column += 1;
                }
            }
        }
        out.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn no_arguments_starts_the_window() {
        assert_eq!(parse(&[]), CliAction::Gui);
    }

    #[test]
    fn a_bare_delegate_flag_without_a_transcript_is_a_usage_error() {
        assert!(matches!(parse(&strings(&["-d"])), CliAction::UsageError(_)));
        assert!(matches!(parse(&strings(&["--delegate"])), CliAction::UsageError(_)));
    }

    #[test]
    fn the_help_flags_ask_for_help() {
        assert_eq!(parse(&strings(&["-h"])), CliAction::Help);
        assert_eq!(parse(&strings(&["--help"])), CliAction::Help);
    }

    #[test]
    fn the_use_flags_route_to_the_mcp_helper() {
        assert_eq!(
            parse(&strings(&["-u", "files"])),
            CliAction::Use {
                args: strings(&["files"])
            }
        );
        assert_eq!(
            parse(&strings(&["--use", "files", "echo", "{}"])),
            CliAction::Use {
                args: strings(&["files", "echo", "{}"])
            }
        );
        assert_eq!(
            parse(&strings(&["--use=files"])),
            CliAction::Use {
                args: strings(&["files"])
            }
        );
        assert!(matches!(parse(&strings(&["mcp", "files"])), CliAction::UsageError(_)));
    }

    #[test]
    fn the_acp_flags_route_to_the_agent_with_optional_model_and_effort() {
        assert_eq!(
            parse(&strings(&["-a"])),
            CliAction::Acp {
                model: None,
                effort: None
            }
        );
        assert_eq!(
            parse(&strings(&["--acp", "-m", "custom/seed-model", "-e", "high"])),
            CliAction::Acp {
                model: Some("custom/seed-model".into()),
                effort: Some("high".into())
            }
        );
        assert_eq!(
            parse(&strings(&["--model=openai/gpt-6.1-sol", "-a"])),
            CliAction::Acp {
                model: Some("openai/gpt-6.1-sol".into()),
                effort: None
            }
        );
        // The protocol owns stdout, so anything else is refused rather than ignored.
        assert!(matches!(
            parse(&strings(&["-a", "-d", "t.json"])),
            CliAction::UsageError(_)
        ));
        assert!(matches!(parse(&strings(&["--acp=1"])), CliAction::UsageError(_)));
        assert!(matches!(parse(&strings(&["-a", "-a"])), CliAction::UsageError(_)));
        assert!(matches!(parse(&strings(&["-a", "-m"])), CliAction::UsageError(_)));
    }

    #[test]
    fn the_help_text_documents_the_acp_agent() {
        let text = help_text(&[], Path::new("config.json"), Language::English);
        assert!(text.contains("barehand -a"));
        assert!(!text.contains("barehand --acp"));
        assert!(text.contains("-a, --acp"));
        assert!(text.contains("session/request_permission"));
        assert!(text.contains("stdin"));
    }

    #[test]
    fn the_help_text_follows_the_language() {
        let chinese = help_text(&[], Path::new("config.json"), Language::Chinese);
        assert!(chinese.contains("用法："));
        assert!(chinese.contains("本地可用模型：暂无。"));
        assert!(chinese.contains("模型"));
        assert!(chinese.contains("session/request_permission"));
        let english = help_text(&[], Path::new("config.json"), Language::English);
        assert!(english.contains("Usage:"));
        assert!(!english.contains("用法："));
    }

    #[test]
    fn usage_errors_follow_the_language() {
        let CliAction::UsageError(chinese) = parse_with(&strings(&["-x"]), Language::Chinese) else {
            panic!("expected a usage error");
        };
        assert!(chinese.contains("无法识别的参数"), "{chinese}");
        assert!(chinese.contains("barehand -h"), "{chinese}");
        let CliAction::UsageError(english) = parse_with(&strings(&["-x"]), Language::English) else {
            panic!("expected a usage error");
        };
        assert!(english.contains("unexpected argument"), "{english}");
        let CliAction::UsageError(delegate) = parse_with(&strings(&["-d"]), Language::Chinese) else {
            panic!("expected a usage error");
        };
        assert!(delegate.contains("delegate 需要 transcript"), "{delegate}");
    }

    #[test]
    fn spaces_and_equals_forms_parse_the_same() {
        assert_eq!(
            parse(&strings(&["-d", "t.json", "-m", "openai/gpt-6.1-sol", "-e", "high"])),
            CliAction::Delegate {
                parent_id: None,
                transcript: "t.json".into(),
                model: Some("openai/gpt-6.1-sol".into()),
                effort: Some("high".into()),
            }
        );
        assert_eq!(
            parse(&strings(&[
                "--delegate=t.json",
                "--model=openai/gpt-6.1-sol",
                "--effort=high"
            ])),
            CliAction::Delegate {
                parent_id: None,
                transcript: "t.json".into(),
                model: Some("openai/gpt-6.1-sol".into()),
                effort: Some("high".into()),
            }
        );
    }

    #[test]
    fn delegate_parent_id_is_optional_and_not_a_path() {
        let args = parse(&strings(&["-i", "s_123", "-d", "task.json"]));
        assert_eq!(args, parse(&strings(&["-d=task.json", "--id=s_123"])));
        assert!(matches!(args, CliAction::Delegate {parent_id: Some(id), ..} if id == "s_123"));
        for bad in [
            &["-a", "--id=s_1"][..],
            &["-d=x", "-i"],
            &["-d=x", "-i=../x"],
            &["-d=x", "-i=a", "--id=b"],
        ] {
            assert!(matches!(parse(&strings(bad)), CliAction::UsageError(_)));
        }
    }

    #[test]
    fn delegate_policy_applies_to_both_help_languages() {
        let mut blocked = model("blocked", Some(200_000), &[]);
        blocked.delegate_allowed = false;
        let connections = [connection("custom", vec![blocked, model("ok", None, &[])])];
        for lang in [Language::English, Language::Chinese] {
            let text = help_text(&connections, Path::new("config.json"), lang);
            assert!(!text.contains("blocked"));
            assert!(text.contains("custom/ok"));
        }
    }

    #[test]
    fn a_transcript_without_model_or_effort_is_valid() {
        assert_eq!(
            parse(&strings(&["-d", "t.json"])),
            CliAction::Delegate {
                parent_id: None,
                transcript: "t.json".into(),
                model: None,
                effort: None,
            }
        );
    }

    #[test]
    fn missing_values_duplicates_and_unknown_arguments_are_usage_errors() {
        for args in [
            vec!["-d", "-m", "x/y"],
            vec!["-m", "x/y"],
            vec!["-d", "t.json", "-m"],
            vec!["-d", "t.json", "extra"],
            vec!["-d", "a.json", "-d", "b.json"],
            vec!["-d", "t.json", "-m", "x/y", "-m", "a/b"],
            vec!["-d", "t.json", "-e", "high", "-e", "low"],
            vec!["-d", "t.json", "--wat"],
            vec!["-d="],
            vec!["--delegate", "--model", "x/y"],
        ] {
            let parsed = parse(&strings(&args));
            assert!(
                matches!(parsed, CliAction::UsageError(_)),
                "{args:?} parsed as {parsed:?}"
            );
        }
    }

    #[test]
    fn duplicate_value_flags_report_their_own_label_in_both_languages() {
        for (args, en, zh) in [
            (
                &["-d", "a.json", "--delegate=b.json"][..],
                "the transcript was given more than once",
                "transcript 被指定了多次",
            ),
            (
                &["-a", "--model=x", "-m", "y"][..],
                "the model was given more than once",
                "模型被指定了多次",
            ),
            (
                &["-a", "--effort=low", "-e", "high"][..],
                "the effort was given more than once",
                "effort 被指定了多次",
            ),
        ] {
            assert_eq!(
                parse_with(&strings(args), Language::English),
                CliAction::UsageError(en.into())
            );
            assert_eq!(
                parse_with(&strings(args), Language::Chinese),
                CliAction::UsageError(zh.into())
            );
        }
    }

    #[test]
    fn a_name_starting_with_a_dash_can_use_the_equals_form() {
        assert_eq!(
            parse(&strings(&["-d=-odd.json"])),
            CliAction::Delegate {
                parent_id: None,
                transcript: "-odd.json".into(),
                model: None,
                effort: None,
            }
        );
    }
    #[test]
    fn an_empty_separate_value_is_a_usage_error() {
        for args in [
            vec!["-d", ""],
            vec!["-d", "t.json", "-m", ""],
            vec!["-d", "t.json", "-e", ""],
            vec!["--acp", "-m", ""],
            vec!["--acp", "-e", ""],
        ] {
            let parsed = parse(&strings(&args));
            assert!(
                matches!(parsed, CliAction::UsageError(_)),
                "{args:?} parsed as {parsed:?}"
            );
        }
        // An empty inline value is refused the same way.
        assert!(matches!(
            parse(&strings(&["-m=", "-d", "t.json"])),
            CliAction::UsageError(_)
        ));
    }

    #[test]
    fn a_value_flag_after_another_value_flag_never_swallows_it() {
        let parsed = parse(&strings(&["-d", "-e", "high"]));
        assert!(matches!(parsed, CliAction::UsageError(_)), "{parsed:?}");
        let parsed = parse(&strings(&["-d", "t.json", "-e"]));
        assert!(matches!(parsed, CliAction::UsageError(_)), "{parsed:?}");
    }

    #[test]
    fn the_mcp_and_help_forms_are_unchanged() {
        // -u hands everything after it to the helper, including later flags.
        assert_eq!(
            parse(&strings(&["-u", "files", "read_file", "{}", "-t", "30"])),
            CliAction::Use {
                args: strings(&["files", "read_file", "{}", "-t", "30"])
            }
        );
        // A later -h still means help, but only after -u has been ruled out.
        assert_eq!(parse(&strings(&["-d", "t.json", "-h"])), CliAction::Help);
    }
    fn connection(id: &str, models: Vec<barehand_core::models::ModelEntry>) -> ResolvedConnection {
        let mut connection = crate::connections::resolve_connections(&barehand_core::config::Config::default())
            .into_iter()
            .find(|connection| connection.service.id == id)
            .expect("a service definition");
        connection.id = id.to_owned();
        connection.connected = true;
        connection.models = models;
        connection
    }
    fn model(id: &str, window: Option<u32>, efforts: &[&str]) -> barehand_core::models::ModelEntry {
        barehand_core::models::ModelEntry {
            id: id.to_owned(),
            label: id.to_owned(),
            context_window: window,
            efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
            ..barehand_core::models::ModelEntry::default()
        }
    }

    fn run_columns(line: &str) -> Vec<usize> {
        let mut column = 0usize;
        let mut inside = false;
        let mut runs = Vec::new();
        for character in line.chars() {
            let width = usize::from(char_width(character));
            if character == ' ' {
                inside = false;
            } else {
                if !inside {
                    runs.push(column);
                }
                inside = true;
            }
            column += width;
        }
        runs
    }

    fn table_rows<'a>(text: &'a str, header: &str) -> Vec<&'a str> {
        // The header row is the line that starts with the header cell and has all three cells; the
        // section title above it starts with the same word in Chinese but has a single cell.
        let mut lines = text
            .lines()
            .skip_while(|line| !line.trim_start().starts_with(header) || run_columns(line).len() < 3);
        let header_line = lines.next().expect("a table header");
        let mut rows = vec![header_line];
        for line in lines.take_while(|line| !line.is_empty()) {
            rows.push(line);
        }
        rows
    }
    #[test]
    fn the_model_table_lines_up_in_both_languages() {
        let connections = vec![
            connection(
                "anthropic",
                vec![
                    model("gpt-6.1-sol", Some(1_050_000), &["low", "high"]),
                    model("mini", None, &[]),
                ],
            ),
            connection("custom", vec![model("local-model", Some(8_192), &["high"])]),
        ];
        for language in [Language::English, Language::Chinese] {
            let text = help_text(&connections, Path::new("config.json"), language);
            let header = match language {
                Language::English => "MODEL",
                Language::Chinese => "\u{6a21}\u{578b}",
            };
            // The header plus one row for each of the three models.
            let rows = table_rows(&text, header);
            assert_eq!(rows.len(), 4, "{text}");
            let expected = run_columns(rows[0])[2];
            for row in &rows {
                assert_eq!(run_columns(row)[2], expected, "row {row:?} in\n{text}");
            }
            assert!(text.contains("anthropic/gpt-6.1-sol"), "{text}");
            assert!(text.contains("1.05M") && text.contains("8K"), "{text}");
        }
    }
    #[test]
    fn the_model_table_is_plain_text_even_for_hostile_ids() {
        let connections = vec![connection(
            "anthropic",
            vec![model("a\u{1b}[31m-red\nnext", None, &["high\u{7}"])],
        )];
        let text = help_text(&connections, Path::new("config.json"), Language::English);
        assert!(!text.contains('\u{1b}'), "escape survived: {text:?}");
        assert!(!text.contains("\nnext"), "newline survived: {text:?}");
        assert!(text.contains('\u{fffd}'));
    }

    #[test]
    fn a_hostile_config_path_cannot_break_the_help_frame() {
        let text = help_text(&[], Path::new("a\u{1b}[2Jb\nc"), Language::English);
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains("\nc\n"));
    }
    #[test]
    fn the_help_text_documents_the_usage_and_notes() {
        for language in [Language::English, Language::Chinese] {
            let help = help_text(&[], Path::new("config.json"), language);
            assert!(help.starts_with(concat!("Barehand v", env!("CARGO_PKG_VERSION"), "\n\n")));
        }
        let english = help_text(&[], Path::new("config.json"), Language::English);
        for expected in [
            "  barehand\n",
            "-d, --delegate <TRANSCRIPT>",
            "-a, --acp",
            "-u, --use <SERVER> [TOOL] [JSON]",
            "-m, --model <CONNECTION>/<MODEL>",
            "-e, --effort <LEVEL>",
            "-t, --timeout <SECONDS>",
            "-h, --help",
            "Examples:",
            "Notes:",
            "MCP server definitions",
            "No arguments opens the desktop window",
        ] {
            assert!(english.contains(expected), "{expected} missing:\n{english}");
        }
    }
    #[test]
    fn every_help_line_fits_eighty_columns() {
        let connections = vec![connection(
            "anthropic",
            vec![model("gpt-6.1-sol", Some(1_050_000), &["low", "medium", "high"])],
        )];
        for language in [Language::English, Language::Chinese] {
            let text = help_text(&connections, Path::new("config.json"), language);
            if let Some(long) = text.lines().find(|line| text_width(line) > 80) {
                panic!("{language:?} line is {} cells: {long:?}", text_width(long));
            }
        }
    }

    #[test]
    fn a_connected_connection_with_no_models_is_still_named() {
        let connections = vec![connection("anthropic", Vec::new())];
        let text = help_text(&connections, Path::new("config.json"), Language::English);
        assert!(text.contains("Locally available models: none yet."));
        assert!(text.contains("anthropic"), "{text}");
    }
    #[test]
    fn the_chinese_help_names_every_section() {
        let chinese = help_text(&[], Path::new("config.json"), Language::Chinese);
        for expected in [
            "\u{7528}\u{6cd5}\u{ff1a}",
            "\u{9009}\u{9879}\u{ff1a}",
            "\u{793a}\u{4f8b}\u{ff1a}",
            "\u{8bf4}\u{660e}\u{ff1a}",
            "\u{914d}\u{7f6e}\u{ff1a}",
            "\u{672c}\u{5730}\u{53ef}\u{7528}\u{6a21}\u{578b}\u{ff1a}\u{6682}\u{65e0}\u{3002}",
        ] {
            assert!(chinese.contains(expected), "{expected} missing:\n{chinese}");
        }
    }

    #[test]
    fn long_catalogue_fields_wrap_without_expanding_other_rows_or_losing_text() {
        let id = "model-".repeat(30);
        let efforts = ["low", "medium", "high", "xhigh", "max", "extra-long-effort-name"];
        let connections = [connection(
            "anthropic",
            vec![model(&id, Some(1_050_000), &efforts), model("short", None, &["low"])],
        )];
        for language in [Language::English, Language::Chinese] {
            let path = format!("C:\\{}\\config.json", "配置".repeat(50));
            let text = help_text(&connections, Path::new(&path), language);
            for line in text.lines() {
                assert!(text_width(line) <= 80, "{} cells: {line}", text_width(line));
            }
            let compact = text.split_whitespace().collect::<String>();
            assert!(compact.contains(&format!("anthropic/{id}")));
            assert!(compact.contains(&path));
            assert!(
                text.lines()
                    .find(|line| line.contains("anthropic/short"))
                    .unwrap()
                    .len()
                    < 80
            );
        }
    }

    #[test]
    fn catalogue_direction_controls_cannot_disguise_identifiers() {
        assert_eq!(
            plain_text("safe\u{202e}txt\u{2069}\u{2028}tail"),
            "safe\u{fffd}txt\u{fffd}\u{fffd}tail"
        );
    }

    #[test]
    fn effort_separator_and_wide_identifiers_respect_the_exact_right_edge() {
        for length in 1..130 {
            let effort = "x".repeat(length);
            let mut conn = connection(
                "anthropic",
                vec![model("中文模型e\u{301}", Some(128_000), &[&effort, "high"])],
            );
            conn.id = "本地连接".into();
            let reference = format!("{}/中文模型e\u{301}", conn.id);
            for language in [Language::English, Language::Chinese] {
                let text = help_text(&[conn.clone()], Path::new("config.json"), language);
                // An imported value that does not fit its own columns continues after them.
                let packed: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
                assert!(packed.contains(&reference), "{length}: {text}");
                // A term and the comma after it are one token, so no line ends in a bare comma;
                // a single glyph wider than the whole line is the one thing that cannot fit.
                let wide: Vec<(usize, &str)> = text
                    .lines()
                    .map(|line| (text_width(line), line))
                    .filter(|(width, _)| *width > 80)
                    .collect();
                // A single glyph wider than the terminal's whole line cannot be wrapped further.
                assert!(
                    wide.is_empty() || wide.iter().all(|(_, line)| line.trim().chars().count() == 1),
                    "{length}: {wide:?}"
                );
                assert!(!text.lines().any(|line| line.trim() == ","), "{length}: {text}");
            }
        }
    }
}
