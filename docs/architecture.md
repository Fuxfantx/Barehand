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

The optional `barehand-app/fiatlux` feature adds [fiatlux](../crates/fiatlux) for GGUF discovery and cancellable on-demand file indexing. Its catalogue and preferences are independent of provider connections. Selecting a local model never routes the main draft to a remote provider; the inference runtime is not yet available.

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

1. [The app](../crates/barehand-app/src/lib.rs) selects an interface. The winit thread owns presentation state. [Dispatch](../crates/barehand-app/src/gui/dispatch.rs) gives a [media worker](../crates/barehand-app/src/gui/send_media.rs) the first session's staging directory or an existing session's new attachments. Only the current request can publish a stage. A turn worker sends events through a bounded FIFO with coalesced wakeups. The app keeps the draft until `InputAccepted` and a steer until `UserSteer`. Confirming exit cancels work but continues processing those receipts before saving unsent input.
2. [The runtime](../crates/barehand-agent/src/runtime.rs) validates the transcript, opens a protected journal writer and checks that the file did not change while it was being opened. It recovers stale counters from the journal, output files and meter notes. Separate tasks that need independent writers must use separate task directories.
3. The runtime derives one system prompt from the transcript path, model context window and input modalities. It builds the first-message context only if needed. A GUI turn records the user input and saves the transcript before network-dependent connection setup. The model-update slot is taken under a mutex; credential refresh is not performed under that mutex.
4. Before each model request the runtime checks for external edits, steering messages and model changes. Changes take effect on the next request, never halfway through an existing stream. The Context tab and runtime use the [same estimator](o200k.md). GUI, side chat, ACP and delegated turns snapshot the preference at turn creation. An append extends the previous estimate without rounding each fragment separately; edits invalidate the estimate. When context would overflow, reduction is tried on a separate copy. An intervening edit takes precedence.
5. The provider maps tool call IDs to short request-local IDs without rewriting the transcript. WinHTTP owns TLS, proxy support and connection pooling. SSE decoding preserves fragmented UTF-8 and dispatches on blank lines, not socket close. A protocol terminator can finish a response before TCP EOF. Non-object JSON keepalives are ignored. A structurally unreadable reply can receive one retry within the configured request budget before output, never after user-visible content or tool arguments.
   For opt-in Responses WebSockets, one agent turn exclusively owns a WinHTTP socket. It sends serial `response.create` messages and feeds the same Responses accumulator as SSE. Only a matching acknowledged input, projected output, tool IDs and request options allow `previous_response_id`; otherwise the client supplies the full local history. Connection age, route or credential changes invalidate reuse. No socket or parent ID is persisted, and an ambiguous disconnect is not replayed.
6. A shell call runs through the selected execution path. Its output is paired to the call by ID. The journal records what happened, while the transcript supplies the next request. A final reply, refusal, exhausted context, cancellation or error finishes the turn.

### Failure boundaries

- **Connection setup** belongs to the selected connection, not each retry. Retry budgets distinguish request failures and broken streams. Waiting for a remote network can outlast the normal retry count, but cancellation still applies. Only a resettable client can withdraw provisional output: for an explicit retryable Anthropic event or a gateway `upstream_stream_break` event. The latter follows the bounded stream retry budget and emits the normal retry warning. Neither a generic 502 nor a bare disconnect authorizes replay of partial output. ACP is append-only. No partial batch is dispatched.
- **WinHTTP is asynchronous.** A timeout does not prove a buffer is free. The request transfers outstanding storage to the callback owner until the handle-closing notification. Do not retry a POST merely because a pooled connection failed.
- **The shell is not a sandbox.** A non-shared process starts suspended and joins its Job Object before resuming. Polling readable bytes avoids blocking on a pipe held by a surviving descendant. A desktop turn reserves a launch handle, not a PowerShell process. The first tool command, interactive Shell tab or project script starts the shared ConPTY on a worker. Concurrent users of the same handle share the result. Fallback to a separate process is only safe before a command was submitted. An explicit shell environment policy selects separate filtered processes.

Shell receipts use `[exit <status>, <n>tok, <seconds>s]`. `n` is the local estimate for the complete `function_call_output` item: returned text, separator, receipt (including its own digits), and six framing tokens. It excludes omitted bytes and media and is not a provider billing counter. Trim and context-full recovery keep the original receipt followed by ` see journal.jsonl`; older receipts keep the fields they recorded.

## Three files, three different jobs

| File | Authority | What must remain true |
| --- | --- | --- |
| `session.json` | Menubar identity, title, project, model and connection snapshot | The directory identifies the session. A branch inherits the endpoint and wire settings, not a new live profile by accident. |
| `transcript.json` | Model-visible, editable context | Atomically replace it. External editors can change it during a model call; a partial edit must not silently become a new empty session. |
| `log/journal.jsonl` | User-visible history and exports | Readers accept single events and batches, and tolerate a torn line. An ordinary context edit does not rewrite history. An explicit rewind is different. |

[SessionStore](../crates/barehand-core/src/session.rs) prepares new data in a private sibling folder and publishes by rename. For background metadata edits, `update_meta` retries the field change against the latest version when another in-process writer wins publication. It does not serialize other processes. A branch copies journal records through the chosen reply, stopping before the next user even inside a batch. It copies stored attachments and auxiliary data, not the project working folder. See [backup and recovery](data-and-security.md).

Rewind checks the selected message and opens the histories and existing recovery files with delete access before restoring project files. Replacement bytes are staged and flushed before the restore, and file identities are checked again before publication. The renames are atomic **per file**, not one transaction across the history and working tree. A late failure after file restore reports the pre-restore backup id; a failed second history rename attempts to undo the first one without overwriting a concurrent edit.

## Checkpoints are independent of chat history

A working folder has one private Git repository; individual sessions hold their own `snapshots.json` turn indexes. Project objects may be borrowed through Git alternates. The private index disables text normalization, re-encoding, ident expansion and filters to preserve bytes. Large files, generated folders and nested repositories are outside checkpoint coverage.

The snapshot code serializes work on the same repository with a Windows file lock; independent repositories can proceed concurrently. Do not hold the snapshot lock while waiting for the model or running a tool. Unchanged staged trees reuse `HEAD` unless the same before-commit would refer to different ignored files. A turn retains its own before-entry: a late, discarded worker can remove only its own still-open record.

[Manual Trim](../crates/barehand-snapshot/src/trim.rs) takes that same lock without waiting. It pins both boundaries and the ignored-path blobs from live and trashed sessions before collecting unused data. Each boundary is a complete tree, so Git shallow boundaries let the private store drop obsolete ancestors without changing checkpoint IDs or rewriting session indexes. Project repositories are never maintenance targets.

The [restore planner](../crates/barehand-snapshot/src/restore.rs) compares the before, after and current files. A conversation rewind retains object ids and modes for the turn's paths, not their contents. Confirm checks the boundaries and current versions against the recovery snapshot, then overwrites only reviewed conflicts. Other local edits still go through the merge. This is distinct from an explicit **Overwrite** in Changes. See [file undo and rewind](user-guide.md#checkpoints-file-undo-rewind-and-branch).

## Following a frame

The native UI uses winit, egui and wgpu's DX12 backend. WebView2 is confined to browser tabs; its controllers run on a separate COM apartment. The UI does not synchronously join a worker that may be waiting for its parent window to process messages.

Workbench reads publish through single-request slots: replacing the receiver retires the old answer. A refreshable inventory can keep displaying its previous rows while dirty, but the presence of rows never suppresses a requested refresh. Window-owned file operations and Git writes are polled even when their original tab is hidden. Unopened drafts keep file descriptions; the selected draft loads its attachments on a worker. Queued media reserves its place before the write starts, so completion order cannot change message order.

[Profile writes](../crates/barehand-app/src/gui/profile.rs) coalesce settings, UI state, drafts, automatic titles and activity timestamps. A manual rename takes precedence over a late title. Opening the settings file waits for preceding saves, and shutdown orders the last save after the in-flight rename. The writer compares the on-disk settings with the last loaded or saved bytes before replacing the file. An external edit is not a new baseline until the next load.

- The [startup index](../crates/barehand-app/src/gui/session_index.rs) merges into the live list without undoing navigation, edits, archives or deletions made during the scan. The [menubar](../crates/barehand-app/src/gui/menubar.rs) locates visible rows from date runs. [Folder checks](../crates/barehand-app/src/gui/projects.rs) run separately from rendering. Display names never select a working folder. A new draft belongs to its project path until the first send transfers its editor state and pending imports to the new session ID.
- [History search](../crates/barehand-app/src/gui/search.rs) checks journals newest first. The two surfaces share a 64 MiB text-cache budget. Search stops after 200 matching conversations. A single worker owns the cache while scanning, so it can extend an unchanged prefix in place. Only complete records up to 4 MiB are indexed. During rapid edits a surface can reuse its metadata listing for up to three seconds; closing it or changing local metadata invalidates the listing.
- Input flows through [the Windows gesture driver](../vendor/winit/src/platform_impl/windows/event_loop/touchpad_wheel.rs), egui-winit and the scroll area. The viewport consumes gestures before layout; rendering, hit testing and text selection must agree on the same geometry.
- [Conversation layout](../crates/barehand-app/src/gui/conversation.rs) stores document-relative row tops. Versioned history has sparse checkpoints for settled pages. Simple off-screen paragraphs use the same font layout as visible text without building widgets. Open folds, asynchronous media and ongoing work can invalidate later heights. Selection must keep off-screen participants when needed.
- [Markdown](../crates/barehand-app/src/gui/markdown.rs) separates parsing, layout and painting. Inline code uses a common baseline and reuses the source glyph mesh. Long code blocks and tool output retain row offsets rather than a second mesh for every line. When text grows, the final unfinished line may need tokenization and wrapping again.

See [Development and tests](development.md) for commands and [local packaging](packaging-and-brand.md) for optimized builds.
