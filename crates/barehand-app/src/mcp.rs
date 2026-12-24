//! The `barehand -u` / `--use` helper the shell tool's model uses. It is one command:
//! `<server>` lists the server's tools and descriptions; `<server> <tool> [JSON]` calls the tool.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use barehand_core::config::{Config, McpServerConfig};
use barehand_mcp::{Client, result_text};
use barehand_platform::console::Console;

use crate::gui::i18n::t;

const DEFAULT_TIMEOUT_S: u64 = 120;

/// Run one `barehand -u` command and return its exit status.
pub fn run(args: &[String], console: &mut Console, config: &Config, config_path: &Path) -> i32 {
    let language = config.language;
    let mut timeout_s = DEFAULT_TIMEOUT_S;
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
        } else if arg == "-t"
            || arg == "--timeout"
            || arg.starts_with("--timeout=")
            || arg.starts_with("-t=")
        {
            let value = if let Some(value) = arg
                .strip_prefix("--timeout=")
                .or_else(|| arg.strip_prefix("-t="))
            {
                value.to_owned()
            } else {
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
                value.clone()
            };
            match value.parse::<u64>() {
                Ok(seconds) if (1..=86_400).contains(&seconds) => timeout_s = seconds,
                _ => {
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
                    barehand_core::config::Language::English => {
                        format!("Unknown option `{arg}`; run `barehand -h`.")
                    }
                    barehand_core::config::Language::Chinese => {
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
                barehand_core::config::Language::English => format!(
                    "`barehand -u` needs a server; read {} for the configured servers; run `barehand -h`.",
                    config_path.display()
                ),
                barehand_core::config::Language::Chinese => format!(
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
    let mut client = match Client::open(spec, Duration::from_secs(timeout_s)) {
        Ok(client) => client,
        Err(error) => {
            err(console, &format!("{name}: {error}"));
            return 1;
        }
    };
    let Some(tool) = tool else {
        let tools = match client.tools() {
            Ok(tools) => tools,
            Err(error) => {
                err(console, &format!("{name}: {error}"));
                return 1;
            }
        };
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
    let arguments = match positional.get(2) {
        Some(raw) => {
            let text = if *raw == "-" {
                let mut buffer = String::new();
                if let Err(error) = std::io::stdin().read_to_string(&mut buffer) {
                    err(
                        console,
                        &match language {
                            barehand_core::config::Language::English => {
                                format!("Could not read the arguments from stdin ({error}).")
                            }
                            barehand_core::config::Language::Chinese => {
                                format!("无法从 stdin 读取参数（{error}）。")
                            }
                        },
                    );
                    return 2;
                }
                buffer
            } else {
                (*raw).to_owned()
            };
            match serde_json::from_str(text.trim()) {
                Ok(value) => value,
                Err(error) => {
                    err(
                        console,
                        &match language {
                            barehand_core::config::Language::English => {
                                format!("The arguments are not valid JSON ({error}).")
                            }
                            barehand_core::config::Language::Chinese => {
                                format!("参数不是有效的 JSON（{error}）。")
                            }
                        },
                    );
                    return 2;
                }
            }
        }
        None => serde_json::json!({}),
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

fn usable_server<'a>(
    config: &'a Config,
    name: &str,
    console: &mut Console,
    config_path: &Path,
    language: barehand_core::config::Language,
) -> Option<&'a McpServerConfig> {
    match config.mcp_servers.get(name).filter(|spec| spec.is_usable()) {
        Some(spec) => Some(spec),
        None => {
            err(
                console,
                &match language {
                    barehand_core::config::Language::English => format!(
                        "No MCP server is called {name:?}; read {} for the configured servers.",
                        config_path.display()
                    ),
                    barehand_core::config::Language::Chinese => format!(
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

fn err(console: &mut Console, text: &str) {
    let _ = console.write_stderr(text);
    let _ = console.write_stderr("\n");
}
