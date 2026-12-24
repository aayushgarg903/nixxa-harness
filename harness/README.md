# harness — shows and wires

The `nixxa` binary: the ratatui TUI and the composition root that picks concrete modules and plugs them into the controller.

| | |
|---|---|
| **Owns** | `main`, config loading, TUI layout/widgets, keybindings, approval prompts, event rendering, wiring |
| **Does not own** | Any agent logic |
| **Contract** | Implements `ApprovalPort`, `EventSink` |
| **Depends on** | all modules (wiring only) |
| **Comes alive** | Stage 2 |

See [ARCHITECTURE.md](../ARCHITECTURE.md) for how this module fits the whole.

## Unattended CI

From a trusted Git checkout root, with `nixxa-sandboxd` beside `nixxa` and bubblewrap
available on Linux:

```sh
nixxa run --ci --task 'Fix the spelling in the guide' --steps 12 --allow-edits \
  --output ../results --events ../results/events.jsonl
nixxa --verify ../results/audit.jsonl
```

- `--task` takes literal text or an existing regular UTF-8 file. Supply a key in the
  environment, never in the task: `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY`,
  `MISTRAL_API_KEY` or `GROQ_API_KEY`. With multiple keys, choose `--provider anthropic`,
  `gemini`, `openai`, `mistral` or `groq`; an absent or ambiguous key is an error.
  Set `NIXXA_MODEL` to the provider's model ID. Only Claude has a default and uses
  `NIXXA_EFFORT`. CI never opens the model picker or saves a model choice.
  `--fake` uses the scripted brain and fake sandbox on any OS; no
  key, network or workspace edits. Neither mode opens personal knowledge or history.
- Configure at least one positive `--steps`, `--tokens`, `--minutes`, `--cost-usd`
  (fractional dollars accepted), or a Stage 14 `[budgets]` entry in `AGENTS.md` or
  `policy.toml`. Lowest wins. One turn per run, including account spend only in this
  run's memory store. Limits are checked between steps, not mid-request. Unknown
  costs are a floor: pair cost with a step cap.
- Prompts are denied and recorded. `--allow-edits` pre-authorizes ordinary reads,
  listings, writes and patches as Auto. Mandatory asks, plans and shell commands are
  still denied. Project restrictions apply, plus protection for `.git`, `.gitmodules`
  and `.gitattributes` at every depth and `.github` at the root. No fallback to the host.
- Complete events go to stdout unless `--events` names a new file. `--output`
  (default `.nixxa-ci`) receives `audit.jsonl`, `summary.md` and `changes.patch`.
  Use fresh paths **outside** the checkout. The patch includes existing changes
  against HEAD and non-ignored new files, not the current output files. Use a clean
  workspace without secrets. Treat all artifacts as private; keep the summary's audit
  head separately. A possible secret blocks publication, marks the summary failed
  and exits 1. Text patches are redacted. Git binary patches are scanned using the
  unencoded diff and withheld in full on a match.
- Exit **0**: turn completed (individual actions can be denied); **1**: runtime,
  provider, sandbox or output failure; **2**: invalid invocation, task, policy or
  missing budget; **3**: stopped at a budget, with artifacts.

### Composite GitHub Action

Copy the [manual workflow](../docs/examples/nixxa.yml) into `.github/workflows/`.
`./` is for this repository; elsewhere pin the action to a reviewed full commit SHA.
Use a fresh ephemeral Linux runner with Rust, Git, `gh`, bubblewrap and unprivileged
user namespaces. Enable GitHub Actions PR creation and grant only `contents: write`
and `pull-requests: write`. `task` is trusted **literal text**, `steps` is required;
optional `tokens`, `minutes`, `cost-usd` mirror the CLI. Pass exactly one secret input:
`anthropic-key`, `gemini-key`, `openai-key`, `mistral-key` or `groq-key`. The `model`
input sets `NIXXA_MODEL` (required except for Claude). The example uses the
`GEMINI_API_KEY` secret and `NIXXA_MODEL` repository variable. Pass `token` from
`github.token` as an input, not a job-wide environment variable.

**Never run with fork code or untrusted tasks.** The first step rejects `pull_request`
(including forks) and `pull_request_target` outright, even before checking the checkout.
Only `workflow_dispatch` on the default branch at its exact SHA is accepted. This
guard cannot secure an attacker-controlled workflow or local action: never load `./`
from a fork head, persist checkout credentials, or execute generated code with secrets.
The Action builds both binaries, enables file edits, verifies and uploads the audit,
then opens a `nixxa/<run>-<attempt>` PR with an artifact link and summary comment.
No PR on failure, budget stop or empty patch. No `/approve` listener.

## Editor integration (Stage 15, D-155 to D-157)

Configure the editor's ACP agent command as `nixxa` with argument `acp`. Stdio is
newline-delimited JSON-RPC 2.0 (ACP v1). For an offline demonstration use `acp --fake`:
the scripted brain searches fake notes and proposes an echo command in memory.

Set up an account and model in the TUI first for real runs. `session/new` takes an absolute
`cwd` and an empty `mcpServers` list. The workspace guard, sandbox startup, project and user
policy, protected paths, credential scrubber and session store apply. An unavailable sandbox
is an error, never a switch to host execution. No personal knowledge sources, editor MCP
servers, unsaved buffers, session loading or autonomous wake-up turns in this frontend.

Choose `model` (account with its saved model) between prompts through `session/set_config_option`.
Change `mode` (`ask`, `plan`, `auto`, `locked`) even during a turn using that method or
`session/set_mode`; switching to `locked` refuses a permission request still open. Send text or resource links in `session/prompt`. `session/update` reports
complete scrubbed messages, tool calls and plan progress, never raw text deltas. Answer
`session/request_permission` with Allow once or Reject; plan consent covers the whole plan.
`session/cancel` interrupts a pending turn, including an unanswered permission request.
The prompt returns `cancelled` or `end_turn` after the final updates.

Only Nixxa writes. Successful write tools show the new text; patches show the changed
fragments and the sandbox's unified diff. The editor watches the real files on disk.

## Stage 5 status

- **History (`wiring::store`):** real runs keep sessions in `SqliteStore` at
  `<data dir>/nixxa/nixxa.db` (`paths::db_path`). `--fake` uses `MemoryStore`, so the demo never
  touches the user's history. If there is no data directory or the database can't be opened
  (damaged, from a newer Nixxa), the conversation says why and that history is off, and Nixxa
  carries on with `MemoryStore`: the one fallback, and always visible (D-058).
- **Session list (`sessions.rs`, `ctrl-s`):** an overlay of every stored session, newest first,
  this directory's first ("This directory", then "Elsewhere"). Each row: how long ago it started,
  the workspace, the account and the first user message (first line, through `safe::line`); the
  open session is marked. Typing filters by those fields and searches transcripts with
  `Store::search`, whose snippets show under the matching rows. `enter` resumes, `esc` closes.
  Sessions held by another tab or process show `(open in another Nixxa)`. Replay and export still
  work. Enter takes the target lock before ending the running session, so even if the list is
  stale a busy target leaves the current conversation intact (D-059, D-205).
- **`--continue`** (`-c`): the first session to start is the latest one for this directory with a
  user message, after the start-up question; if there is none, a new one starts and the
  conversation says so. A busy latest session also starts a new one with a notice. Nixxa never
  silently picks an older session. Empty sessions stay hidden except for the open one.
- **Late events:** each controller's `ChannelSink` belongs to a `Generation`; starting another
  session advances it, so a replaced session's last events (its interrupt notice) never land in
  the new conversation.
- **Tests:** the list's ordering, grouping, filtering, search and keys (`sessions.rs`, `app.rs`),
  its drawing (`ui.rs`), `--continue` parsing, and end to end (`wiring.rs`): quit mid-turn with
  ctrl-c twice, reopen the same file with a new store, resume, and check the conversation, the
  actions and the brain's history (`stage_five_quit_mid_turn_relaunch_and_resume_…`); a
  crash mid-approval closed on resume; an unopenable database turning history off visibly.

## Stage 3 status (in progress)

`cargo run -p nixxa-harness` opens the TUI on the current directory.

- **Brains:**
  - Claude (`AnthropicBrain`) for `anthropic:*` accounts;
  - a local model (`OpenAiCompatBrain`) for `local:*` accounts, with the model saved as the
    account setting `model.<account>`.

  `wiring::Models` picks the brain from the account's provider. `--fake` uses the scripted Stage 2
  brain. Knowledge is real since Stage 11 (claude-mem, the Obsidian vault, CodeGraph, Context7),
  with the Stage 2 fake under `--fake`; the store is real since Stage 5.
- **Where the agent works (`place.rs`, `workplace.rs`, `copy.rs`):** asked at every launch: an
  empty sandbox, this directory (`HostSandbox`, not isolated), or this directory in the sandbox,
  as the real files or a copy (`BwrapSandbox`). `workplace::blocked` lists the choices that can't
  be used here and why (no engine or daemon, `bwrap` or `nixxa-sandboxd` missing, the workspace guard);
  they are never swapped for something less isolated. Without `bwrap`, `workplace::backend` uses a
  podman or docker container with `nixxa-sandboxd-static` (D-175 to D-177), and the place picker
  says which engine and that it's weaker. On macOS and Windows the container is the only backend
  (D-178 to D-180): the daemon comes from `NIXXA_CONTAINER_DAEMON`, beside `nixxa` or `PATH`,
  and the picker and status line say `UNVERIFIED on macOS` (or Windows). The daemon is started before the session.
  `FakeSandbox` is the empty sandbox only with `--fake`. D-047 to D-051.
- **Approval modes:** `shift-tab` switches Ask ↔ Auto (`ports::AutoApprove`); in Auto,
  `TuiApprovals` approves at once and the action is marked `auto`. D-052.
- **Start account:** the one set up last (the `active_account` setting), else the first provider
  with a default account, in the order Anthropic, Gemini, OpenAI, Mistral, Groq, custom, OpenCode Go, local,
  OpenRouter (a stored key or an environment key). A local account without a
  model reopens setup on its server.
- **Accounts screen (`accounts_view.rs`, D-106):** `/connect`; `/model` opens its model picker alone. Rows come from `Models::overview`
  (accounts, models, `Store::usage_by_account`, default, pin); `enter` switches the open session
  (`Command::Switch`, D-104), `d` default, `p` pin (`pins.rs`, `<data dir>/nixxa/pins.json`,
  D-105), `m` changes the account's model (the provider's own list; a cloud account has none,
  its model being its deployment), `r` rename, `x` remove, `a` the setup screen, `e` a local
  account's model profile. A directory's pin is checked before the start account at start-up.
- **Model profile (`profile_view.rs`, D-110):** what the server has the model loaded with, its
  preset, and each setting: `enter` edits (or steps a choice), `d` back to the server's own,
  `p` fills in the preset, `s` saves (checked first; a profile that can't be read is an error,
  never the defaults), `esc` back. A new local account starts from its preset.
- **Setup screen (`setup.rs`):** shown when nothing is set up; `a` on the accounts screen reopens
  it, and `esc` goes back a step. Saving an account while a session is open switches that session
  to it.
  1. **Anthropic API key:** masked (bullets plus the last four characters), checked with
     `verify_key`, stored as `anthropic:default`. `ctrl-u` clears; paste uses bracketed paste.
  2. **Local model:** the server URL (LM Studio's filled in) → its models (embedding models, and
     models the server says can't use tools, are hidden; `tools ✓` when it says they can) →
     `verify` → saved as `local:default` with the model.
  3. **OpenRouter sign-in** (below).
  4. **Anthropic sign-in:** a Claude subscription or a Console-created API key (below).
  5. to 10. **Gemini, OpenAI, Mistral, Groq, another OpenAI-compatible server, OpenCode Go** (D-102, D-181,
     `providers.rs`): the key (masked) → the provider's models listed with it (the free check of
     the key; models that can't use tools are hidden) → the pick is checked with `verify` →
     saved as `<provider>:default` with the model, and a custom server's URL as the account's
     `url` setting. A custom server asks for its URL first. The brain is picked from the account's
     provider (`wiring::Models::brain_for`).
  11. to 13. **Amazon Bedrock, Google Vertex AI, Azure / Microsoft Foundry** (`cloud.rs`, D-114,
      D-115): one form each: the profile (AWS profile, gcloud configuration, Entra tenant), where
      it points (region; project and location; endpoint and API) and the model or deployment.
      `Models::save_cloud` gets a session through a throwaway in-memory account and checks the
      model with a one-token request; then the account is saved with its place as the
      `cloud.<provider>:<label>` setting. On Vertex, a `claude-` model goes to Claude's route,
      any other to Gemini's.

  3. **Sign in with OpenRouter:** a privacy notice the user confirms (`y`) → `OpenRouterSignIn`
     starts a loopback listener → the browser opens the page (`browser.rs`: `xdg-open` / `open` /
     `rundll32 url.dll,FileProtocolHandler`, the URL as one argument, no shell), or the address
     is shown full width to copy → "Waiting for sign-in… (esc to cancel)" → the key is held in
     memory only → a picker of OpenRouter's tool-capable models (type to filter; free ones marked;
     the privacy reminder repeated) → `verify` (key at `GET /key`, then the model) → saved as
     `openrouter:default`. The note after saving says where to revoke the key.

  4. **Sign in with Anthropic** (D-136): a method menu (Claude subscription, or a Console API
     key) → `AnthropicSignIn::start` builds the PKCE approval URL (no listener: Anthropic's
     callback page shows the code) → the browser opens it, or the address is shown to copy →
     the user pastes `code#state` → `Pending::finish` exchanges it at Anthropic's token
     endpoint. A subscription becomes a `BearerToken` with its expiry and refresh token, saved
     as `anthropic:claude`; the Console's temporary token is turned into a permanent key, saved
     as `anthropic:console`. `AnthropicIssuer` (given to the keychain in `wiring`) renews the
     subscription's token and revokes it when the account is removed.

  Saving an account starts a session with it, replacing the running one (key rotation for the
  account in use excepted).
- **Startup:** if the keychain can't be read, the conversation says so (`check_storage`).
- **Settings:** `settings.rs` reads arguments, trimmed provider keys, `NIXXA_MODEL`
  (Claude and all CI providers) and `NIXXA_EFFORT` (Claude). Modules never read the environment (D-007).
- **Errors:** a turn that ends in an error drops its half-streamed text (D-032).
- **Tests:**
  - offline end-to-end runs through the real wiring with recorded Claude and local-model responses
    (`stage_three_end_to_end_with_recorded_claude`, `…_with_a_recorded_local_model`,
    `tests/anthropic_loop.rs`, `tests/local_loop.rs`);
  - the setup steps (`setup.rs`) and their rendering;
  - setup-screen masking;
  - a full setup run whose screens, logs and data directory are scanned for the key
    (`setup_never_writes_the_key_to_the_screen_logs_or_disk`).

## Stage 2 notes

`cargo run -p nixxa-harness` opens the TUI on the current directory with every module wired to
its fake (scripted brain, fake sandbox, in-memory store, fake knowledge).

| File | Job |
|---|---|
| `src/main.rs` | Starts the tokio runtime |
| `src/tui.rs` | Owns the terminal: keys and controller events in, draw, clean shutdown |
| `src/app.rs` | Screen state and key handling, no I/O (unit-tested) |
| `src/ui.rs` | Drawing with ratatui (tested against `TestBackend`) |
| `src/ports.rs` | `EventSink` and `ApprovalPort` over one unbounded channel to the UI loop |
| `src/wiring.rs` | Composition root; holds the Stage 2 end-to-end test |
| `src/place.rs` | The start-up question: the three choices, the second question, blocked choices |
| `src/workplace.rs` | Builds the chosen place's sandbox and instructions (bubblewrap on Linux, `WindowsSandbox` on Windows, D-172); the workspace guard; finding the daemon |
| `src/session_lock.rs` | One writer per stored session, including editor sessions and workers. In-memory history skips locks. |
| `src/sessions.rs` | The session list (`ctrl-s`): rows, grouping, filtering, keys, and the timestamps replay and the audit show |
| `src/network.rs` | The network settings (`ctrl+n`): modes, presets, hosts, recent requests, keys (D-065) |
| `src/notify.rs` | Notifications (D-069): presence, the badge, the bell and desktop notifications, their safe text |
| `src/terminal.rs` | The terminal pane (`ctrl+t`): the VT100 emulator, safe cells, key encoding, scrollback, sharing (D-067) |
| `src/copy.rs` | Scratch folders and the copy for "Work on a copy" (Linux) |
| `src/safe.rs` | Makes untrusted text safe to draw (control, C1 and bidi characters made visible) and scrubs each frame |
| `src/serve.rs` | The background service and its client (`--serve`, `--attach`, `--stop`, `ctrl-q`): the virtual screen, the socket, one client at a time (D-151) |
| `src/wire.rs` | The service↔client wire: whole frames as rows of styled cells, and input events, as serde enums over newline-delimited JSON (D-151) |
| `src/replay.rs` | The read-only replay of a stored session (`ctrl-v` in the session list): a stepped timeline of messages and actions (D-154) |
| `src/audit.rs` | The audit export (hash-chained JSONL, Markdown, HTML), its verify, and `--export`/`--verify` (D-154) |
| `src/logging.rs` | `tracing` to daily files, metadata only |
| `src/paths.rs` | Per-OS data directory (Linux XDG, macOS Application Support, Windows `%LOCALAPPDATA%`) |

On screen, one column (D-163, D-164): the transcript (the conversation, each action a one-line
entry where it happened, its output under it after `ctrl+o`, job ends and wake-ups as lines), the
message box, a key line only when something needs keys, and one status line (isolation, mode,
working directory, account · model, network, policy, budget, checks, the `● N new` badge,
terminal, knowledge sources, cost). Sessions start in the mode `default_mode` in `config.toml`
gives (Auto unless it says `ask` or `plan`, D-165); the controller gets the same mode as its
first command. Approval prompts take `y` / `n`, or the arrows and `enter`. `NO_COLOR` is honoured. A message sent while a
turn is running is shown dimmed as "(queued)" until its turn starts.

**Untrusted text:** everything drawn that Nixxa did not write goes through `safe::line` /
`safe::lines`; new UI code must do the same (the frame scrub is only a backstop).

**Logs:** `<data dir>/nixxa/logs/nixxa.YYYY-MM-DD.log`, kept 7 days; level from `NIXXA_LOG`
(default `info`). Metadata only — never message text or action output. If no data directory
can be found, logging is off and the conversation says so.

Keys: `enter` send · `alt-enter` / `shift-enter` newline · `tab` message / transcript ·
`shift-tab` Ask/Plan/Auto · `m` cycle the mode (LOCKED too) · in the transcript `j` `k` / arrows
choose an action, `pgup`/`pgdn` or the mouse wheel scroll (from the message box too), `home` the
top, `end` back to newest · `ctrl-o` show or fold the output · `ctrl-t` terminal ·
`ctrl-s` sessions (`ctrl-v` replay, `ctrl-e` export the chosen one) · `ctrl-n` network ·
`ctrl-k` knowledge · `ctrl-p` policy · `ctrl-z` (or `/undo`) undo · `ctrl-c` interrupt (twice: quit) ·
`ctrl-g` new tab · `ctrl-w` close tab · `ctrl-1`…`ctrl-9` show a tab · `ctrl-pgup`/`ctrl-pgdn` move ·
`ctrl-r` worktrees · `ctrl-q` detach from the service.

**Tabs (Stage 13, D-149):** each tab is a whole Nixxa of its own: its own conversation,
input, overlays, approval mode and queue, its own workplace and sandbox, its own `ctrl+t`
terminal and session, with the store, accounts, config and notifier shared between them.
`ctrl+g` asks where the new one works and starts it like a first launch; `ctrl+w` closes
one (its session is ended and written back), and closing the last quits. The bar above the
status line appears only with two or more tabs, each titled by its first request. Events
from every tab are tagged with its id and still applied while it isn't shown, so a
background tab keeps its conversation, approvals and notifications up to date.

**Worktrees (Stage 13, D-150, `worktree.rs`, `worktree_view.rs`):** the place question's
fourth choice checks the agent out a fresh git worktree on a `nixxa/work-N` branch under
`<data dir>/nixxa/worktrees/<repo>` and works there in the sandbox, so two agents never write
one directory. `ctrl-r` reviews them: each branch's diffstat since it branched, the checks of
the tab working there, `d` for the whole diff, `m` to merge (the worktree's changes committed
there first, then merged into your checked-out branch; a conflict is aborted and reported),
`x` to remove it and its branch. You are asked before either. A subagent that may edit gets the
same kind of place: a worktree on a `nixxa/worker-N` branch, sandboxed there, reviewed and merged
with `ctrl-r` like any other (D-201).

**Background sessions (Stage 13, D-151, `serve.rs`, `wire.rs`):** `nixxa --serve` runs the whole
engine headless in this terminal (it never takes the terminal), listening on
`<data dir>/nixxa/serve.sock` (a 0700 directory, the socket 0600: the same user only, no network
listener). `nixxa --attach` opens the TUI as a client of it, starting the service first
(detached, in its own process group) when nothing is listening; a plain `nixxa` joins a running
service too, and runs locally as before when none is. The service draws into a virtual ratatui
backend and sends whole frames; the client draws them and forwards keys, paste, focus and
resizes. `ctrl-q` detaches (outside the `ctrl+t` terminal, where every key is the shell's), and
so does quitting (ctrl-c twice, closing the last tab): the service and its sessions keep
running, and the next attach shows the same screen and conversation. One client at a time; a
second is refused with a message. `nixxa --stop` ends the service, which writes its sessions
back as a normal quit does. On Windows the service listens on a named pipe whose random name and token are in a file only you can read (D-184).

**Slash commands (D-142, `commands.rs`):** `/ask`, `/plan`, `/auto` set the approval mode,
`/net` opens the network settings, `/terminal` the terminal pane, `/undo` the undo view,
`/index` indexes the workspace with CodeGraph, and `/help` lists them all. A Markdown file in
`<config dir>/nixxa/commands` or `.nixxa/commands` is a command of its own (its file stem is the
name), its `$ARGUMENTS` replaced by what you type after the name. The user's folder is read
first, and a project command is shown and approved once per session before it runs.

**Suggestions (D-146):** a `/` or `@` at the start of the last word opens a popup over the
conversation: matching commands with their description, or matching files (under what the agent
can see). ↑/↓ choose, `tab` completes, `enter` runs a command or inserts a file, `esc` hides it,
and the rest of the chosen one shows after the cursor as grey text.

**The terminal (`ctrl+t`, D-066, D-067):** a shell in the same place as the agent (in the
sandbox, a PTY job in the daemon; in This directory, your `$SHELL`), full screen above the key and
status lines. While you type in it every key is the shell's, `ctrl+c` and
`ctrl+t` included; `ctrl+]` leaves it (twice sends `ctrl+]`), then `i` types again, arrows and
pgup/pgdn scroll, `s` chooses lines (the last command and its output to start with) and `enter`
puts them in your message, to edit and send yourself; `ctrl+t` brings the transcript back while
the shell keeps running. Its output is drawn only as emulator cells (`terminal.rs`), never written
to your terminal; keys typed there never answer an approval. `tui.rs` runs it on a task that
waits while the UI is behind, so the sandbox holds the shell instead of output piling up. The
session gets a note when it opens and closes, never its content.

**Job ends and notifications (D-068, D-069):** the transcript shows each of the agent's
background jobs ending and each wake-up (a turn the controller starts for ended jobs). Each job
or turn that finishes counts on the status bar's `● N new` badge until the next key; when you're
away (the window lost focus, you're typing in the `ctrl+t` terminal, or no key for 60 s),
`NIXXA_NOTIFY` decides what else happens: `desktop` (default: a desktop notification through
`notify-send` or `osascript`, and the bell), `bell`, or `off`. The text is one line, never output
or model text, and safe.

**Undo (D-071, D-073, `undo.rs`):** every place but the demo gets a checkpoint store at
`<data dir>/nixxa/checkpoints/<run>` (`workplace.rs`), which the sandbox creates (0700) and
removes when Nixxa quits; stores a crash left behind are removed after 3 days. Without a data
directory, the conversation says undo is off. The controller's `Event::Checkpoint`s build the
list of points to go back to, each labelled with what it comes before (an action, the start of a
turn, an undo). `/undo` in the message input or `ctrl-z` opens the view between turns only (it
says why during a turn or an approval). The view shows the sandbox's `diff` to now from the
checkpoint before the last action; `←`/`→` move to earlier ones and back. It also lists what an
undo can't bring back: network requests, anything outside the workspace, what checkpoints leave
out, actions without a checkpoint, and that the agent's jobs are stopped first. Two `enter`s send
`Command::Undo` with the newest checkpoint the user had seen. A new checkpoint or turn closes a
stale view. Patches show `+added -removed` on their line and their diff under it (`ctrl+o`);
reads show their hash. Everything from the workspace goes through `safe::line`.

**Secrets (D-075, D-077):** each session gets its own `Scrubber` (`tui.rs`), given the
fingerprints of every key the accounts hold, and again after an account is saved; the app keeps
the same one. While the user writes, the message pane lists each secret and its placeholder;
`alt+1`…`alt+9` lets one go as it is, for that message only, and a terminal share is marked as
one. Each `Event::SecretRedacted` is a note in the transcript. The
approval port asks even in Auto when the controller says `Asking::Always`. Logs hold the kind and
where from; free text in them is scrubbed again. `stage_seven_a_planted_key_never_reaches_the_provider_or_the_database`
is the exit criterion against the real SQLite file.

**The project policy (D-078 to D-081):** `policy.rs` reads the `AGENTS.md` files where the agent
works (the launch directory, or the copy; none in an empty sandbox) and the user's
`<config dir>/nixxa/policy.toml`, on the host, never through a link, at most 64 KiB each,
sanitised; the fenced `nixxa-policy` block is the rules (unknown keys and bad TOML are problems
with their line, and make every action ask), the rest is prose. `Sources::policy` layers them, the
strictest winning. Since Stage 14 the block also takes `never_send` (a source's tools, primer,
skills listing and calls are kept from the model, marked in `ctrl-k`), `deny_tools`
(`source.tool`) and the cost budgets (`cost_per_session_usd`, `cost_per_account_usd`, in dollars
on the way in, millionths inside). `Workplace::apply_policy` puts the policy in force on the
workplace (every
session it starts gets it) and calls `Sandbox::protect` before the sandbox starts. After every
turn the files are read again; a change is offered in `policy_view.rs` (`ctrl+p`: `y` accept, `n`
keep), never applied by itself; accepted, it goes to the controller as `Command::Policy` and to
the sandbox (which restarts to mount new paths). The hosts the project asks for are listed in
`ctrl+n`, where `r` adds them to the allowed hosts. The status bar shows `policy: …`.
`stage_seven_protected_migrations_survive_a_patch_rm_and_mv` is the exit criterion in the real
sandbox.

**Budgets (Stage 14, D-153):** there are no defaults. What `AGENTS.md`'s `[budgets]` (or your
`policy.toml`) sets is enforced by the controller, between steps: steps a turn, tokens, minutes
and cost a session, cost an account. The status bar shows what is left of each (`budget: …`), and
at the limit the agent stops cleanly with a "stopped:" message. A resumed session's tokens and cost
go on from what it had spent (the store's usage for it); only its time counts from the resume.

**Your own tools (D-142 to D-144):** `commands.rs` reads Markdown templates from
`<config dir>/nixxa/commands` and `.nixxa/commands` (`$ARGUMENTS` becomes what you type after the
name; the user's folder comes first), and `app.rs` dispatches the built-ins (`/ask`, `/plan`,
`/auto`, `/net`, `/terminal`, `/undo`, `/index`, `/skills`, `/help`). A project command is shown
and approved once per session. `config.rs` reads `<config dir>/nixxa/config.toml`:
`[mcp.<name>]` servers (`command` + `args` or `url`, `run`, `read_only`, `credentials` naming
accounts). `wiring::mcp_servers` resolves the credentials through `accounts`, and `knowledge`
runs the servers on the host: their tools are mutating unless the server is marked read-only,
and a mutating one asks in Ask mode (D-145). Skills are `SKILL.md` folders from `<config dir>/nixxa/skills`,
`.nixxa/skills` and `.claude/skills`: listed in the agent's instructions and loaded with the
`skills` tool, and `/skills approve <name>` lets a project's be used.

**Plan mode and the checks (D-085, D-087):** `shift-tab` cycles Ask → Plan → Auto and sends
`Command::Mode`. A plan opens `plan_view.rs` (remove, edit a command, feedback, approve, reject);
`TuiApprovals::ask_plan` never answers for Auto. `checks.rs` finds the checks (the policy's, or
detected) and keeps the user's confirmation, a fingerprint of the commands and the
`package.json` scripts behind them; the TUI sends only confirmed checks (`Command::Checks`),
finds them again after every turn, and turns them off when they change. Plan and check events
are transcript lines, status line parts and notifications.

**Language servers (Stage 10, D-120 to D-124):** the transcript draws the four actions
(`path:line:column`) and their answers (diagnostics as `severity path:line:column message [code]`,
a warning when the server hadn't settled, "no language server: why"), and the log names their
kinds. Both places start servers with `LspConfig::default()`; there is no config key yet. A `repo-map` action shows as its budget in tokens, on its line and in
the log (D-130).

Not yet: "allow all" / edit in the prompt, the `?` help overlay.

**Knowledge panel (`ctrl-k`, D-148, `knowledge_view.rs`):** every source of the session with
its status, a line saying where it lives (the claude-mem folder, the vault, the skills folders,
an MCP server's program and whether it runs on the host or in the sandbox, the CodeGraph
folder, Context7's URL, the two agent memory folders), and `space` to turn the chosen one on or off. The toggle reaches the
one `Sources` set the controller reads, so a source turned off offers no tools from the next
step, primes nothing, gets no write-back, and shows dimmed in the status bar. It lasts the
session; `[knowledge.<id>]` in `config.toml` (`enabled`, and `path` for `mem` and `vault`)
keeps a choice. `[mcp.<name>] run = "sandbox"` runs a stdio server inside the sandbox
(D-147), through `Sandbox::start_service`; only HTTP servers stay on the host.

**LOCKED mode and the finer rules (Stage 14, D-152):** `m` cycles Ask → Plan → Auto → LOCKED
(and is typed as `m` in the input). LOCKED denies every write, exec and mutating knowledge tool
without asking; reads still go by the gate. The policy's `never_send` sources are marked in
`ctrl-k` and listed in `ctrl+p` with `deny_tools` and the budgets.

**Replay and audit (Stage 14, D-154, `replay.rs`, `audit.rs`):** in the session list `ctrl-v`
opens a stored session as a read-only timeline (messages, plans, and every action with its
verdict, who approved it, its diff or output, network requests, checkpoint and timestamp),
stepped with `j`/`k`, `pgup`/`pgdn`, `home`/`end` and closed with `esc`; it never resumes the
session. `ctrl-e` there (or `/export` for the open one, or `nixxa --export <session>`) writes
`<data dir>/nixxa/exports/<session>.{jsonl,md,html}`: the JSONL is hash-chained (each record
carries the SHA-256 of the line before it, and a seal its count), the other two are for people.
`nixxa --verify <file>` checks a chain, and an export is only written once its own verifies. The
chain has no key: it shows an accidental or partial change, and a deliberate edit only against the
head hash that the export and `--verify` print, kept apart from the files. The export directory is
0700 and the files 0600 on Unix, as the session store is.
