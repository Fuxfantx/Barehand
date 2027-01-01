# Known limits and differences from FreeHand

[Barehand](../README.md) shares [FreeHand’s](https://github.com/microsoft/FreeHand) idea of giving the model a shell, control of its context and a meter. It is a separate Windows application, not a drop-in distribution of FreeHand. Do not point it at a FreeHand profile or assume upstream flags, session formats, plugins or benchmark results apply.

## Moving to Barehand

| If you use… | What changes here |
| --- | --- |
| A Bash-based workflow | Use PowerShell 7 or Windows PowerShell 5.1. Quoting, paths and process handling differ. In the desktop app the Shell tab normally shares the model's console. |
| An interactive terminal or browser front end | Launch the native desktop app. There is no interactive TUI or `web` server. For scripts use `-d` with a transcript; for editors use `--acp`. [CLI reference](cli-and-integrations.md) |
| An OpenAI-compatible gateway | Add **Custom API** and choose the matching wire protocol. Use a separate connection for each endpoint. A model must have a known context window. |
| Repository instructions or tools | The first user message reports whether a configured project root contains `AGENTS.md`; it does not include the file contents. Ask the model to read it. Barehand does not scan project Skills, MCP configurations or slash-command directories. |
| [FreeHand’s `/btw` command](https://github.com/microsoft/FreeHand/commit/3d81132c25c8ca6cb282017b1e36f5fb9ad62c50) | **Out of scope by design.** Barehand uses [Side Chat](user-guide.md#side-chat-ctrlenter) (`Ctrl+Enter`) instead. Unlike `/btw`, which answers without tools, Side Chat can run commands and change files in the shared working folder. Its conversation history is separate. |
| Several branches of a task | Branches have separate history, not separate working trees. Use a Git worktree if you need independent files. |
| Multiple desktop profiles | A Windows login session has one normal GUI instance. A different `BAREHAND_HOME` does not create a second window or credential store. |

## Before relying on a feature

- **File recovery:** checkpoints exclude nested Git repositories, generated folders and files over 1 MiB. A merge can leave conflict markers. Try again does not undo earlier file changes. Keep independent backups and review [restore behavior](user-guide.md#checkpoints-file-undo-rewind-and-branch).
- **Context:** the log is not what the model sees. When a request would exceed the window, older tool traffic and meter notes may be reduced in the transcript. If it still does not fit, the turn stops. Editing away earlier replies can prevent branching at those replies. If the API rejects a manually edited transcript (HTTP 400/422), Barehand restores the last accepted context plus the items added after the edit.
- **Search and rendering:** the log searches stored text rather than bitmap contents. An occurrence in a very long, partly rendered item can land at the item instead of the exact line. Formulas are images, not selectable MathML. First layout and cross-widget selections can still be expensive on long histories.
- **Attachments and drafts:** supported modalities depend on the model and API. A path on your PC is not a file a remote model can read by itself. Save fresh image pastes before closing. Images returned from the queue or a rewind can survive restart only while the original session files remain available.
- **Providers:** the ChatGPT sign-in callback needs local port 1455. The optional plan-limit display uses the Codex CLI. For Vertex AI, enter model IDs manually. Service-account files require an external Google Cloud login rather than local JWT signing.
- **Browser:** Files and Session Log menus offer **Open in workbench** after checking the reader and a sample of the file. A damaged file or an unsupported codec can still fail to load. UTF-8 text with no native viewer opens as plain text (up to 8 MiB). Use the system app for other formats. WebView2 handles PDF directly; Markdown uses Barehand’s styled HTML renderer. Local Word, Excel and PowerPoint Open XML previews show text and tables, not original page layout, graphics or interactive content. At most two pages stay live; returning to an evicted tab reloads it, losing unsaved form state. The separate profile retains cookies and cache.
- **Trust:** the desktop and delegate modes have no per-command approval prompt. PowerShell can work outside the selected folder. Git hooks, filters, MCP servers and lifecycle hooks may execute code. [Review the security model](data-and-security.md#security-model-and-safety-boundaries).

Barehand has no built-in updater. Exit the application before switching to a new local build. Keep your data folder separate from the build directory.
