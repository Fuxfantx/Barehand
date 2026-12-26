# Architecture

Barehand has one executable and one agent loop. The GUI and ACP sessions use the session store; a delegate works beside the transcript supplied by the caller. The MCP helper is a client, not a model turn.

```text
Desktop / ACP / delegate                 MCP helper
          │                                  │
     barehand-app ────────────────────── barehand-mcp
          │                                  │
     barehand-agent ── barehand-provider ── barehand-http ── WinHTTP
          │
          ├── barehand-core       transcript, journal, session state
          ├── barehand-snapshot   private Git checkpoints
          └── barehand-shell      PowerShell or shared terminal
```

## Where to make a change

| Crate | Owns |
| --- | --- |
| [app](../crates/barehand-app/src/) | Entry points, CLI parsing, provider sign-in, model discovery, export, rewind and `gui/` (conversation, Markdown, composer, settings and workbench). |
| [agent](../crates/barehand-agent/src/) | Turn orchestration, tool execution, steering, prompt synchronization, edits, metering, cancellation and retry decisions. |
| [core](../crates/barehand-core/src/) | Data layouts, path validation, configuration, transcript operations, journal format, service definitions and cancellation tokens. No window or network. |
| [provider](../crates/barehand-provider/src/) | Chat Completions, Responses and Anthropic Messages. Converts transcript items to requests and response events back into one completion type. |
| [http](../crates/barehand-http/src/) | WinHTTP handle ownership, streaming callbacks, SSE framing, timeouts, retry classification and backoff. |
| [shell](../crates/barehand-shell/src/) | Interpreter discovery, scripts, environment filtering, pipe handling and Windows Job Objects. |
| [terminal](../crates/barehand-terminal/src/) | ConPTY, VT parser, primary and alternate screen buffers, scrollback, keyboard encoding and row rendering. |
| [snapshot](../crates/barehand-snapshot/src/) | System Git subprocesses, private object store, turn index, diffs, restore planning and merges. |
| [mcp](../crates/barehand-mcp/src/) | MCP JSON-RPC client over stdio and streamable HTTP, server configuration expansion and result formatting. |
| [ui](../crates/barehand-ui/src/) | Typography, color tokens, widgets, icons, motion and brand artwork. |
| [platform](../crates/barehand-platform/src/) | Windows services: credentials, dialogs, console, clipboard, drag-out, locks, process leases, font mappings, window helpers and WebView2. |

The workspace denies unsafe code by default. Keep native ownership rules at the Windows boundaries, not in application layout code. The [vendor guide](../vendor/README-solidcraft.md) describes the local UI forks and their invariants.

## Follow a user message

1. [The app](../crates/barehand-app/src/lib.rs) selects an interface. The GUI owns its presentation state on the winit event thread. A turn worker sends events back through a channel, with wakeups for the window. Side Chat has its own temporary state and cancellation token.
2. [The runtime](../crates/barehand-agent/src/runtime.rs) validates the transcript, opens a protected journal writer and checks that the file did not change while it was being opened. It recovers stale counters from the journal, output files and meter notes. Separate tasks that need independent writers must use separate task directories.
3. The runtime derives one system prompt from the transcript path, model context window and input modalities. It builds the first-message context only if needed. A GUI turn records the user input and saves the transcript before network-dependent connection setup. The model-update slot is taken under a mutex; credential refresh is not performed under that mutex.
4. Before each model request the runtime checks for external edits, steering messages and model changes. Changes take effect on the next request, never halfway through an existing stream. When context would overflow, reduction is tried on a separate copy. An intervening edit takes precedence.
5. The provider maps tool call IDs to short request-local IDs without rewriting the transcript. WinHTTP owns TLS, proxy support and connection pooling. SSE decoding preserves fragmented UTF-8 and dispatches on blank lines, not socket close. A protocol terminator can finish a response before TCP EOF.
6. A shell call runs through the selected execution path. Its output is paired to the call by ID. The journal records what happened, while the transcript supplies the next request. A final reply, refusal, exhausted context, cancellation or error finishes the turn.

### Failure boundaries

- **Connection setup** belongs to the selected connection, not each retry. Retry budgets distinguish request failures and broken streams. Waiting for a remote network can outlast the normal retry count, but cancellation still applies. Once text, reasoning or tool output becomes visible, automatic replay could duplicate work and is not safe.
- **WinHTTP is asynchronous.** A timeout does not prove a buffer is free. The request transfers outstanding storage to the callback owner until the handle-closing notification. Do not retry a POST merely because a pooled connection failed.
- **The shell is not a sandbox.** A non-shared process starts suspended and joins its Job Object before resuming. Polling readable bytes avoids blocking on a pipe held by a surviving descendant. The default desktop shell uses a shared PowerShell session in ConPTY; an explicit shell environment policy selects separate filtered processes.

## Three files, three different jobs

| File | Authority | What must remain true |
| --- | --- | --- |
| `session.json` | Sidebar identity, title, project, model and connection snapshot | The directory identifies the session. A branch inherits the endpoint and wire settings, not a new live profile by accident. |
| `transcript.json` | Model-visible, editable context | Atomically replace it. External editors can change it during a model call; a partial edit must not silently become a new empty session. |
| `log/journal.jsonl` | User-visible history and exports | Readers accept single events and batches, and tolerate a torn line. An ordinary context edit does not rewrite history. An explicit rewind is different. |

[SessionStore](../crates/barehand-core/src/session.rs) prepares new data in a private sibling folder and publishes by rename. A branch copies journal records through the chosen reply, stopping before the next user even inside a batch. It copies stored attachments and auxiliary data, not the project working folder. See [backup and recovery](data-and-security.md).

## Checkpoints are independent of chat history

A working folder has one private Git repository; individual sessions hold their own `snapshots.json` turn indexes. Project objects may be borrowed through Git alternates. The private index disables text normalization, re-encoding, ident expansion and filters to preserve bytes. Large files, generated folders and nested repositories are outside checkpoint coverage.

The snapshot code serializes work on the same repository with a Windows file lock; independent repositories can proceed concurrently. Do not hold the snapshot lock while waiting for the model or running a tool. A turn retains its own before-entry: if the index loses that record, recovery verifies the original Git object instead of looking up a possibly non-unique commit subject. A late, discarded worker can remove only its own still-open record. Restore plans compare the before, after and current files. Merge can produce conflict markers; force restore first records a backup. See [file undo and rewind](user-guide.md#checkpoints-file-undo-rewind-and-branch).

## Following a frame

The native UI uses winit, egui and wgpu's DX12 backend. WebView2 is confined to browser tabs; its controllers run on a separate COM apartment. The UI does not synchronously join a worker that may be waiting for its parent window to process messages.

Workbench reads publish through single-request slots: replacing the receiver retires the old answer. A refreshable inventory can keep displaying its previous rows while dirty, but the presence of rows never suppresses a requested refresh. Window-owned file operations and Git writes are polled even when their original tab is hidden. UI state and draft writes coalesce while another write is outstanding; shutdown orders the last save after the in-flight rename.

- Input flows through [the Windows gesture driver](../vendor/winit/src/platform_impl/windows/event_loop/touchpad_wheel.rs), egui-winit and the scroll area. The viewport consumes gestures before layout; rendering, hit testing and text selection must agree on the same geometry.
- [Conversation layout](../crates/barehand-app/src/gui/conversation.rs) stores document-relative row tops. Versioned history has sparse checkpoints for settled pages. Open folds, asynchronous media and ongoing work can invalidate later heights. Selection must keep off-screen participants when needed.
- [Markdown](../crates/barehand-app/src/gui/markdown.rs) separates parsing, layout and painting. Inline code uses a common baseline and reuses the source glyph mesh. Long code blocks and tool output retain row offsets rather than a second mesh for every line. When text grows, the final unfinished line may need tokenization and wrapping again.

See [Development and tests](development.md) for commands and [local packaging](packaging-and-brand.md) for optimized builds.
