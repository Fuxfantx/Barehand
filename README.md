<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/barehand-dark.png">
    <img src="docs/assets/barehand-light.png" width="490" alt="Barehand. Give the model a barehand!">
  </picture>
</p>

<p align="center"><strong>English</strong> · <a href="README.zh-CN.md">简体中文</a></p>

# Barehand

**A native Windows 11 workspace for an agent that uses PowerShell and manages its own context.**

Ask for a change, watch the commands run, and inspect the diff next to the conversation. Barehand gives the model one shell tool, an editable transcript and a usage meter. You get a separate session log, so a model can trim its working context without taking your copy of the conversation with it.

Barehand is an independent Rust implementation inspired by [Microsoft FreeHand](https://github.com/microsoft/FreeHand). One executable runs the desktop app, headless tasks, an ACP agent for editors and an MCP client. There is no Electron, Node.js or Python runtime to install for Barehand itself.

[Quick start](#quick-start) · [Models](#connect-a-model) · [Command line](#command-line) · [Data and security](docs/data-and-security.md) · [Documentation](docs/README.md)

> [!WARNING]
> **There is no sandbox.** In the desktop app and headless mode, commands run with your Windows permissions without asking for approval each time. Use a disposable VM or a separate restricted account for unfamiliar repositories. Checkpoints cannot undo network requests, secret disclosure or every file change.

## Barehand in 45 seconds

https://github.com/user-attachments/assets/f30e002c-112a-41d8-9a87-510797fb12ef

## Quick start

1. [Build Barehand from source](#build-from-source) on Windows 11 and run `barehand.exe`. The repository provides source code only.
2. Open **Settings → Models** (`Ctrl+,`), add a connection and select a model. If its context window is missing, enter the size reported by the provider.
3. Open a trusted project folder. Try a small, verifiable task:

   > Find where this project parses command-line arguments. Add a test for a missing argument, run the relevant tests, and show me the change.

4. Expand a **Worked** entry to review the command and output. Open **Workbench → Changes** to inspect the file diff. `Esc` stops a running turn. `Ctrl+F` searches this conversation.

Barehand uses PowerShell 7 when available and falls back to Windows PowerShell 5.1. Install [Git for Windows](https://git-scm.com/download/win) for checkpoints and Git operations. Only browser tabs use the system WebView2 Runtime; the desktop interface is rendered natively.

## Connect a model

| What you have | Choose in Settings → Models |
| --- | --- |
| A ChatGPT or GitHub Copilot account | **ChatGPT** or **GitHub Copilot**. Complete sign-in and choose a model the account offers. |
| A Google Cloud project | **Vertex AI** or **Vertex AI Claude**. Configure the endpoint and an authorized Google Cloud identity. |
| An API key, gateway or local server such as Ollama or LM Studio | **Custom API**. Set the base URL and select OpenAI Chat Completions, OpenAI Responses or Anthropic Messages. Fetch the model list or enter an ID manually. |

A connection can have its own endpoint, model list and reasoning effort. A model change during a turn takes effect on the next request. See the [user guide](docs/user-guide.md) for setup and [compatibility notes](docs/limitations-and-differences.md) for provider-specific limits.

## Work in a conversation

| I want to… | Use |
| --- | --- |
| See what the model can still read | **Context** shows the editable transcript. **Session Log** shows the recorded history. |
| Ask a separate question | Type it and press `Ctrl+Enter` for **Side Chat**. [FreeHand’s `/btw` is out of scope](docs/limitations-and-differences.md#moving-to-barehand). An empty composer can run a configurable note-taking prompt that writes to `AGENTS.md`. |
| Review a command or switch to manual work | Open **Shell** (`Ctrl+J`). By default the model and the visible terminal share a PowerShell session. |
| Try another approach | **Branch** at a reply. History forks, but both conversations work in the **same folder**. |
| Go back | **Changes** undoes file edits. **Rewind** takes the conversation back to a user message and can also restore files. |
| Find another session or a command | `Ctrl+K` opens the switcher. Type `/` in the composer to browse commands. |

Sessions live under `%USERPROFILE%\.barehand` unless you set `BAREHAND_HOME`. This changes the data folder, not Windows permissions or the credential store. Back up your project **and** the [session data](docs/data-and-security.md) before migrating.

## Command line

From the folder containing the executable:

```powershell
.\barehand.exe --help          # Show options and locally configured models
.\barehand.exe -d .\task.json  # Run one turn; write the result back to the transcript
.\barehand.exe --acp           # Serve ACP v1 over stdin/stdout
.\barehand.exe -u files        # List tools on an MCP server configured as 'files'
```

`-d` takes an existing UTF-8 JSON transcript, not a prompt string. Its result goes into the file, not stdout. See [CLI and integrations](docs/cli-and-integrations.md) for a working example, exit codes and permission handling.

## Build from source

On Windows 11, install Rust via [rustup](https://rustup.rs/), the MSVC C++ build tools for your target and the Windows SDK. From this checkout:

```powershell
cargo build --locked --release -p barehand-app
.\target\release\barehand.exe
```

The repository pins the Rust toolchain. Cargo builds for the host architecture by default. The [development guide](docs/development.md) covers cross-compilation and local tests. See [architecture](docs/architecture.md) for a code overview.

Add `--features fiatlux` to preview local GGUF discovery and model preferences under Settings → Fiatlux. Inference is not available yet.

## Feedback

Barehand is not currently accepting external pull requests. To [report a bug](CONTRIBUTING.md#reporting-a-bug), open a [GitHub issue](https://github.com/Fuxfantx/Barehand/issues). Please [report security concerns privately](SECURITY.md).

## License and credits

[MIT](LICENSE-MIT) · [Notices](NOTICE) · [Attribution](ATTRIBUTION.md) · [Third-party licenses](LICENSES/)

Barehand adapts parts of FreeHand's design and artwork under its MIT license. It is not affiliated with or endorsed by Microsoft, the FreeHand project, SolidCraft or any model provider. Upstream benchmark results do not describe Barehand.
