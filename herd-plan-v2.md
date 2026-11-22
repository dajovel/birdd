# Herd plan v2 — headless agent-pane daemon

Date: 22 November 2026, Europe/Zurich. Design for implementation. No SSH. Clean-room (no herdr source, manifests, or regexes). This replaces the earlier status-only and attach-TUI plans.

**Approved to start.** Rust work lives in a new local repo at `~/herd` (no GitHub remote, no push). Neovim work, later, lives in the existing Neovim config repo on a **new branch off current `main`** (not branched from `her6-floating-windows`). It will depend on the her6 floating pane and Space f W page **once her6 is merged into main**; rebase onto that main, and do not bind new keys. This run implements Milestone 1 and the section 10 follow-up (toggle + agent guide).

## Goal

Herd is a small, self-built background system that behaves like a herdr-style control plane, without being herdr and without a visible Herd terminal UI.

A long-lived daemon, `herdd`, **owns** each agent's PTY and a private screen buffer. Agents run headless inside the daemon. The user already has a terminal (and terminal tabs); Herd does not open its own windows or tabs. The user and other local agents talk to those panes through a `herd` CLI and a local Unix-socket API: list panes, read screen or recent output, send text or keys (prompt), wait for state, and stop agents.

Closing Neovim, closing a CLI, or hiding a status list must never kill an agent. Only an explicit `herd stop` (or process exit) ends a pane.

## 1. Architecture

```
  herd run <name> -- <cmd> [args...]     registers, then daemon spawns on a PTY
  herd hook / future adapters            status reports only
                 |
                 v
  herdd  (one per user, observer+owner of PTYs, no network, no UI)
     per agent:
       PTY master (libc openpty / forkpty)
       child session (setsid + controlling tty)
       original VT grid + capped scrollback
       status (working / idle / blocked / done / exited / unknown)
     Unix socket  (runtime dir 0700, socket 0600, getpeereid)
                 ^
                 |
  herd CLI  (list, read, send, prompt, keys, wait, stop, …)
  other agents (same uid) using the same CLI or socket
  Neovim plugin (later, new branch off main) — status list only, not a terminal
```

`herdd` is started on demand by `herd` if the socket is not live. It runs detached (stdio to `/dev/null`, own session, cwd `/`, umask 077). It exits only on `herd daemon stop` or, later, a long idle-with-no-panes policy. It must not be a child of Neovim or of a terminal app in a way we can easily avoid; v1 uses `setsid`. A LaunchAgent to survive Terminal/Ghostty Cmd-Q is **out of v1** and needs a separate yes. A daemon death still kills the PTY children (no live PTY handoff in v1); the CLI must say so honestly.

Two binaries from one package: `herdd` (daemon) and `herd` (CLI and hook helper). The CLI always launches the `herdd` sitting next to itself, never an arbitrary `herdd` from `PATH`.

### 1.1 PTY ownership (headless)

For each named agent, the daemon:

1. Creates a PTY with libc (`openpty` or `forkpty`) — no `portable-pty` unless later approved.
2. Forks the child, makes it a session leader (`setsid`), gives it the PTY as its controlling terminal (`TIOCSCTTY`), sets winsize (default 120×40 when no client has requested a size), then `exec`s the program with an argv list (never `sh -c`).
3. Holds the master fd. One thread (or a dedicated reader) reads 8 KiB at a time, feeds the VT, and never blocks the accept loop.
4. Writes input only when a same-uid client sends `send` / `prompt` / `keys`.
5. On `stop`: SIGHUP to the process group, wait 250 ms, SIGTERM, wait 250 ms, SIGKILL. Reap the child. Do not signal other processes.
6. Closing a CLI or Neovim connection is not stop. There is no “visible attach session” in Milestone 1; the PTY stays owned by the daemon.

Env hygiene: set `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=herd`, plus a small Herd instance id and socket path if hooks need them. Strip host terminal ids (`ITERM_SESSION_ID`, `WEZTERM_PANE`, and similar) so the child does not think it is still inside the caller’s terminal. Do not forward the whole parent environment blindly; start from a cleaned user environment plus an allowlist.

Names: `^[A-Za-z0-9._-]{1,64}$`, must not start with `-`. Unique among live panes.

### 1.2 Screen buffer and scrollback

The daemon keeps, for each pane, an original in-process VT model:

- A visible grid (rows × cols) of cells: character, a small set of attributes (bold, inverse, underline, 16/256/truecolor if cheap).
- A scrollback cap (start at 2,000 rows, or ~2–4 MiB per pane, whichever is hit first).
- Cursor position, wrap, and a basic alternate screen (enough that a TUI’s current frame can be read).
- OSC window title, if present, for later status hints — stored separately, never logged.

Milestone 1 parser (original, tests with fixtures, no copied tables): C0 (NL, CR, BS, TAB, BEL), CSI cursor motion (`CUU/CUD/CUF/CUB/CUP/CHA/HVP`), erase (`ED/EL`), scroll (`SU/SD` and implicit scroll on LF at the bottom), SGR subset (`0,1,4,7` and 16-color / 256-color if straightforward), SM/RM for alternate screen (`?47`, `?1049`) and cursor visibility, OSC 0/2 title, and ignore or safely skip unknown sequences. Split reads must not drop a sequence mid-way (carry a partial-escape buffer).

`herd read` renders this model as text (default: the visible screen, trailing blank lines trimmed; `--history` for scrollback plus screen; `--lines N` for the last N non-empty history lines). A `--json` form includes size, cursor, title, and lines. This is how the user and other agents **view output without a Herd terminal UI**: they run `herd read` (or later `herd watch`) in a terminal tab they already have.

A live `herd attach` raw-tty mode is **not** in Milestone 1. It may be added later as an optional command the user can run inside an existing tab, still without Herd opening a window.

Do not scrape other apps’ windows. Do not read agent transcript files.

### 1.3 Status detection (stays in the product; light in Milestone 1)

Keep three fields: process lifecycle (`starting/running/exited`), activity (`unknown/working/idle/blocked/done`), and evidence quality.

Milestone 1 only needs honest lifecycle plus a conservative activity:

- Process alive or reaped.
- Activity may stay `unknown` unless a later hook/report arrives.
- Do **not** invent `blocked` or `done` from CPU or silence in v1 of the detector.

Later milestones (not this run) add original rules, in our own words, not copied manifests:

- Opt-in hooks (`herd hook`) for Claude Code and then Codex: prompt submitted → working; permission / needs-user → blocked; turn ended → idle and a done-candidate if unseen; session end → exited. Allowlisted payload fields only. Hook helper always exits 0, prints nothing, never starts the daemon (spool if down).
- “Done” means a reported working/blocked → idle whose completion has not been acknowledged. Opening a list does not acknowledge it. `herd seen` (and, later, a Neovim “mark seen”) does. A new prompt clears it.
- Optional, clearly labeled, medium-confidence hints later (Neovim title animation, process CPU) must never claim `blocked` or fabricate `done`.

## 2. CLI and socket API (exact shapes)

Transport: one Unix socket, UTF-8 JSON, one object per newline, max 64 KiB per line. Request `{ "id", "method", "params" }`. Response `{ "id", "result" }` or `{ "id", "error": { "code", "message" } }`. Events have no `id`: `{ "event", "seq", ... }`. Protocol version 1 from `hello`. This API is original; it does not imitate herdr framing or method names blindly, but it covers the same jobs: list, read, send, wait, stop.

All commands also have `--json` where a TTY print is the default. Names in argv are the validated pane name, never interpolated into a shell.

| CLI | Socket method | Behavior |
|---|---|---|
| `herd run <name> [--cwd PATH] -- <cmd> [args...]` | `pane.spawn` | Create a headless pane. argv only. Fails if the name is taken. The CLI does not become the agent; the daemon owns the PTY. Exit 0 when the pane is registered and the child has started (or a clear error if spawn failed). |
| `herd list` | `pane.list` | One pane per line: name, pid, state, cwd, cmd/kind. `--json` for the array. |
| `herd get <name>` | `pane.get` | Details: name, id, pid, start time, cwd, argv (not logged), size, title, state, last change. |
| `herd read <name> [--lines N] [--history] [--screen]` | `pane.read` | Print screen (default `--screen`) or history. No prompt content is added by Herd; this is the child’s own output. |
| `herd send <name> -- <text>` | `pane.send_text` | Write the text to the PTY as-is (no forced trailing newline unless the argument contains one). |
| `herd prompt <name> [--wait] [--until STATE] [--timeout MS] <text>` | `pane.prompt` | Write text, then a single Enter (after a short delay if the child has bracketed-paste on; sanitize so the payload cannot close paste early). Optional wait for a state (Milestone 2+; in Milestone 1 `--wait` may wait only for “bytes settled” or be accepted and documented if state is still `unknown`). |
| `herd keys <name> <KEY>...` | `pane.send_keys` | Named keys: `Enter`, `Tab`, `Esc`, `C-c`, `C-d`, `C-z`, `Up`, `Down`, `Left`, `Right`, `BSpace`. |
| `herd wait <name> [--until STATE] [--timeout MS]` | `pane.wait` | Block until state matches, or timeout. Milestone 2+ for rich states; Milestone 1 can wait for `exited` and for “output quiet” if useful in tests. |
| `herd stop <name>` | `pane.stop` | Kill ladder. Does not fail the CLI if the process already exited; the pane is then removed or marked exited. |
| `herd daemon start\|stop\|status` | `hello` / process control | Start or stop `herdd`. `status` prints socket path and pid. |
| `herd socket-path` | — | Print the socket path (for tests and later Neovim). |
| later: `herd seen`, `herd hook`, `herd hooks install`, `herd watch` | | Not required for Milestone 1. |

Errors (CLI nonzero; JSON `error.code`): `invalid_name`, `not_found`, `name_taken`, `invalid_request`, `unavailable` (no daemon and start failed), `timeout`, `spawn_failed`, `peer_rejected`, `too_large`.

Default runtime dir on macOS: `confstr(_CS_DARWIN_USER_TEMP_DIR)` + `herd/` (0700). Socket `herd.sock` (0600). Lock file for single instance. `HERD_RUNTIME_DIR` for tests, still ownership-checked.

## 3. Security model

- **Local only.** No TCP, no UDP, no HTTP client, no update check, no telemetry. A test should fail if those appear in the source or `Cargo.lock`.
- **Socket:** umask 077; runtime dir must be a real directory owned by the user, mode 0700 (lstat, no symlink games); bind then chmod 0600; `getpeereid` on every accept, reject any other uid; clients may also check the server uid. Failed credential queries are rejected.
- **Same-uid is the trust boundary.** Any process of this user, including other agents, may list, read, send, and stop. That is intended: “the user and their agents can speak through it.” Instance names and ids prevent accidents, not a malicious same-user process.
- **No `sh -c`.** Spawn and hook install paths use argv lists or a fixed, safely quoted helper path. Names are validated and never used as filesystem paths or shell fragments.
- **Logging:** no input bytes, no prompt text, no argv payloads, no hook prompt fields, no screen dumps. Log pane names, pids, state names, event *names*, errors, counts. A canary test later (or in M1 if cheap) plants a marker in a prompt and asserts it is absent from logs.
- **Peer attribution:** spawn/send are just authorized same-uid calls. Do not take a client-supplied pid as identity for a new pane.
- Never root or setuid. No LaunchAgent in this run.

## 4. Persistence across Neovim restarts

The daemon, not Neovim, owns the PTYs and the screen. Restarting or quitting Neovim drops only the Lua client. `herd list` / `herd read` still work. The later Neovim plugin reconnects, resubscribes, and redraws the status list from a fresh snapshot.

What v1 does **not** persist across **daemon** death: live processes, the in-memory grid, and uncommitted scrollback. A later `state.json` may remember names and last cwd for convenience; it will not resurrect processes. Document this. No live fd handoff in Milestone 1.

## 5. How the user views output (attach-free)

The user already has a terminal. Herd never opens a visible terminal UI.

- `herd list` — where panes are and whether they are alive.
- `herd read <name>` — current screen in the terminal tab the user is already in.
- `herd read <name> --history --lines 200` — recent output.
- Later: `herd watch <name>` can reprint the screen in that same tab.
- Later Neovim: a **status list** (workspace, name, state), not an embedded terminal. Jump-to-buffer is only for agents the user is already running inside Neovim, if we ever host any there; agents started with `herd run` are read through the CLI.

Other agents use the same commands (scripted, often `--json`).

## 6. Dependencies and licenses

**Policy:** clean-room. Prefer the Rust standard library. Dual-licensed crates are used under **MIT**. No Apache-only crate without an explicit flag and a yes.

**Milestone 1 allowed crates (and nothing else without a flag first):**

| Crate | License choice | Use |
|---|---|---|
| Rust standard library | MIT option of MIT OR Apache-2.0; keep toolchain notices | threads, Unix listener/stream, files, processes, time |
| `libc` | MIT option of MIT OR Apache-2.0 | `openpty`/`forkpty`, `setsid`, `TIOCSCTTY`, `TIOCSWINSZ`, `killpg`, `getpeereid`, `flock`, `confstr`, `umask`, wait/reap |
| `serde` + `serde_json` | MIT option of MIT OR Apache-2.0 | JSON lines. Pin versions; run a license check. If a transitive float formatter is Apache-only or Apache-OR-BSL, prefer a BSL/MIT option or disable unused features and **flag before adding**. |

**Explicitly not in Milestone 1** (would need a flag and a yes): `portable-pty` (MIT, only if libc PTY hits a wall), `vt100` (MIT, only if the original VT subset is not enough), `alacritty_terminal` (Apache-2.0 **only** — do not add), `tokio`, `nix`, `regex`, `clap` (parse the small CLI with std or a few dozen lines), TUI crates, network crates.

Project license for `~/herd`: MIT, with a short `LICENSE`. No personal name, email, or home path in committed files (no `authors` in `Cargo.toml`). Git author metadata on commits is fine.

## 7. Milestones and effort

Assumes Rust 1.100 stable via `~/.cargo/bin` (already installed user-locally with rustup, `--no-modify-path`). Estimates are for an experienced Rust/Unix developer; add time if the original VT takes longer than hoped.

| # | Milestone | Deliverable | Effort |
|---|---|---|---|
| **1** | **Headless core (this run)** | `~/herd` repo; `herdd` + `herd`; libc PTY spawn; original VT subset; socket 0600 + peer uid; `run` / `list` / `read` / `send` / `stop`; auto-start daemon; tests listed below; local commit. | **2–4 days** (a thin vertical slice can land in one focused day if the VT is kept small) |
| 2 | Prompt, keys, wait, status hooks | `prompt` + Enter, `keys`, `wait`, hook helper + Claude mapping, done/seen, `herd seen`. | 2–3 days |
| 3 | Hardening | Kill-ladder tests, canary log test, resize, alt-screen fidelity, stale sockets, pid reuse, scrollback caps, no-network lockfile test. | 1–2 days |
| 4 | Neovim status list | New branch off `main` (suggested `herd-panes`). After `her6-floating-windows` is merged to main, rebase and hook Space f H plus the herdr box on Space f W: OFF (default) keeps real herdr; ON uses Herd in those same slots. No new keymaps without approval. | 1.5–2 days |
| 5 | Optional attach-in-existing-tab | `herd attach` raw tty for a tab the user already has. Only if still wanted. | 1 day |

**Out of scope until separately approved:** SSH/remote, LaunchAgent, sending from Herd into Ghostty/iTerm focus, copying herdr detection tables, Apache-only crates, a Herd TUI window, Linux/Windows.

If Milestone 1 slips, ship order inside it is: socket + spawn/list/stop (raw ring buffer is enough for a crude `read`) → then VT screen `read` → then `send`.

## 8. Milestone 1 test plan

All tests run against an isolated `HERD_RUNTIME_DIR`. Use throwaway names. Do not talk to a live herdr session. Clean up processes and sockets.

- Name validation rejects illegal names; `run` refuses a taken name.
- `herd run t -- /bin/sh -c 'printf hello; exec sleep 60'` is **not** the pattern for production API (the daemon must take argv), but tests may spawn `/bin/sleep` or a small `tests/bin` helper via argv lists (`herd run t -- /bin/sh` with send of a script is acceptable if needed; prefer a compiled or `printf`-based helper with argv only).
- Preferred: `herd run t -- <helper>` that prints a known line, waits for a line of input, echoes it, then exits on `stop`.
- After `run`, `list` shows the name and a live pid. Killing the CLI does not kill the pid.
- `read` shows the known line from the screen or history.
- `send` of a unique token (not logged) appears on a subsequent `read`.
- `stop` ends the process (pid gone) and removes or marks the pane.
- Restart `herd list` after the CLI exits (daemon still up) still lists the pane — stands in for “Neovim restarted”.
- Socket file mode is 0600; directory 0700.
- Peer-uid test: if practical, a request with a fake/mismatched policy is rejected (unit-test the check; a live other-uid test may be skipped on a single-user machine).
- No `TcpListener` / `UdpSocket` in the crate sources.
- `cargo test` and `cargo build` pass.

Manual smoke after tests (throwaway, then `stop` and no leftover processes): `run` a `bash` or `/bin/sh` pane, `send` a `echo marker` + newline, `read` sees it, `stop`, confirm dead.

## 9. Implementation notes for this run

- Create `~/herd` as a local git repo only. `git remote` must stay empty. Do not push.
- Use `~/.cargo/bin/cargo` and `rustc` (PATH may not include them).
- Do not edit `~/.config/nvim`, do not create a Neovim branch yet, do not install a LaunchAgent, do not touch other herdr panes.
- Commit once Milestone 1 works, with a clear message. Author metadata may stand; committed files must not contain a personal name, email, or home path.
- Report the commit hash, test results, and a short transcript of the smoke test.

This file is the working spec for Milestone 1 and the map for later milestones.


## 10. Additions (22 November 2026, 17:13–17:14 CET) — feature toggle and agent guide

Milestone 1 core landed as commit `f6fc6de`. These additions are a short follow-up commit on the same `~/herd` repo (toggle + agent guide in the CLI). Neovim work stays on a later branch. **No Neovim keymap changes without explicit approval.**

### 10.1 On/off toggle (for testing)

A single user-level flag turns the whole Herd feature off and on again.

**Default is OFF.** A missing config file, a missing `enabled` field, or `"enabled": false` all mean disabled. Fresh install does nothing until `herd enable`. This is so existing herdr workflows stay untouched until the user opts in.

**CLI (implement now):**

| Command | Effect |
|---|---|
| `herd disable` | Persist `enabled=false`. Do not auto-start `herdd`. If a daemon is already running, do **not** kill live panes; print that Herd is disabled for new work and that Neovim will use herdr again. `herd run`, `herd send`, `herd prompt`, `herd keys`, and `herd daemon start` must fail with a clear `disabled` error. `herd list` / `herd read` / `herd stop` may still work against an already-running daemon so the user can inspect or wind down panes. |
| `herd enable` | Persist `enabled=true`. Auto-start and normal commands work again. Does not itself spawn panes. |
| `herd status` | Print enabled/disabled, whether `herdd` is running, and the socket path. |

**Config:** a small JSON file in the user config dir (`$XDG_CONFIG_HOME/herd/config.json`, or `~/.config/herd/config.json` when XDG is unset). Example: `{ "enabled": false }`. If the file is missing, treat as **disabled**. `herd enable` / `herd disable` rewrite only this flag, atomically, and do not put a personal name or home path in the file. Modes 0700 / 0600 as with other Herd state.

**Daemon:** on startup, if `enabled` is false or unset, exit immediately with a clear error and do not bind the socket or spawn panes. Auto-start from the CLI must also check the flag first.

**Neovim (later branch; reuse existing keys, do not add new ones without approval):**

- Create a **new branch off current `main`**, not off `her6-floating-windows`.
- **Dependency:** once `her6-floating-windows` is merged into `main`, this branch rebases (or merges) that work. The Space f H floating pane and the herdr box on the Space f W floating-windows page come from her6. Until that merge, the integration cannot hook those slots on a clean `main`. Note this dependency in the Neovim commit message and in a short comment at the integration point; do not cherry-pick or base the branch on her6 ahead of the merge unless asked.
- **When Herd is OFF (the default):** Space f H and the herdr box on the Space f W page keep driving the **existing real herdr** floating pane. No Herd socket, no auto-start of `herdd`.
- **When Herd is ON:** those **same slots** (Space f H, and the herdr box on Space f W) use Herd instead of herdr — same keys, different backend (Herd status list / `herd` CLI, not a Herd terminal UI).
- Feature toggle in Neovim is by command only until a keymap is approved: `:HerdEnable`, `:HerdDisable`, `:HerdToggle`, `:HerdStatus` (shell out to the `herd` CLI). **Do not bind a new key** for the toggle. **Do not change** Space f H or Space f W; they stay as they are and only the backend behind them switches with the flag.

**Proposed Neovim commands — for approval as commands, not new keymaps:**

| Item | Proposal | Notes |
|---|---|---|
| Enable | `:HerdEnable` | Calls `herd enable`. After this, Space f H / the Space f W herdr box use Herd. |
| Disable | `:HerdDisable` | Calls `herd disable`. Those keys fall back to herdr. |
| Toggle feature | `:HerdToggle` | Flips the flag. |
| Status | `:HerdStatus` | Calls `herd status`. |
| New feature-toggle keymap | **none** | Do not add one unless approved. |
| New panes-list keymap | **none** | Reuse Space f H and the Space f W herdr box. Do not add `<Space>fh` or change existing maps. |

Tests: with no config file, `daemon start` and `run` fail `disabled` and no socket appears; `herd enable` then `run` / `list` / `stop` work; `herd disable` while a pane is live → pane is still listed and can be `stop`ped, but `run` of a new name fails; enable again restores `run`.

### 10.2 Agent-facing instructions

Add a concise guide so another local agent (or the user) can drive Herd without reading the full plan.

**Files in `~/herd` (committed, no personal name or home path):**

- `AGENTS.md` — short, at the repo root (this is what most agents look for).
- `docs/agent-guide.md` — the same text, or a stub that points at `AGENTS.md`.

**CLI:** `herd help --agent` prints that document to stdout (read from a path compiled in or shipped next to the binary; if missing, print a built-in copy of the same text).

**The guide must cover, with copy-pasteable examples:**

- How to discover Herd: `herd status`, `herd socket-path`, `herd list` / `herd list --json`.
- How to read a pane: `herd read <name>`, `herd read <name> --history --lines 200`, `--json`.
- How to send a prompt or raw text: `herd prompt <name> --wait --until idle -- "…"`, `herd send <name> -- "…"`, `herd keys <name> Enter`.
- How to wait and stop: `herd wait <name> --until done --timeout 60000`, `herd stop <name>` (only when asked).
- How to start a pane: `herd run <name> [--cwd PATH] -- <cmd> [args…]` (argv only, never `sh -c` with untrusted names).
- That the user already has a terminal; Herd has no visible terminal UI; `herd read` is the attach-free view.
- That other same-uid agents may use the same CLI.

**Safety rules in the guide:**

- Never send Escape to an agent pane unless the user clearly asked for that key.
- Do not `herd stop` (or otherwise kill) an agent you were not asked to stop, especially someone else's pane.
- Do not put secrets, tokens, or prompt content into log-facing arguments; do not ask Herd to log screen dumps. Herd itself must not log send/prompt payloads.
- Check `herd status` first; if Herd is disabled, stop and say so rather than fighting the flag.
- Do not add remotes, push, or edit the Neovim config unless asked.

No keymaps are added as part of this section.
