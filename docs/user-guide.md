# User Guide

Barehand is a portable Windows desktop application. One executable provides the GUI, the headless
delegate (`-d`), the Agent Client Protocol agent (`--acp`), and the MCP helper (`-u`). For command-line
details see [CLI and integrations](cli-and-integrations.md); for storage and safety details see
[Data, backup and security](data-and-security.md).

## Running Barehand

1. Use Windows 11 on an ARM64 or x64 machine.
   - [Build from source](development.md) for ARM64 on Windows on Arm, or x64 on Intel/AMD PCs.
   - Barehand is built with a statically linked MSVC CRT, so the Visual C++ Redistributable is not required.
   - The WebView2 runtime is only needed if you open browser tabs in the Workbench. Windows 11 ships it by default.
2. Run `barehand.exe` with no arguments.
   - Double-clicking opens the desktop window. Starting Barehand again brings that window forward, even if you changed `BAREHAND_HOME`. Exit the first window before switching profiles.
3. Data is stored in `%USERPROFILE%\.barehand` unless you set `BAREHAND_HOME`. Running the EXE from another folder does not move its data.

### First-run model setup

Open **Settings → Models** (default `Ctrl+,`). A model entry must have a context window size before a turn
can run. You can connect in several ways:

| Connection kind | How authentication works | Notes |
|---|---|---|
| **GitHub Copilot** | GitHub device flow; the GitHub token is stored in Windows Credential Manager and exchanged for a short-lived Copilot token before calls. | Model list comes from your live Copilot account (`/models`). |
| **ChatGPT** | Browser PKCE sign-in (Codex-compatible flow, callback `http://localhost:1455/auth/callback`); refresh token kept in Credential Manager. | Model list comes from the Codex backend plan catalogue. Usage page plan limits require the Codex CLI's app server. |
| **Google Vertex AI** | Uses Google Cloud Application Default Credentials (`authorized_user` ADC or `gcloud auth print-access-token`). | Enter the full OpenAI-compatible Vertex endpoint URL and type model IDs. `vertex-claude` posts Anthropic Messages to `:streamRawPredict`. Service-account ADC files fall back to `gcloud`. |
| **Custom API** | Enter the base URL, the service's protocol (OpenAI Chat Completions, OpenAI Responses or Anthropic Messages) and the API key if required. | Use this for an API key, an API gateway or a local server such as Ollama or LM Studio. The `Provider ID` you choose becomes part of the command-line model reference. |

Tips that prevent common surprises:

- **Context window is required.** If a fetched model reports none, open the model editor and enter its context window (and max output, if known). A turn refuses a model whose context window is missing instead of guessing.
- **Catalogue refresh.** ChatGPT and Copilot catalogues refresh at startup, after saving a sign-in connection, and when the model picker opens (cached for 10 minutes). For API-key and Custom API connections, click **Fetch models** to read `/models` when the endpoint supports it.
- **Multiple profiles per service.** One service can have several named connections (for example `chatgpt` and `chatgpt-work`), each with its own credentials, saved models and default effort. Further profiles must have a unique label.
- **Extra request fields.** A connection can carry an optional JSON object of extra request-body fields. They merge one level into requests, but protocol-owned fields (`model`, `messages`/`input`, `stream`, `tools`, tool choice, `functions`) are rejected so a typo cannot hijack the call.
- **Model switching during a turn.** Picks in the model picker are staged until you close the menu. If you change the model mid-turn, the change applies before the *next* model call (never to a request already in flight) and records a yellow `New Model · <model>` note. An effort-only change is silent.

## How a conversation works

Barehand's agent contract differs from traditional tool-calling harnesses:

- **The model edits its own context.** In addition to replying, the model is told it can edit the session's
  `transcript.json` to keep the context compact and relevant. Each model call reloads the transcript and
  merges external/model edits. The GUI never displays `transcript.json` directly; it renders the append-only
  journal (`log/journal.jsonl`), so your visible chat history stays complete even when the model trims its context.
- **One shell tool.** The model is given a single `shell` tool with a required `description` argument. It runs
  PowerShell 7 if installed, otherwise Windows PowerShell 5.1, in the conversation's working folder.
- **First-message `<context>` block.** Once per conversation, the first user message carries environment facts
  (`os`, `cwd`, the session `journal` path, `git-repo` root if any, local date, and whether the configured
  project's root `AGENTS.md` exists). The block reports *whether* `AGENTS.md` exists — its text is **not** copied
  into the prompt. If you want the model to follow `AGENTS.md`, ask it to read that file, or let it read the file itself.
  Global instruction files, `CLAUDE.md` and Skills are not read.
- **Project vs. loose conversation.** Choosing a configured project sets the working folder to that project (or a subfolder you open inside it).
  A non-project conversation gets a managed working folder under `<Barehand home>\conversations\<id>`.
  Removing a project from the sidebar only removes the project label from its conversations; it never deletes your folder.

### Sending, queueing and stopping

- **Enter** sends when idle and **queues** while a turn is running. **Shift+Enter** inserts a newline. **Esc** stops a running reply.
- The queue card lets you take a queued message back for editing. A text-only queued message also offers **Send now**, which inserts it into the running turn before its next model call. A queued message that never got injected is offered as a follow-up rather than dropped.
- Automatic retries are configurable under **Settings → General → Task Execution** (request retries, empty-stream retries, stream silence timeout, retry budget and **Wait for the network**). Once any reply text, reasoning, summary or tool call has started streaming, automatic replay stops to avoid mixed or duplicated actions.
- If the model's context window fills up, Barehand first tries reducing the *transcript* (keeping the latest three tool-call groups verbatim and shortening older commands to `[summarized] <description>` plus a pointer to `journal.jsonl`, and pruning old meter notes). Your visible journal and UI keep the full commands and outputs. If the context still does not fit, the turn ends with a Context Full error.

### Side Chat (`Ctrl+Enter`)

Side Chat is a lightweight, in-memory side lane attached to one conversation's composer. It never creates a
session in the sidebar and never writes into the main transcript or main journal.

- Press **Ctrl+Enter** with text in the composer to ask a side question. Side Chat uses the composer's currently selected model and effort, and refuses attachments.
- Only one Side Chat worker runs per lane at a time. Clearing the input and pressing **Ctrl+Enter** while a lane is running cancels it.
- While the composer input is empty, the lane's progress and final reply appear in the composer's placeholder area. Typing anything in the composer immediately takes precedence. Switching to another conversation discards a finished reply when its composer leaves the screen; lanes do not survive an app restart.
- Pressing **Ctrl+Enter** with an **empty** composer and an idle lane runs the **Side Chat default prompt** (a local note-taking / memory-dreaming pass that maintains the `# Thoughts` section of `AGENTS.md` and suggests five next steps). You can edit or disable this empty-send behaviour under **Settings → General → Side Chat**.

### Attachments, slash commands and find

- **Attachments:** paste images with `Ctrl+V`, drag files onto the composer, or attach files through the picker.
  - For Text-only models, attached images/audio are given as local file paths. Text+Images models receive image data; Full-modality models can also receive audio inline on protocols that support audio (`wav`/`mp3`).
  - Typing `@` at the start of a word suggests files in the current working folder (bounded listing; hidden and build folders skipped).
- **Slash commands:** `/new`, `/add-dir`, `/remove-dir`, `/model`, `/effort`, `/diff`, `/undo`, `/rewind`, `/context`, `/rename`, `/export`, `/copy`, `/pin`, `/archive`, `/mcp`, `/settings`, `/help` (`Ctrl+/`) and more are built in. Press `/` in the composer to browse them.
  - `/init` and `/review` are message commands, and you can add your own Markdown files to `<Barehand home>\commands\` (by default `%USERPROFILE%\.barehand\commands`). File names become command names (use simple names without spaces). Project-level `.barehand/commands` or `.freehand/commands` folders are **not** scanned, and personal commands never replace built-in app slash commands.
  - `!` shell-prefixed chat commands are not supported; run shell commands in the Workbench Terminal.
- **Find (`Ctrl+F`):** searches visible transcript occurrences, unfolds work that hides the current match and highlights the matched glyphs. Occurrences can be stepped through with the find bar.

## Checkpoints, file undo, Rewind and Branch

Barehand separates **conversation history** from **file changes**.

### Per-turn checkpoints (Workbench → Changes)

- When available, checkpoints use a **private Git repository** shared by sessions in the same working folder. The checkpoint mechanism does not commit to your project's branch. Commands run by the model and actions in the Git panel can still change that repository.
- In **Workbench → Changes** you can inspect a turn's diff and undo its file edits:
  - **Keep my later edits** (default merge policy): uses a three-way merge between the files before the turn, after the turn, and right now. Overlapping edits leave conflict markers rather than silently discarding your hand edits.
  - **Overwrite**: replaces files with the checkpoint state, after first committing the current state as a backup inside the private snapshot repository.
  - Undo can remove files created during the turn. Files over 1 MiB, generated folders such as `node_modules/` and `.venv/`, and nested Git repositories are excluded from checkpoints. Keep separate backups of important files.
  - Changes undo is for files only. It does not rewind the conversation transcript.

### Rewind, Try again and Branch

- **Rewind** (on a user message): truncates the conversation's journal and transcript back to that message, puts the message text and images back into the composer for editing, and can optionally restore the turn's before-checkpoint and drop later checkpoints.
- **Try again** (on a failed turn): rewinds the conversation back to before its last user message and resends the same text and images. It does **not** restore files or checkpoints.
- **Branch in a new conversation** starts a new history through the selected reply. It keeps the connection settings and copies stored images, audio, command outputs, run state and checkpoint list. It does **not** create a separate working folder or restore project files to their state at that reply.

## Workbench tabs

The right-side Workbench has a single selector at the top: **Changes**, **Context**, **Files**, **Git**, **Shell**, plus any open browser tabs and **New tab**.

- **Changes** — per-turn diffs and file undo.
- **Context** — a read-only view of `transcript.json` with item kinds, estimated token counts and previews. Choose **Copy path**, then paste the path into an external editor's Open dialog.
- **Files** — lazy folder tree of the working folder and session data, name filtering, Open / Open in editor / Save a copy / Show in Explorer / Copy path, and explicit `package.json` script launching in the terminal. Double-clicking a file opens it in its Windows default application. Barehand does not render local HTML/PDF files inside Files; only HTTP(S) browser tabs use WebView2.
- **Git** — stage/unstage, diffs, commit, branch switch/create/delete, fetch/pull/push, stash/pop, discard, remotes and worktrees. Pull requests use the GitHub CLI (`gh`) when installed, otherwise offer to open GitHub's compare page.
  - Barehand invokes the system `git` on `PATH`. Your Git configuration, hooks, content filters and signing settings still apply.
  - Push targets the displayed branch. Review unfamiliar repositories before using Git actions because hooks and filters can execute code.
- **Shell (Terminal)** — a ConPTY PowerShell terminal with an in-process Rust VT renderer. By default it shares one PowerShell session with the shell tool: model commands run in the terminal you see and you can type alongside them. If you configure `shell_environment_policy` in `config.json`, model commands run in separate filtered processes instead of the shared terminal (the Terminal keeps its own environment).
- **Browser tabs (`New tab`)** — temporary HTTP(S) tabs hosted in the installed WebView2 runtime.
  - Up to 8 tabs per conversation context; only the **2 most recently used** WebView2 pages stay live. Selecting an evicted tab reloads its last URL — unsaved form inputs, JavaScript state and back/forward history on that page are lost. (Hidden pages are also placed in a low-memory target.)
  - The WebView2 profile is isolated from your normal browser but is **persistent, not incognito**; cookies and cache survive in that profile.
  - User-initiated HTTP(S) popups open as tabs; non-HTTP(S) protocols and unsolicited popups are blocked. Model links clicked in replies offer **Open in Preview** or **Open in browser** rather than navigating immediately.

## Window, close confirmation and notifications

- **Moving the window:** drag an empty part of the title bar to move the window, or double-click it to maximize or restore the window.
- **Closing while work is running:** if a turn or Side Chat is running, closing the window (title bar Close, Alt+F4, taskbar, etc.) arms a **5-second confirmation** showing `Click Close Again to Exit`. Close again within that window to exit and cancel running work.
- **Notifications:** reply toasts are **in-app** toasts (clickable to open their conversation), not Windows Action Center notifications. The taskbar button can flash and a system notice sound can play when enabled (sound is off by default).

## Keyboard shortcuts

Eleven actions are remappable in **Settings → Shortcuts**. Only non-default chords are saved. Recording requires Ctrl or Alt plus one character key (optionally Shift); bare keys, function keys, duplicates and reserved combinations are rejected. `Esc` cancels recording.

| Action | Default |
|---|---|
| New Conversation | `Ctrl+N` |
| Go anywhere (switcher) | `Ctrl+K` |
| Settings | `Ctrl+,` |
| Find in conversation | `Ctrl+F` |
| Show or hide sidebar | `Ctrl+B` |
| Files (Workbench) | `Alt+1` |
| Git (Workbench) | `Alt+2` |
| Terminal (Workbench) | `Ctrl+J` |
| Activity / Tasks | `Alt+4` |
| Health / About | `Alt+5` |
| Side panel (Workbench drawer) | `Ctrl+Alt+B` |

Fixed shortcuts shown in Settings (not remappable):

| Shortcut | Action |
|---|---|
| `F2` | Rename current conversation |
| `Ctrl+/` | Keys and commands help (Settings → Shortcuts) |
| `Up` / `Down` | Recall sent messages in the composer |
| `Enter` / `Shift+Enter` | Send or queue / New line |
| `Esc` | Stop a reply (or dismiss an open popup) |
| `Ctrl+Enter` | Send Side Chat; with empty input, stop a running Side Chat or run the Side Chat default prompt |
| Browser tab controls | `Ctrl+L`, `Ctrl+T`, `Ctrl+W`, `Ctrl+Tab`, `Ctrl+Shift+Tab`, `Ctrl+R`/`F5`, `Alt+Left`/`Alt+Right` when Preview is focused |

## Everyday problems and where to look

- **"Model has no context window" or "Context window is required"**: open **Settings → Models**, edit the model entry and fill in **Context window**.
- **"PowerShell 7 or Windows PowerShell 5.1 was not found"**: install PowerShell 7 (`pwsh`) or ensure `WindowsPowerShell\v1.0\powershell.exe` is present on `PATH` / standard install paths.
- **Context Full**: switch to a model with a larger window or start a new conversation. To trim the transcript manually, stop the turn, choose **Context → Copy path**, and [back up the file](data-and-security.md#backing-up-and-restoring-your-data) before editing it outside Barehand.
- **Settings or config looks broken**: Barehand keeps `config.backup.json` (last readable config) and preserves an unreadable config as `config.invalid-<timestamp>.json`. Check **Settings → About** for the recovery status and a copyable plain-text diagnostic report.
- **A conversation disappeared**: look in **Settings → Trash** (deleted conversations are moved to `<Barehand home>\trash` until permanently deleted there). Archived conversations are available via the command palette's **Archived conversations** action.
- **Git pull/push/commit fails**: try the same command in a normal terminal. Barehand uses the system `git` and its credential helpers; repository hooks, signing keys or network authentication errors come from that environment.
