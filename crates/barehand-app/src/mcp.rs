//! The `barehand -u` / `--use` helper the shell tool's model uses. It is one command:
//! `<server>` lists the server's tools and descriptions; `<server> <tool> [JSON]` calls the tool.
//! `bu-login` and `bu-logout` are built-in tools handled locally (never sent to the server), so a
//! server that is not signed in yet can still be signed in through the same `-u <server> <tool>`
//! shape. They shadow any server tool with the same name.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use barehand_core::config::{Config, Language, McpServerConfig};
use barehand_mcp::{Client, result_text};
use barehand_platform::console::Console;
use serde_json::{Value, json};

use crate::gui::i18n::t;

const DEFAULT_TIMEOUT_S: u64 = 120;
const LOGIN_TIMEOUT_S: u64 = 300;
const BUILTIN_LOGIN: &str = "bu-login";
const BUILTIN_LOGOUT: &str = "bu-logout";

/// Whether this server can use OAuth sign-in (HTTP transport without a configured bearer header).
fn oauth_eligible(spec: &McpServerConfig) -> bool {
    spec.url.as_deref().is_some_and(|url| !url.trim().is_empty())
        && !spec
            .headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization"))
}

/// Run one `barehand -u` command and return its exit status.
pub fn run(args: &[String], console: &mut Console, config: &Config, config_path: &Path) -> i32 {
    let language = config.language;
    let mut timeout_s = DEFAULT_TIMEOUT_S;
    let mut explicit_timeout = false;
    let mut positional: Vec<&str> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "-h" || arg == "--help" {
            err(
                console,
                t(
                    language,
                    "The only help entry is `barehand -h`.",
                    "唯一的帮助入口是 `barehand -h`。",
                ),
            );
            return 2;
        } else if arg == "-t" || arg == "--timeout" || arg.starts_with("--timeout=") || arg.starts_with("-t=") {
            let inline = arg.strip_prefix("--timeout=").or_else(|| arg.strip_prefix("-t="));
            let value = match inline {
                Some(value) => value,
                None => {
                    index += 1;
                    let Some(value) = args.get(index) else {
                        err(
                            console,
                            t(
                                language,
                                "`--timeout` needs a number of seconds.",
                                "`--timeout` 需要一个秒数。",
                            ),
                        );
                        return 2;
                    };
                    value.as_str()
                }
            };
            match parse_timeout_s(value) {
                Some(seconds) => {
                    timeout_s = seconds;
                    explicit_timeout = true;
                }
                None => {
                    err(
                        console,
                        t(
                            language,
                            "`--timeout` must be 1 to 86400 seconds.",
                            "`--timeout` 必须是 1 到 86400 秒。",
                        ),
                    );
                    return 2;
                }
            }
        } else if arg.starts_with("--") {
            err(
                console,
                &match language {
                    Language::English => {
                        format!("Unknown option `{arg}`; run `barehand -h`.")
                    }
                    Language::Chinese => {
                        format!("未知选项 `{arg}`；运行 `barehand -h`。")
                    }
                },
            );
            return 2;
        } else {
            positional.push(arg);
        }
        index += 1;
    }
    if positional.len() > 3 {
        err(
            console,
            t(
                language,
                "`barehand -u` takes <server> [tool] [JSON]; run `barehand -h`.",
                "`barehand -u` 接受 <server> [tool] [JSON]；运行 `barehand -h`。",
            ),
        );
        return 2;
    }
    let Some(name) = positional.first().copied() else {
        err(
            console,
            &match language {
                Language::English => format!(
                    "`barehand -u` needs a server; read {} for the configured servers; run `barehand -h`.",
                    config_path.display()
                ),
                Language::Chinese => format!(
                    "`barehand -u` 需要一个服务器名；已配置的服务器见 {}；运行 `barehand -h`。",
                    config_path.display()
                ),
            },
        );
        return 2;
    };
    let tool = positional.get(1).copied();
    let Some(spec) = usable_server(config, name, console, config_path, language) else {
        return 2;
    };
    let arguments = match parse_arguments(tool, positional.get(2).copied(), console, language) {
        Ok(arguments) => arguments,
        Err(code) => return code,
    };
    if let Some(tool) = tool {
        if tool == BUILTIN_LOGIN {
            let Some(options) = parse_login_arguments(&arguments, console, language) else {
                return 2;
            };
            let login_timeout = if explicit_timeout { timeout_s } else { LOGIN_TIMEOUT_S };
            return login_server(name, spec, options, login_timeout, console, language);
        }
        if tool == BUILTIN_LOGOUT {
            if !arguments.as_object().is_some_and(|object| object.is_empty()) {
                err(
                    console,
                    t(
                        language,
                        "`bu-logout` takes no arguments (omit JSON or pass `{}`).",
                        "`bu-logout` 不接受参数（省略 JSON 或传 `{}`）。",
                    ),
                );
                return 2;
            }
            return match barehand_mcp::oauth::forget(name) {
                Ok(true) => {
                    let text = match language {
                        Language::English => format!("Signed out of {name}."),
                        Language::Chinese => format!("已退出 {name} 的登录。"),
                    };
                    out(console, &text);
                    0
                }
                Ok(false) => {
                    let text = match language {
                        Language::English => format!("Not signed in to {name}."),
                        Language::Chinese => format!("{name} 尚未登录。"),
                    };
                    out(console, &text);
                    0
                }
                Err(error) => {
                    err(console, &format!("{name}: {error}"));
                    1
                }
            };
        }
    }
    let mut client = match Client::open_named(name, spec, Duration::from_secs(timeout_s)) {
        Ok(client) => client,
        Err(error) => {
            err(console, &format!("{name}: {error}"));
            return 1;
        }
    };
    let Some(tool) = tool else {
        let mut tools = match client.tools() {
            Ok(tools) => tools,
            Err(error) => {
                err(console, &format!("{name}: {error}"));
                return 1;
            }
        };
        if oauth_eligible(spec) {
            tools.extend(builtin_tool_descriptors(language));
        }
        if tools.is_empty() {
            out(console, &format!("{name} offers no tools."));
            return 0;
        }
        let mut text = String::new();
        for (number, tool) in tools.iter().enumerate() {
            if number > 0 {
                text.push_str("\n\n");
            }
            let tool_name = tool["name"].as_str().unwrap_or("?");
            let description = tool["description"].as_str().unwrap_or("").trim();
            let schema = serde_json::to_string_pretty(&tool["inputSchema"]).unwrap_or_else(|_| "{}".to_owned());
            text.push_str(tool_name);
            text.push('\n');
            text.push_str(description);
            text.push_str("\n\nInput schema:\n");
            text.push_str(&schema);
        }
        out(console, &text);
        return 0;
    };
    let result = match client.call(tool, arguments) {
        Ok(result) => result,
        Err(error) => {
            err(console, &format!("{name}: {error}"));
            return 1;
        }
    };
    out(console, &result_text(&result));
    i32::from(result.get("isError").and_then(serde_json::Value::as_bool) == Some(true))
}

fn parse_timeout_s(value: &str) -> Option<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|seconds| (1..=86_400).contains(seconds))
}

fn parse_arguments(
    tool: Option<&str>,
    raw: Option<&str>,
    console: &mut Console,
    language: Language,
) -> Result<Value, i32> {
    let Some(raw) = raw else {
        return Ok(json!({}));
    };
    if tool.is_none() {
        err(
            console,
            t(
                language,
                "JSON arguments need a tool name: `<server> <tool> [JSON]`.",
                "提供 JSON 参数时必须指定工具名：`<server> <tool> [JSON]`。",
            ),
        );
        return Err(2);
    }
    let text = if raw == "-" {
        let mut buffer = String::new();
        if let Err(error) = std::io::stdin().read_to_string(&mut buffer) {
            err(
                console,
                &match language {
                    Language::English => {
                        format!("Could not read the arguments from stdin ({error}).")
                    }
                    Language::Chinese => {
                        format!("无法从 stdin 读取参数（{error}）。")
                    }
                },
            );
            return Err(2);
        }
        buffer
    } else {
        raw.to_owned()
    };
    serde_json::from_str(text.trim()).map_err(|error| {
        err(
            console,
            &match language {
                Language::English => {
                    format!("The arguments are not valid JSON ({error}).")
                }
                Language::Chinese => {
                    format!("参数不是有效的 JSON（{error}）。")
                }
            },
        );
        2
    })
}

struct LoginToolOptions {
    no_browser: bool,
    port: u16,
}

fn parse_login_arguments(arguments: &Value, console: &mut Console, language: Language) -> Option<LoginToolOptions> {
    let Some(object) = arguments.as_object() else {
        err(
            console,
            t(
                language,
                "`bu-login` expects a JSON object, e.g. `{\"port\":8484,\"no_browser\":false}`.",
                "`bu-login` 需要 JSON 对象，例如 `{\"port\":8484,\"no_browser\":false}`。",
            ),
        );
        return None;
    };
    let port = match object.get("port") {
        None | Some(Value::Null) => 0,
        Some(value) => match value.as_u64().and_then(|n| u16::try_from(n).ok()) {
            Some(port) => port,
            None => {
                err(
                    console,
                    t(
                        language,
                        "`port` must be an integer between 0 and 65535 (0 picks a free port).",
                        "`port` 必须是 0 到 65535 之间的整数（0 表示自动选择空闲端口）。",
                    ),
                );
                return None;
            }
        },
    };
    let no_browser = match object.get("no_browser") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            err(
                console,
                t(
                    language,
                    "`no_browser` must be a boolean (true or false).",
                    "`no_browser` 必须是布尔值（true 或 false）。",
                ),
            );
            return None;
        }
    };
    Some(LoginToolOptions { no_browser, port })
}

fn builtin_tool_descriptors(language: Language) -> Vec<Value> {
    vec![
        json!({
            "name": BUILTIN_LOGIN,
            "description": t(
                language,
                "Built-in Barehand tool (handled locally, not by the MCP server): sign in to this OAuth MCP server in a browser. Optional arguments: port (0-65535, default 0 = free port) and no_browser (default false; true prints the link without opening a browser).",
                "Barehand 内置工具（本地处理，不发送给 MCP 服务器）：通过浏览器登录此 OAuth MCP 服务器。可选参数：port（0-65535，默认 0 为自动选端口）与 no_browser（默认 false；true 表示只打印链接不打开浏览器）。",
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "port": {"type": "integer", "minimum": 0, "maximum": 65535},
                    "no_browser": {"type": "boolean"}
                }
            }
        }),
        json!({
            "name": BUILTIN_LOGOUT,
            "description": t(
                language,
                "Built-in Barehand tool (handled locally, not by the MCP server): sign out of this OAuth MCP server and forget its saved tokens. Takes no arguments.",
                "Barehand 内置工具（本地处理，不发送给 MCP 服务器）：退出此 OAuth MCP 服务器的登录并清除已保存的令牌。无需参数。",
            ),
            "inputSchema": {"type": "object", "properties": {}}
        }),
    ]
}

fn login_server(
    server: &str,
    spec: &McpServerConfig,
    options: LoginToolOptions,
    timeout_s: u64,
    console: &mut Console,
    language: Language,
) -> i32 {
    if spec.url.as_deref().is_none_or(|url| url.trim().is_empty()) {
        let text = match language {
            Language::English => {
                format!("{server} is not reached over HTTP, so there is nothing to sign in to.")
            }
            Language::Chinese => {
                format!("{server} 不是通过 HTTP 访问的服务器，无需登录。")
            }
        };
        err(console, &text);
        return 2;
    }
    if spec
        .headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("authorization"))
    {
        let text = match language {
            Language::English => {
                format!("{server} has an Authorization header configured, which is used instead of a sign-in.")
            }
            Language::Chinese => {
                format!("{server} 已配置 Authorization 请求头，将使用它而不是浏览器登录。")
            }
        };
        err(console, &text);
        return 2;
    }
    let mut notify = |text: &str| {
        let _ = console.write_stderr(text);
        let _ = console.write_stderr("\n");
    };
    match barehand_mcp::oauth::login_with_options(
        server,
        spec,
        barehand_mcp::oauth::LoginOptions {
            open_browser: !options.no_browser,
            port: options.port,
            timeout: Duration::from_secs(timeout_s.max(1)),
            header: None,
            cancel: None,
        },
        &mut notify,
    ) {
        Ok(outcome) => {
            let text = match language {
                Language::English => {
                    let renewal = if outcome.refreshable {
                        "; it is renewed automatically"
                    } else {
                        "; sign in again when it stops working"
                    };
                    format!("Signed in to {server}{renewal}.\n`barehand -u {server}` checks that it answers.")
                }
                Language::Chinese => {
                    let renewal = if outcome.refreshable {
                        "；到期会自动续期"
                    } else {
                        "；失效后请重新登录"
                    };
                    format!("已登录 {server}{renewal}。\n运行 `barehand -u {server}` 可验证连接。")
                }
            };
            out(console, &text);
            0
        }
        Err(error) => {
            err(console, &format!("{server}: {error}"));
            1
        }
    }
}

fn usable_server<'a>(
    config: &'a Config,
    name: &str,
    console: &mut Console,
    config_path: &Path,
    language: Language,
) -> Option<&'a McpServerConfig> {
    match config.mcp_servers.get(name).filter(|spec| spec.is_usable()) {
        Some(spec) => Some(spec),
        None => {
            err(
                console,
                &match language {
                    Language::English => format!(
                        "No MCP server is called {name:?}; read {} for the configured servers.",
                        config_path.display()
                    ),
                    Language::Chinese => format!(
                        "没有名为 {name:?} 的 MCP 服务器；已配置的服务器见 {}。",
                        config_path.display()
                    ),
                },
            );
            None
        }
    }
}

fn out(console: &mut Console, text: &str) {
    let _ = console.write_stdout(text);
    let _ = console.write_stdout("\n");
}

/// Report a usage or transport failure. The diagnostic stays on stderr, and its one-line plain
/// form goes to stdout right before the non-zero exit, so a caller reading stdout gets a short
/// explanation. A tool that answered with `isError` is not routed here: its text is already
/// stdout (`out`) and must not be mixed with a second line.
fn err(console: &mut Console, text: &str) {
    let _ = console.write_stderr(text);
    let _ = console.write_stderr("\n");
    let short = crate::delegate::flatten_error_line(text);
    let _ = console.write_stdout(&format!("barehand: {short}\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_and_logout_are_builtin_tools_validated_without_network() {
        let mut config = Config::default();
        config.mcp_servers.insert(
            "local".to_owned(),
            McpServerConfig {
                command: Some("pwsh".to_owned()),
                ..Default::default()
            },
        );
        config.mcp_servers.insert(
            "headed".to_owned(),
            McpServerConfig {
                url: Some("https://example.invalid/mcp".to_owned()),
                headers: [("Authorization".to_owned(), "Bearer token".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        let path = Path::new("config.json");
        let mut console = barehand_platform::console::Console::attach();
        let to_vec = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        // `login` and `logout` are ordinary server names now, not subcommands.
        assert_eq!(run(&to_vec(&["login"]), &mut console, &config, path), 2);
        assert_eq!(run(&to_vec(&["login", "local"]), &mut console, &config, path), 2);
        assert_eq!(
            run(
                &to_vec(&["local", "bu-login", "--no-browser"]),
                &mut console,
                &config,
                path
            ),
            2
        );
        assert_eq!(
            run(
                &to_vec(&["local", "bu-login", "--port", "8484"]),
                &mut console,
                &config,
                path
            ),
            2
        );

        // Bad option types, non-object JSON, non-OAuth servers and bad logout arguments fail
        // locally with usage code 2 before any client or network work.
        assert_eq!(
            run(&to_vec(&["local", "bu-login", "[1]"]), &mut console, &config, path),
            2
        );
        assert_eq!(
            run(
                &to_vec(&["local", "bu-login", "{\"port\":\"8484\"}"]),
                &mut console,
                &config,
                path
            ),
            2
        );
        assert_eq!(
            run(
                &to_vec(&["local", "bu-login", "{\"port\":70000}"]),
                &mut console,
                &config,
                path
            ),
            2
        );
        assert_eq!(
            run(
                &to_vec(&["local", "bu-login", "{\"no_browser\":\"yes\"}"]),
                &mut console,
                &config,
                path
            ),
            2
        );
        assert_eq!(run(&to_vec(&["local", "bu-login"]), &mut console, &config, path), 2);
        assert_eq!(run(&to_vec(&["headed", "bu-login"]), &mut console, &config, path), 2);
        assert_eq!(run(&to_vec(&["missing", "bu-login"]), &mut console, &config, path), 2);
        assert_eq!(
            run(
                &to_vec(&["local", "bu-logout", "{\"x\":1}"]),
                &mut console,
                &config,
                path
            ),
            2
        );
        assert_eq!(run(&to_vec(&["missing", "bu-logout"]), &mut console, &config, path), 2);

        // Valid options parse cleanly, including stdin-free defaults and explicit port/browser.
        let ok = parse_login_arguments(
            &serde_json::json!({"port": 8484, "no_browser": false}),
            &mut console,
            config.language,
        );
        assert!(matches!(
            ok,
            Some(LoginToolOptions {
                port: 8484,
                no_browser: false
            })
        ));
        let default = parse_login_arguments(&serde_json::json!({}), &mut console, config.language);
        assert!(matches!(
            default,
            Some(LoginToolOptions {
                port: 0,
                no_browser: false
            })
        ));
        let explicit_no_browser =
            parse_login_arguments(&serde_json::json!({"no_browser": true}), &mut console, config.language);
        assert!(matches!(
            explicit_no_browser,
            Some(LoginToolOptions { no_browser: true, .. })
        ));

        // OAuth-eligible servers advertise the built-ins in their tool listing; servers with
        // their own Authorization header or stdio transport do not.
        config.mcp_servers.insert(
            "plain".to_owned(),
            McpServerConfig {
                url: Some("https://example.invalid/mcp".to_owned()),
                ..Default::default()
            },
        );
        assert!(oauth_eligible(&config.mcp_servers["plain"]));
        assert!(!oauth_eligible(&config.mcp_servers["headed"]));
        assert!(!oauth_eligible(&config.mcp_servers["local"]));
        let listed = builtin_tool_descriptors(config.language);
        assert_eq!(listed[0]["name"], "bu-login");
        assert_eq!(listed[1]["name"], "bu-logout");
    }

    #[test]
    fn timeout_bounds_and_forms_parse() {
        assert_eq!(parse_timeout_s("1"), Some(1));
        assert_eq!(parse_timeout_s("86400"), Some(86_400));
        for bad in ["0", "86401", "-5", "abc", "", " 30 "] {
            assert_eq!(parse_timeout_s(bad), None, "{bad:?}");
        }

        let config = Config::default();
        let path = Path::new("config.json");
        let mut console = barehand_platform::console::Console::attach();
        for args in [
            &["files", "-t"][..],
            &["files", "--timeout="],
            &["files", "-t=0"],
            &["files", "--timeout", "86401"],
        ] {
            let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(run(&args, &mut console, &config, path), 2, "{args:?}");
        }
    }
}
