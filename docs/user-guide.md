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

For manual addresses, use an HTTP(S) base URL without embedded credentials, a query or a fragment. When fetching models or saving the form, Barehand requires HTTPS for public hosts. HTTP is allowed for loopback, private and link-local addresses, single-label names and `.localhost`, `.local` or `.internal` names. **HTTP sends messages and keys in clear text.** Use it only on a trusted network; a local-looking name does not guarantee a local destination.

Tips that prevent common surprises:

- **Context window is required.** If a fetched model reports none, open the model editor and enter its context window (and max output, if known). A turn refuses a model whose context window is missing instead of guessing.
- **Request too large (HTTP 413).** A provider can limit the size of the entire request, including images from earlier messages. Try fewer or smaller attachments, or start a new conversation. Barehand keeps your images and edits. Only an explicit token-limit error is treated as a full context window.
- **Catalogue refresh.** A saved model list takes precedence over automatic discovery. With an empty list, ChatGPT and Copilot can discover models at startup or after sign-in and refresh them when the picker opens (cached for 10 minutes in that window). Use **Fetch models** to update a saved list. Editing a connection discards outstanding results for its previous settings.
- **WebSockets (Responses only).** In Settings → Models, edit the provider and enable **WebSockets** only if the endpoint supports Responses over WebSockets. It is off by default (`supports_websockets` in the connection settings). The connection lasts for one agent turn and can carry consecutive tool results. Chat Completions, Anthropic and non-streaming requests keep using HTTP. An unsupported upgrade can fall back to HTTP before sending the prompt. HTTP and WebSockets use the same retry limits. If a stream drops before model output, Barehand can retry with the full input on a new connection. It does not automatically replay partial output, including reasoning and tool calls.
- **Multiple profiles per service.** One service can have several named connections (for example `chatgpt` and `chatgpt-work`), each with its own credentials, saved models and default effort. Further profiles must have a unique label.
- **Responses compatibility.** New Responses conversations send the fixed instructions as the first developer message. If the gateway rejects that layout, or the stream stalls or ends without usable output, Barehand tries top-level instructions once and remembers a working fallback. Heartbeats and provisional token counts do not reset the stream silence timeout. Once text, reasoning, a refusal or tool arguments arrive, Barehand does not replay the request. No transcript edit is needed.
- **Extra request fields.** A connection can carry an optional JSON object of extra request-body fields. They merge one level into requests, but protocol-owned fields (`model`, `messages`/`input`, `stream`, `tools`, tool choice, `functions`) are rejected so a typo cannot hijack the call.
- **Tool calling.** The terminal button beside model search controls the desktop tool catalogue. It starts on. Hover for **Tool calling enabled** or **Tool calling disabled**; a red slashed terminal means no tools are offered. Barehand remembers this preference in `ui.json` across conversations, including Side Chat. Changes apply to subsequent requests, not to a call already sent. Persistent always uses tools and hides the button without resetting your preference. This is not a sandbox or a switch for ACP or `-d`.
- **Model switching during a turn.** Picks in the model picker are staged until you close the menu. If you change the model mid-turn, the change applies before the *next* model call (never to a request already in flight) and records a yellow `New Model · <model>` note. An effort-only change is silent.

### Settings → General → Conversation

- **Token estimation** chooses the local estimate for Context, trimming, turn meters, reminders and shell receipts. **Fast** estimates about one token per four characters. **Typical** (default) counts text using [o200k_base](o200k.md). Message framing and media remain estimates. Switching updates Context immediately and applies to new turns; an active turn keeps its original setting. Provider usage and cost reports are unchanged.
- **Progress updates** controls the reminder sent during long stretches of quiet tool work. **Off** sends none. **Inject only** keeps the reminder in the transcript. **On** (default) sends the full reminder for one model call, then keeps just the first line in the conversation. `Uncached` counts new uncached input since the previous reminder (or turn start for the first one). Context is current; output and elapsed time remain turn totals. The end-of-turn `Uncached` is the increment since the preceding turn: the sum of uncached inputs across this turn’s calls, not the session total. A reminder is skipped if it would overflow the context window. At most three reminders are sent in a quiet stretch, at intervals of ten model steps or two minutes. A visible progress message resets the count.
- **Name conversations automatically** can be off, use the first message and reply (default), or follow each accepted user message. Hover or focus the single-message and stacked-message icons to see their labels. A queued message does not count until sent. Manual names are never replaced.
- **Reasoning summaries** use the same selectable text, spacing and colors as ordinary reasoning. Each summary starts on a new line; strong emphasis is rendered in bold.

## How a conversation works

Barehand's agent contract differs from traditional tool-calling harnesses:

- **The model edits its own context.** In addition to replying, the model is told it can edit the session's
  `transcript.json` to keep the context compact and relevant. Each model call reloads the transcript and
  merges external/model edits. The GUI never displays `transcript.json` directly; it renders the append-only
  journal (`log/journal.jsonl`), so your visible chat history stays complete even when the model trims its context.
  - Unsaved tool calls and results produced after the last saved transcript are preserved when a second external edit arrives before the next save.
  - If the API rejects an edited transcript (HTTP 400/422 for an invalid structure, such as an orphaned tool output), Barehand restores the last API-accepted transcript and re-appends what was added after the edit (new messages with attachments and completed tool calls/results). If the file has changed again during the request, Barehand leaves the newer version in place for you to review instead. Pending input survives restarts until an edit is accepted. Messages removed by a Rewind stay removed.
- **One shell tool.** The model is given a single `shell` tool with a required `description` argument. It runs
  PowerShell 7 if installed, otherwise Windows PowerShell 5.1, in the conversation's working folder.
- **First-message `<context>` block.** Once per conversation, the first user message carries environment facts
  (`os`, `cwd`, the session `journal` path, `git-repo` root if any, local date, and whether the configured
  project's root `AGENTS.md` exists). The block reports *whether* `AGENTS.md` exists — its text is **not** copied
  into the prompt. If you want the model to follow `AGENTS.md`, ask it to read that file, or let it read the file itself.
  Global instruction files, `CLAUDE.md` and Skills are not read.
- **Project vs. loose conversation.** Choosing a configured project sets the working folder to that project (or a subfolder you open inside it).
  A non-project conversation gets a managed working folder under `<Barehand home>\conversations\<id>`.
  Removing a project from the menu only removes the project label from its conversations; it never deletes your folder.
- **Settings → Workspaces → Trim.** **Space used** counts managed folders and private file snapshots, including snapshots of projects. A `+` means the count is incomplete. Confirm **Trim** to compact snapshots and permanently remove data no longer needed for undo. It keeps working files and all checkpoints still used by conversations, branches or Trash. Busy stores are skipped. There is no scheduled cleanup or age limit.
- **Move** adds a workspace's files to a new project. Enter the full path of a new folder outside the workspace. Barehand creates missing parent folders but won't overwrite an existing destination. **Copy** leaves the originals in place and skips `.git`. **Move** closes the workspace terminals and leaves an empty folder behind, so old links may break. Neither option moves the conversation or its history. Shared workspaces can only be copied.
- **Rename a project.** Choose **Rename** from its context menu or focus the project and press **F2**. Press **Enter** to save, **Esc** to cancel, or clear the name to restore the default. This changes only the display name. Search accepts both the display name and the folder name.
- **New conversation drafts.** **Ctrl+N** follows the project of the visible conversation. Each project keeps its own unsent text and attachments, even when two projects have the same name. Choose **Conversations** on the welcome screen for the separate loose draft, including a shared new-conversation draft saved by an older version.
- **Reorder the menu.** Drag a conversation, project, or conversation within its project to reorder that group. The drop preview uses Barehand’s eased, non-linear motion; the order is a menubar preference only and does not change project membership or chronological **View all** results.
- **Provider shortcut.** Turn off **Settings → Appearance → Interface → Show provider in menu** to hide the icon and name next to Settings. This does not change the active model or connection.
- **Select in View all.** Ctrl-click toggles rows. Shift-click selects a range in the displayed order; Ctrl+Shift adds a range. Click blank space or press Esc to clear the selection. Right-click a selected row or use its **…** menu to pin, mark unread, archive, export or delete together. In **All projects**, the targets are the sessions counted in the selected projects. Delete confirms the conversation count once. Batch exports ask for a folder and automatically number duplicate file names without overwriting existing files.
- **Menu preview lengths.** In **Settings → Appearance → Menu**, use −/+, drag a number or click it to type a value from 1 to 60. Changes take effect immediately. **Reset** restores 3 loose conversations, 6 sessions per expanded project and 4 projects. Pinned, search and **View all** are not limited. A selected item outside the preview still replaces the last row of its list.
- **Local Markdown in the Workbench browser.** Images resolve from the document directory, within the current project (or the document directory for a file outside the project). Click a standalone image to enlarge it; click again or press Escape to dismiss. Right-click for browser image commands. Missing or unsupported images show their descriptions. The sandbox never fetches remote images; standalone transcript exports do not read Markdown destinations.
- **Images in the Session Log.** Right-click an attachment or rendered local image to preview it, copy it, or copy its source. The viewer supports zoom, pan and Save As. Expanded reasoning, reasoning summaries and intermediate replies also display Markdown images. Click a linked image to open the destination’s link menu, or a standalone local image to view it. Outside the session's normal folders, replies can preview an image named by its absolute local drive path or `file:///` URL (including escaped spaces and UTF-8 names). This does not grant file actions. Barehand saves a thumbnail, not a backup: the viewer shows the original if its preview still matches, otherwise the saved thumbnail. A branch keeps previews through the selected reply. Web images appear as text links and are never downloaded automatically.
- **Local links.** Click a file or folder to see its menu. For paths in the working folder, managed worktrees, session folder or system temp folder, choose **Show in Files**, **Open in default app**, **Show in Explorer** or **Copy path**. **Open in workbench** is also available for supported files. **Show in Explorer** selects a file or opens a folder directly. Outside those folders you can copy the path, but Explorer can only open a folder or select a file at an explicitly named absolute location, without symlink or `..` redirection.
- **Extra preview folders.** For an explicit local file link outside those locations, choose **Allow folder and preview…**. Check the project and folder in the confirmation. If the file can be previewed, Barehand remembers that folder and its subfolders for future link previews in this project. This does not add `@` suggestions, grant shell permissions or change automatic image loading. Drive roots, network shares and redirected paths are not eligible.
- **Managing extra folders.** `/allow-dir PATH` adds a preview folder. `/revoke-dir PATH` removes that grant, leaving `@` suggestions intact. `/add-dir PATH` adds suggestions only; `/remove-dir PATH` removes both entries for that folder. Omit the path to choose a folder. To remove an offline folder, type its full path. Revoking a grant does not close open tabs or remove access through another root.
- **Settings → About → Where things are** also has
  **Open file** for `config.json`, which waits for pending saves and creates a file with the current defaults only if the file does not exist. If you edit the file externally, restart Barehand before changing settings in the window. When Barehand detects a different file on disk it leaves that version in place instead of saving over it.

### Sending, queueing and stopping

- **Enter** sends when idle and **queues** while a turn is running. **Shift+Enter** inserts a newline. **Esc** stops a running reply. Waiting messages appear as bubbles above the composer, separate from command output. A line under each group says whether attachments are being prepared, the messages will enter the next model call, or they wait until this turn ends.
- While a message is being prepared, **Stop** or **Esc** cancels preparation without clearing your draft. A cancelled first message does not create an empty conversation in history or Trash. Edits you make while sending stay in the composer. If the working folder is unavailable, reconnect it before retrying.
- Drag across the waiting preview or expand it to select and copy the full text. Stopping after a reply but before file comparison finishes returns unsent follow-ups to the original draft.
- The queue card lets you take a queued message back for editing. A queued message offers **Send now** (including with attachments), which steers it into the running turn before its next model call. A steered message appears in the timeline as an amber **Steer** node (like a model-switch mark): collapsed to its title by default, expandable to show the full message text and attachment links (`Image 1`, `Image 2`, `Audio Clip 1`, file name — one per line). A queued message that never got injected is offered as a follow-up rather than dropped.
- **Model changes while queued:** if you pick another model, effort or connection while a turn is running, queued follow-ups use the new model, effort and connection before they are sent. If that new connection cannot be used (disconnected, missing API key, missing context window), the queued message is **returned unsent to the composer** with an explanation rather than being sent to the previous model.
- Images taken back from the queue load in their original positions. Wait for them to finish loading before sending. If an image is unavailable, remove it or add a replacement before sending the rest of the message.
- **Steer with Undo guarantee:** the first turn of a new session starts its file checkpoint in the background and waits at most 5 seconds at its first shell command (a turn that cannot get a checkpoint in time runs with a notice that this turn cannot be undone). Every later turn prepares its checkpoint before the model starts; if that checkpoint cannot be prepared, the turn stops before your message is sent rather than running without undo.
- Automatic retries are configurable under **Settings → General → Task Execution** (request retries, stream retries, stream silence timeout, retry budget and **Wait for the network**). An ambiguous disconnect after output starts stops the turn. If an Anthropic stream explicitly reports a transient error, the desktop app and delegates can discard the provisional output and retry within the stream limit. No tool from the failed attempt runs. While a retry is in flight, an amber-tinted notice with a warning mark shows its countdown; a failed turn shows a red warning mark beside ordinary readable text and a quiet **Try again** button.
- **Leave mode** (first row under **Settings → General → Task Execution**) keeps Windows awake while tasks are running: **Off** (normal power policy), **Prevent sleep** (system stays awake, screen may turn off) or **Keep awake** (system and display stay on). It applies while GUI turns are running or while any headless `barehand -d` instance is active.
- **Tool output suggestion** immediately below Leave mode sets the token budget suggested in the shell description (positive integer, default **1800**, `tool_output_suggestion` in `config.json`). It applies to new GUI, delegate and ACP turns. It is not a truncation limit.
- If the model's context window fills up, Barehand first tries reducing the *transcript* (keeping the latest three tool-call groups verbatim and shortening older commands to `[summarized] <description>` plus a pointer to `journal.jsonl`, and pruning old meter notes). Your visible journal and UI keep the full commands and outputs. If the context still does not fit, the turn ends with a Context Full error.

### Side Chat (`Ctrl+Enter`)

Side Chat uses a temporary transcript separate from the main conversation. It creates no menubar entry and does not append its messages to the main journal. Unlike [FreeHand’s tool-free `/btw`](limitations-and-differences.md#moving-to-barehand), Side Chat can run commands in the same working folder and change real files. A blank conversation with no project uses a temporary working folder instead.

- Press **Ctrl+Enter** with text in the composer to ask a side question. Side Chat is text-only.
- **Settings → General → Side Chat** lets you use the session model or the default provider’s default model, start fresh or inherit the main conversation, and choose **Medium** or the model selector’s **Current** effort. The defaults are **Session**, **Inherit current**, and **Current**. If the chosen level is unavailable, Side Chat prefers the next higher supported level.
- **New** omits the main transcript and journal reference, not the working folder or project instructions. **Inherit current** sends a copy of the conversation to the selected model, which may be on a different provider.
- Only one Side Chat worker runs per lane at a time. Clearing the input and pressing **Ctrl+Enter** while a lane is running cancels it.
- While the composer input is empty, the lane's progress and final reply appear in the composer's placeholder area. Typing anything in the composer immediately takes precedence. Switching to another conversation discards a finished reply when its composer leaves the screen; lanes do not survive an app restart.
- Pressing **Ctrl+Enter** with an **empty** composer and an idle lane runs the **Side Chat default prompt** (a local note-taking / memory-dreaming pass that maintains the `# Thoughts` section of `AGENTS.md` and suggests five next steps). You can edit or disable this empty-send behaviour under **Settings → General → Side Chat**.

### Attachments, slash commands and find

- **Attachments:** paste with `Ctrl+V` (or the right-click Paste menu), drag files onto the composer, or attach files through the picker. Pasting checks the clipboard in priority order: files copied in Explorer (`CF_HDROP`, native audio/image files attach directly as media and other files attach as ordinary file attachments), then a native clipboard image or audio clip (`CF_WAVE`), then plain text insertion. Large clipboard images and audio load in the background. If the clipboard changes before the import starts, paste again; Barehand will not silently attach the replacement.
  - `Shift+Insert` also pastes. Use `Ctrl+Shift+V` for **text only**. Files and images are prepared in the background; the Send button shows progress. You can switch conversations while they load. They stay with the draft that requested them.
  - For Text-only models, attached images/audio are omitted from native media parts on the wire and given as local file paths where applicable. Text+Images models receive image data; Full-modality models can also receive audio inline on protocols that support audio (`wav`/`mp3`). Switching to a narrower-modality model omits unsupported image/audio parts only from outgoing model requests — they stay in `transcript.json` and are automatically included again when you switch back to a model that supports them.
  - Typing `@` at the start of a word suggests files in the current working folder (bounded listing; hidden and build folders skipped). Use either `/` or `\` in a path. The list shows up to 30 suggestions, with filename matches first.
- **Slash commands:** `/new`, `/add-dir`, `/remove-dir`, `/allow-dir`, `/revoke-dir`, `/model`, `/effort`, `/diff`, `/undo`, `/rewind`, `/context`, `/rename`, `/export`, `/copy`, `/pin`, `/archive`, `/mcp`, `/settings`, `/help` (`Ctrl+/`) and more are built in. Press `/` in the composer to browse them.
  - `/init` and `/review` are message commands, and you can add your own Markdown files to `<Barehand home>\commands\` (by default `%USERPROFILE%\.barehand\commands`). File names become command names (use simple names without spaces). Project-level `.barehand/commands` or `.freehand/commands` folders are **not** scanned, and personal commands never replace built-in app slash commands. Each Markdown file and its expanded prompt must fit within 2 MiB. `$ARGUMENTS` inserts the text following the command; without a placeholder, Barehand appends that text as a separate paragraph.
  - `!` shell-prefixed chat commands are not supported; run shell commands in the Workbench Terminal.
- A final reply shows local time and average decode speed, e.g. **14:32 · 26.4 tok/s**. We divide the reported output tokens by the combined first-to-last output intervals of measurable calls, excluding first-output latency, tools and retries. A call needs output at least 50 ms from both ends of its stream. Usage snapshots, buffered replies and hidden reasoning represented only by a summary or a token count do not establish decode time. Untimed calls (including older journal records) never inflate measured calls. If none qualify, **~12.3 tok/s** estimates output over the whole turn including waits; **Decode TPS not available** means there is not enough data for either rate.
- Hover over a sent message to see its local send time next to the message actions. When scrolling through a long code block, **Copy** stays at the top and copies the entire block.
- **Cite selected log text.** Right-click a selection in the Session Log and choose **Cite in Composer** to append a quoted, undoable block to the composer without losing the existing draft selection.
- **Find (`Ctrl+F`):** by default searches user messages, steered messages and final replies; click the bubble icon on the left of the find bar (it switches to a list icon) to search the whole journal including reasoning, tool calls, notes and intermediate steps. Closing and reopening find resets to the default scope. Matches unfold work that hides the current match and highlight the matched glyphs.
- **Reasoning summaries:** click **Reasoning · 2 Phases** to read a provider’s summary, then click the heading again to collapse it. The number counts summary parts, not individual paragraphs. Older conversations without part counts use paragraph breaks as an estimate. Barehand’s own notes start with `[BH]`; a yellow dot and yellow text flag warnings such as a rejected transcript edit.
- **Persistent (`∞`):** the last, narrow segment is available on Responses models that list `persistent` among their reasoning efforts. Add the value in the model editor if the service supports it. Chat Completions and Anthropic do not offer it. Both signed-in and custom API connections use [OpenAI Persistent reasoning](https://developers.openai.com/api/docs/guides/persistent-reasoning). Barehand requests `reasoning.experimental.persistent.deadline: "24h"` without setting `reasoning.effort`. It never falls back to another effort on rejection.
  - The service sets the deadline. Tool calls, reconnects and Steer do not start a new task. Near expiry Barehand appends a `configuration_update` after the complete set of tool results. If the service instead rejects those results before output with `reasoning_deadline_exceeded`, Barehand can resubmit them once with the update, without running the tools again. Only a returned deadline changes the time limit. A response cut off mid-generation is not replayed.
  - The service reads time using its hosted `clock`. A local `sleep` can wait up to 12 hours. The timeline shows the remaining time and records how long the wait lasted and whether it elapsed, was interrupted by new input or was cancelled. Use **Steer** to wake a wait with a new instruction; **Stop** cancels the task.

## Checkpoints, file undo, Rewind and Branch

Barehand separates **conversation history** from **file changes**.

### Per-turn checkpoints (Workbench → Changes)

- When available, checkpoints use a **private Git repository** shared by sessions in the same working folder. The checkpoint mechanism does not commit to your project's branch. Commands run by the model and actions in the Git panel can still change that repository.
- In **Workbench → Changes** you can inspect a turn's diff and undo its file edits:
  - **Keep my later edits** (default merge policy): uses a three-way merge between the files before the turn, after the turn, and right now. Overlapping edits leave conflict markers rather than silently discarding your hand edits.
  - **Overwrite**: replaces files with the checkpoint state, after first committing the current state as a backup inside the private snapshot repository.
  - Undo can remove files created during the turn. Files over 1 MiB, generated folders such as `node_modules/` and `.venv/`, and nested Git repositories are excluded from checkpoints. Keep separate backups of important files. If a file was removed in the turn and a path now holds an excluded, unbacked-up file (or a link/junction) that snapshots could not back up, undo is blocked rather than overwriting it without a recovery copy.
  - Changes undo is for files only. It does not rewind the conversation transcript.
  - If another program has locked a file against replacement, close that file and try again. A restore checks the whole plan before writing. If a write still fails partway through, Barehand attempts to roll back just the files it tried to change. It skips unexpected replacements, including concurrent edits. Keep the recovery ID in the error and inspect the working folder before retrying, especially if rollback was incomplete.

### Rewind, Try again and Branch

- **Rewind** (on a user message): truncates the conversation's journal and transcript back to that message, puts the message text and attachments back into the composer for editing, and can optionally restore the turn's before-checkpoint and drop later checkpoints. Barehand checks that the message and its attachments are still available before rewinding. If the selected journal entry changed, reopen the conversation before choosing it again.
  - By default, Rewind changes only the conversation. It does not wait for a file preview or discard file checkpoints. Select **Revert file changes** to check the affected paths. You can clear it while the check runs. Review the file list before confirming: **the marked conflicts** will be overwritten or removed. Other files keep compatible later edits. If a target changes after the preview, reopen Rewind to review it again.
- **Try again** (on the latest failed turn): continues from the saved transcript, including completed tool results. It does not rewind, duplicate the input, or replace your draft. If the request fails again, both the existing journal and the context are preserved.
- **Branch in a new conversation** starts a new history through the selected reply. It keeps the connection settings and copies stored images, audio, command outputs, run state and checkpoint list. It does **not** create a separate working folder or restore project files to their state at that reply.
- Rewind and Branch use the current transcript when they can still identify the message. If an edit during a turn removed it or made repeated messages ambiguous, Barehand can recover the context saved before the corresponding input. Manual deletions between turns apply to the saved context too. Older conversations without a saved boundary still require a matching message.
  - This history is local to the session (`.state/rewind.jsonl`). It can include earlier prompts, attachments and tool results. Editing the live transcript is not a way to erase the session log or all stored copies.

## Workbench tabs

Drag the divider between the Session Log and the docked Workbench to resize it. Double-click the divider to restore the default width. Barehand remembers your preference, limits the visible width to fit the window and uses an overlay on narrow screens.

The right-side Workbench has a single selector at the top: **Changes**, **Context**, **Files**, **Git**, **Shell**, plus any open browser tabs and **New tab**. When the Workbench fills a narrow window, use the arrow next to Minimize to return to the conversation.

- **Changes** — per-turn diffs and file undo.
- **Context** — inspect `transcript.json` with item kinds, estimated token counts and previews. While visible it updates automatically when the transcript changes. Confirm **Trim** while idle or working. During a turn it runs before the next model call or at turn end, without interrupting the current call or splitting a tool batch. It uses the context-full fallback: older tool commands become descriptions and outputs become exit codes. The last three tool groups, latest meter and complete Session Log are preserved. Choose **Copy path**, then paste the path into an external editor's Open dialog.
- **Files** — browse the working folder and session data, filter by relative path, or run an explicit `package.json` script in the terminal. Hover or focus a row to replace its size (or age in **Recently modified** order) with the file menu. Right-click anywhere on a row to open the same menu. The filter accepts `/` and `\`, skips `.git` folders and searches beyond the 2,000 entries shown per folder. It checks up to 10,000 entries and shows up to 200 matches. A notice indicates an incomplete search, including folders that could not be read. **Open** (also double-click) uses the Windows default application. **Open in workbench** appears for supported files and opens them in a Browser tab. Other actions include **Open in editor**, **Save a copy**, **Show in Explorer** and **Copy path**.
- **Git** — stage/unstage, diffs, commit, branch switch/create/delete, fetch/pull/push, stash/pop, discard, remotes and worktrees. Pull requests use the GitHub CLI (`gh`) when installed, otherwise offer to open GitHub's compare page.
  - Git actions run in the background against the folder where you started them. Switching tabs or conversations does not redirect an action to a different repository. Wait for a running file operation to finish before starting another one.
  - If Git rejects a quick commit, reopening the action in the same working folder offers your edited message. This is separate from the staged-commit draft in the Git tab.
- Barehand invokes the system `git` on `PATH`. Your Git configuration, hooks, content filters and signing settings still apply.
  - Quick commit refuses unresolved index conflicts before staging. Commit and push recheck the branch and push destination; if a hook changes either after committing, the commit stays local. Review unfamiliar repositories before using Git actions because hooks and filters can execute code.
- **Shell (Terminal)** — opens PowerShell on demand when you first use the tab, launch a project script or the model needs the shared shell. A text-only exchange does not start PowerShell just to reserve a terminal. Hiding the panel does not stop running commands. By default you can see and type in the same terminal the shell tool uses. With `shell_environment_policy` in `config.json`, model commands run in separate filtered processes instead (the Terminal keeps its own environment).
- **Browser tabs (`New tab`)** — temporary tabs hosted by WebView2. Enter a URL, a file URI or an absolute Windows path. Quoted paths and UNC paths work. Bare local hosts default to HTTP; public sites default to HTTPS. WebView2 and Windows decide which protocols can open and may ask for a handler. Script bookmarks do not run.
  - Right-click the address or press `Shift+F10` for the standard editing commands and **Paste and go**. Notices appear as toasts.
  - Right-click the page for navigation, address and document actions. Right-click a link, image, selection or editable field for its own commands. In a conversation, **Cite in Composer** inserts selected page text as a quote without sending it.
  - Local DOCX, XLSX and PPTX files and their macro-enabled counterparts get a read-only text and table preview. Sheets and slides follow the document's order. Use **Open with the system app** for full formatting or older formats. The preview does not run macros, recalculate formulas or upload the file.
  - Up to 8 tabs per conversation context; only the **2 most recently used** WebView2 pages stay live. Selecting an evicted tab reloads its last URL — unsaved form inputs, JavaScript state and back/forward history on that page are lost. (Hidden pages are also placed in a low-memory target.)
  - The WebView2 profile is isolated from your normal browser but is **persistent, not incognito**; cookies and cache survive in that profile.
  - Browser tabs handle user-initiated popups; unsolicited popups are blocked. Web links in the Session Log offer **Open in workbench** or **Open in browser** rather than navigating immediately.

## Window, close confirmation and notifications

- **Moving the window:** drag an empty part of the title bar to move the window, or double-click it to maximize or restore the window.
- **Closing while work is running:** if a turn or Side Chat is running, closing the window (title bar Close, Alt+F4, taskbar, etc.) arms a **5-second confirmation** showing `Click Close Again to Exit`. Close again within that window to exit and cancel running work.
- **Closing during a file operation:** wait for a workspace transfer, project detachment, queued image save, file restore, branch switch, conversation copy, export or rewind to finish. You can close Settings during a folder operation without interrupting it.
- **Notifications:** reply toasts are **in-app** toasts (clickable to open their conversation), not Windows Action Center notifications. The taskbar button can flash and a system notice sound can play when enabled (sound is off by default).

## Keyboard shortcuts

Eleven actions are remappable in **Settings → Shortcuts**. Only non-default chords are saved. Recording requires Ctrl or Alt plus one character key (optionally Shift); bare keys, function keys, duplicates and reserved combinations are rejected. `Esc` cancels recording.

| Action | Default |
|---|---|
| New Conversation | `Ctrl+N` |
| Go anywhere (switcher) | `Ctrl+K` |
| Settings | `Ctrl+,` |
| Find in conversation | `Ctrl+F` |
| Show or hide the menu | `Ctrl+B` |
| Files (Workbench) | `Alt+1` |
| Git (Workbench) | `Alt+2` |
| Shell (Workbench) | `Ctrl+J` |
| Activity / Tasks | `Alt+4` |
| Health / About | `Alt+5` |
| Show or hide the workbench | `Ctrl+Alt+B` |

Fixed shortcuts shown in Settings (not remappable):

| Shortcut | Action |
|---|---|
| `F2` | Rename the focused project or the current conversation |
| `Ctrl+/` | Keys and commands help (Settings → Shortcuts) |
| `Up` / `Down` | Recall sent messages in the composer |
| `Enter` / `Shift+Enter` | Send or queue / New line |
| `Esc` | Stop a reply (or dismiss an open popup) |
| `Ctrl+Enter` | Send Side Chat; with empty input, stop a running Side Chat or run the Side Chat default prompt |
| Browser tab controls | `Ctrl+L`, `Ctrl+T`, `Ctrl+W`, `Ctrl+Tab`, `Ctrl+Shift+Tab`, `Ctrl+R`/`F5`, `Alt+Left`/`Alt+Right` when the Browser tab is focused |

## Everyday problems and where to look

- **"Model has no context window" or "Context window is required"**: open **Settings → Models**, edit the model entry and fill in **Context window**.
- **"PowerShell 7 or Windows PowerShell 5.1 was not found"**: install PowerShell 7 (`pwsh`) or ensure `WindowsPowerShell\v1.0\powershell.exe` is present on `PATH` / standard install paths.
- **Context Full**: switch to a model with a larger window or start a new conversation. To trim the transcript manually, stop the turn, choose **Context → Copy path**, and [back up the file](data-and-security.md#backing-up-and-restoring-your-data) before editing it outside Barehand.
- **Settings or config looks broken**: Barehand keeps `config.backup.json` (last readable config) and preserves an unreadable config as `config.invalid-<timestamp>.json`. Check **Settings → About** for the recovery status and a copyable plain-text diagnostic report.
- **Trash**: choose **Restore** to return a conversation to its previous list (including Archived). **Delete for good** is irreversible. In its confirmation dialog, enter the exact conversation ID and press **Enter** or click **Delete for good**. Alternatively, with the field empty, click the confirmation button three times in quick succession. The second click changes it to green; if it returns to red, the shortcut has timed out.
- **A conversation disappeared**: look in **Settings → Trash** (deleted conversations are moved to `<Barehand home>\trash` until permanently deleted there). Archived conversations are available via the command palette's **Archived conversations** action.
- **Git pull/push/commit fails**: try the same command in a normal terminal. Barehand uses the system `git` and its credential helpers; repository hooks, signing keys or network authentication errors come from that environment.
