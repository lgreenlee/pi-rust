# pi-rust

A native Rust coding agent for local models. The installed harness is one Linux executable. Model inference runs on a separately managed OpenAI-compatible server.

## Run

Point Pi-Rust at a local server that supports chat completions and tool calls. Replace MODEL_ID with a model shown by `--list-models`.

```sh
export PI_RUST_BASE_URL=http://127.0.0.1:8080/v1
pi-rust --list-models
pi-rust --model local/MODEL_ID
pi-rust --model local/MODEL_ID -p 'Explain this project'
pi-rust --continue
```

The model client supports HTTP on loopback and literal private LAN addresses. It connects directly to the selected socket and rejects redirects. The operator controls the inference server. Pi-style profiles in `~/.pi/agent/models.json` can also select the Responses API. `PI_CODING_AGENT_DIR` selects another configuration directory.

The tested Linux x86-64 release links to glibc and libgcc. The Bash tool invokes `/bin/bash` and uses `/bin/kill` to cancel a process group. The full-screen terminal is part of the executable. Optional search tools use system ripgrep when installed or GNU grep and find. A GPU, model weights, and inference software belong on the model server. The default coding workflow runs from the Rust executable and these system utilities. Node is optional for local extensions. Both the build and runtime use zero npm packages.

## Local JavaScript and TypeScript extensions

Extension execution starts **off**. In the interactive terminal, run these commands to inspect, enable, or disable it. Supply the absolute path to a separately installed Node.js executable with synchronous module hooks and native TypeScript stripping (tested with Node 25.3.0).

```text
/extensions status
/extensions enable /absolute/path/to/node
/extensions disable
```

Enabling loads local extensions immediately and saves the choice in the user profile’s `pi-rust.json`. Disabling terminates this session’s host and persists across restarts. `--no-extensions` skips loading for one invocation and can be used to enter the terminal if an enabled extension fails to load. Project settings and `-e` cannot enable the engine.

Once enabled, the application discovers files in `~/.pi/agent/extensions` and, for trusted projects, `.pi/extensions`. Explicit `-e path` adds an individual file or extension directory. Local extensions run with the owner’s permissions. The host supports registering tools and slash commands, the common Pi/TypeBox schema helpers, the session context, and selected agent and tool events including blocking a tool call. Interactive extensions can display selections, confirmations, input dialogs, text editors, text widgets, notifications, and footer status. Custom components receive render, resize, and keyboard events inline or in a positioned overlay. Pi’s upstream `overlay-test.ts` example runs unchanged with the included keyboard, width, and cursor helpers. RPC clients can receive extension UI requests, reply to dialogs, or let them time out. Unsupported event registration fails during loading. Ordinary imports resolve local files, Node built-ins and the built-in adapter for supported Pi API names. There is no npm install or package lookup step.

## Terminal selection and paste

Drag to select visible text and use your terminal’s Copy and Paste commands (often Ctrl+Shift+C and Ctrl+Shift+V on Linux, or Command+C and Command+V on macOS). Bracketed paste inserts multiline text as one edit. Press Enter to submit. Ctrl+C clears the editor. Ctrl+X copies the last reply through OSC 52 if the terminal permits it.

In full screen, use the wheel or Page Up and Page Down to scroll. Drag with the left mouse button to highlight text. Hold the drag at the top or bottom of the conversation to scroll further. Press Ctrl+Shift+C or Ctrl+C to copy the highlighted rows through OSC 52. Use Ctrl+C if the terminal intercepts Ctrl+Shift+C. Ctrl+Y pastes the selection into Pi even if the terminal blocks clipboard access. Escape or a click clears the highlight. Alt+M remains available for native terminal selection. Prompts and replies wrap at whitespace. Only words wider than the available row need to split.

## MCP codemode trial

Start with `pi-rust --codemode`. With no MCP servers configured, try “Use codemode to compute 37 times 89 in JavaScript.” For the isolated two-server-call demo, run `python3 tests/codemode.py --binary "$(command -v pi-rust)" --live --model PROVIDER/MODEL_ID` from this checkout. Choose a model from your local profile. The demo uses synthetic readings.

This switch adds a JavaScript tool and routes deferred discovery through it for this run. Direct MCP tools remain available. Scripts can inspect `ALL_TOOLS`, call `searchTools` or `describeTool`, and await `tools[name](args)`. They receive full MCP results. Use `return` or `text(value)` for output. Only the script's output or errors go into the conversation. The UI and JSON events can still show nested results. Scripts can return sensitive data. Calls can change real systems and do not roll back on error.

Use `--tools 'codemode,mcp__example__*'` to restrict tool selection to codemode and the named server. Hidden and excluded tools stay unavailable. Each invocation gets a fresh process. Nested MCP calls use the extension permission hooks and run serially. Scripts have no built-in shell, file, extension-tool or model access. No cross-script storage or image forwarding is implemented.

The worker needs Linux x86-64, Bubblewrap with user namespaces, prlimit and the managed Node executable in `~/.local/share/pi-node/current/bin/node`. It mounts only the executable and its shared libraries in a read-only root, with an empty environment and isolated network. It fails closed if launch fails. The execution budget is 60 seconds including nested MCP waits, checked cooperatively during host operations. Every worker-to-host JSON line (including encoding and newline) is limited to 1 MiB. V8 old space is 256 MiB and process virtual address space is 2 GiB.

## Coding workflows

- Interactive terminal, print, JSON event stream, and line-delimited RPC modes. The default terminal opens a full-screen conversation above a multiline editor and a two-line footer. Type `/` for commands, press Ctrl+L for the model picker, Ctrl+O for tool details, and Escape to interrupt a turn or shell. The editor supports history, path completion, bracketed paste, an external editor, steering, and follow-ups. The model and thinking selectors accept Ctrl+S to save the default. Load a custom theme with `--theme PATH --use-theme NAME`. Set shortcuts in `keybindings.json` in the agent profile. Use `--tui-mode regular` for inline display. Run `pi-rust --help` for CLI options and `/hotkeys` for terminal controls.
- Read, Bash, edit and write tools retain the user's ordinary permissions. Optional tools include grep, find, ls and PowerShell. PowerShell needs an installed `pwsh` and accepts an absolute `PI_RUST_PWSH` path. Pi’s `defaultTools` setting and the `--tools`, `--exclude-tools` and `--no-tools` flags control the built-in tool offer.
- Pi version 3 session files, resume, import, tree navigation, fork, clone, local-model compaction, and HTML or JSONL export. Use `--no-session` for in-memory turns.
- Project instructions, Markdown skills, prompt templates, and configured MCP servers over stdio or HTTP. HTTP MCP uses the host’s curl and supports configured headers, session IDs, JSON and SSE replies. Direct tools are offered at startup. Deferred tools are offered after `tool_search` and restored on session resume. Project-local resources follow the Pi trust store or an explicit `-a` for the current run.
- The Rust library exposes the agent loop used by the CLI. RPC includes streaming, abort, steering and follow-up queues, retry controls, model and thinking-level cycling, session queries and streamed Bash commands.

### Starting fresh

Use `/clear` to open a new session without the current conversation. Use `/carry` to bring the complete last turn into a fresh session, including the request, tool calls, results and reply. The selected model reviews earlier messages in the active branch, including history before compaction, using the last request as its focus. Only the review and the last turn carry over. Add a focus such as `/carry remaining tasks` to guide the summary. The new session displays the carried context and waits for your next prompt. Cancelling or failing to summarize leaves the current session active.

Both commands keep saved sessions available through `/resume`. With `--no-session`, the old conversation is discarded when the switch succeeds.

### Token counters and rolling compaction

The terminal footer shows cumulative uncached input (↑), output (↓), cache reads (R) and cache writes (W). `ctx` is the current request's measured token count, including cached input. `CH` is that request's cache-hit percentage. Some providers report usage while generating, including during tool calls and summary passes. Providers that supply usage at completion update the counters then. A question mark means the current context size has yet to be measured.

At session startup, before each prompt and before manual compaction, pi-rust reads the selected server's advertised model window and respects a smaller configured `contextWindow`. If startup metadata is unavailable, the session uses the configured window or a smaller saved window for that model. It checks the budget before each inference, including tool continuations. The latest matching measured usage supplies the baseline. New messages and requests without measurements use a wire-size estimate. Compaction leaves room for the requested output. The existing `compaction.reserveTokens` and `compaction.keepRecentTokens` settings default to 16,384 and 20,000.

When history needs to shrink, pi-rust summarizes older messages in chronological batches, passing each summary into the next batch. It preserves the current user request and complete recent tool exchanges. The JSONL checkpoint becomes active after every batch succeeds. The original entries remain in the session. An input-context rejection can also trigger compaction and retry the pending inference. `/compact [focus]` requests a checkpoint manually, and `/settings compaction off` disables automatic compaction.

### Compatibility

The pi-rust target excludes Pi’s hosted session sharing (`/share`) and bug reporting (`/bug`). An earlier inventory covered 24 local terminal command names, 33 RPC command names, and eight built-in tool names in Pi 1.5.2. Behavioral compatibility is tracked separately. The terminal layout was compared with the installed Pi 1.6.0 executable. Known gaps include terminal image rendering, advanced table layouts and syntax highlighting, some editor and selector interactions, the remaining extension SDK and Pi TUI component library, MCP resources and OAuth, full upstream codemode parity, and provider-specific workflows such as model downloads. Markdown headings, fenced code blocks, tables, lists, blockquotes, horizontal rules, inline code/bold/italic and links render in the terminal; tables and code blocks are clipped to the available width and cells are truncated rather than wrapped. Cloud model inference is excluded by design.

## Build and install

From the checkout, use a Rust toolchain with Cargo and a linker, a POSIX shell, and Python 3.11+ for source verification. The toolchain tested here is Rust 1.93.1.

```sh
./scripts/build
./scripts/install
```

The build verifies the pinned manifests and individual bytes of every vendored crate before invoking Cargo in frozen, offline mode. The three direct dependencies are `serde_json`, `termion`, and `unicode-width`. The Linux default build compiles nine external crates. All fifteen external packages in the lockfile, including conditional packages, are vendored. Build and installation use zero npm packages. The installer atomically replaces `~/.local/bin/pi-rust` with the built executable.

The lockfile and file hashes protect the build against substituted dependency sources, assuming the checkout and toolchain are trusted. Shell commands and explicitly configured external tools run with the owner's permissions.

## Verification

```sh
cargo test --frozen
cargo clippy --frozen --all-targets -- -D warnings
python3 -B tests/compatibility.py --binary target/release/pi-rust
python3 -B tests/rpc-features.py --binary target/release/pi-rust
python3 -B tests/rolling-compaction.py --binary target/release/pi-rust
python3 -B tests/local-features.py --binary target/release/pi-rust
python3 -B tests/extensions.py --binary target/release/pi-rust --engine /absolute/path/to/node
python3 -B tests/terminal-ui.py --binary target/release/pi-rust --engine /absolute/path/to/node
```

The compatibility fixture copies just the executable into an isolated directory. It compares the four default tool schemas, model-facing conversation, event ordering, and session entry types with a recorded Pi 1.5.2 turn. It also exercises RPC, the interactive terminal, session fork, compaction, resume and export. The fixture starts a temporary loopback model server. The terminal suite uses tmux to check actual rendered cells, keybindings, dialogs, a tool turn, shell cancellation, resize, and resume. tmux and the test model are verification tools. Pass `--reference /absolute/path/to/pi` to run the same streamed file-read turn against both executables and compare the rendered editor, command menu, and collapsed and expanded results.
