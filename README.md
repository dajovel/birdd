# Bird

Bird is a headless supervisor for named agent panes. The daemon `birdd` owns each pane's PTY and an in-memory screen. The `bird` CLI lists panes, reads that screen, sends input, and stops panes. Bird does not open a terminal window.

Milestone 1 speaks protocol version 1 over one local Unix socket. There is no TCP, UDP, or remote access.

## Install

Build with `cargo build --release`. [INSTALL.md](INSTALL.md) has the full macOS (Apple Silicon) install, written for a coding agent to follow step by step: prerequisites, build, installing `bird` and `birdd` into `$HOME/.local/bin`, verification, an optional login item, updating, uninstalling, and troubleshooting.

For AI tools, [llms.txt](llms.txt) is a short map of the repository: what Bird is and where INSTALL.md, AGENTS.md and the `bird` command docs are.


## Commands

```
bird enable
bird disable
bird status
bird run <name> [--cwd PATH] -- <cmd> [args...]
bird new <harness> [--name NAME] [--cwd PATH]
bird harness list|add|edit|remove|enable|disable ...
bird list
bird get <name>
bird read <name> [--lines N] [--history] [--screen]
bird attach <name> [--observe] [--cols N --rows N]
bird send <name> -- <text>
bird prompt <name> [--wait] [--until STATE] [--timeout 60s] <text>
bird keys <name> <KEY>...
bird wait <name> [--until STATE] [--timeout 60s]
bird seen <name>
bird seen --all
bird hook <claude|codex>
bird hooks print|install|uninstall <claude|codex> [--dir PATH]
bird stop <id|name>                 (alias: exit)
bird reattach <id|name> [--observe]
bird resume <id|name> [--stop]
bird restart <id|name> [--stop]
bird remove <id|name> [--stop]
bird daemon start|stop|restart|status
bird socket-path
bird help --agent

bird agents --json
bird state <name> --json
bird reply <name> --json
bird read <name> --since LINE --json
bird pending --json
bird answer <name> <number|label> [--wait --until idle] --json
bird events [--since CURSOR] [--wait 25s] --json
bird inbox on|off|status [--json]
bird inbox [--since N | --unread] [--limit N] --json
bird inbox ack N
bird inbox clear [<agent>]
bird help [<command>] --json
```

The last group is for bots that call in through one-shot shell commands; `AGENTS.md` ("For bots", "Inbox") describes the loop and the safety rules. The inbox is off until `bird inbox on`; `bird help --json` describes every command from the same table the CLI runs on.

Bird is off until `bird enable`. The flag is `$XDG_CONFIG_HOME/bird/config.json`, or `~/.config/bird/config.json` when `XDG_CONFIG_HOME` is unset. A missing file, a missing `enabled` field, or `"enabled": false` means disabled. The directory is mode `0700` and the file is mode `0600`. The file stores only that flag.

`bird enable` turns the flag on and does not spawn panes. `bird disable` turns it off for new work and does not kill panes that are already running. `bird run`, `bird send`, `bird prompt`, `bird keys`, `bird attach`, and `bird daemon start` then fail with `disabled`. `list`, `read`, and `stop` can still talk to a daemon that is already up. `bird status` prints the flag, whether `birdd` is running, and the socket path, and it does not start the daemon.

When Bird is enabled, `bird` starts the `birdd` binary that sits next to it when the socket is not live. Closing the CLI does not stop a pane. Only `bird stop`, or the pane process exiting, ends it.

`bird help --agent` prints the agent guide. The same text is `AGENTS.md`.

`bird read` prints the visible screen with trailing blank lines removed. `--history` adds scrollback. `--lines N` keeps the last N non-empty lines of the selected view. `--json` adds size, cursor, and title.

`bird attach` streams one pane's live screen, with its colors, on the current terminal and forwards keys to it unchanged (raw mode, window size followed). It uses the same `0600` socket: one JSON request line, one JSON reply line, then the connection streams. One writable attach per pane; a second fails with `attach_busy`, and `--observe` watches without writing. Closing attach detaches and leaves the pane running. See `AGENTS.md` for the frame format.

`send` writes the argument as-is and does not append a newline. `prompt` writes the text and then one Enter (`CR`). `--wait` and `wait` understand `exited`, `quiet` (no new output for a short settle, or the process has exited), `running`, `working`, `idle`, `blocked`, and `done`. `quiet` is byte settle. It is not an activity state.

A permission or approval prompt is `blocked` even while the screen above it keeps changing or its footer says "Esc to cancel": the waiting check runs before every working signal, and it also replaces a hook's `working` or `idle` (hooks fire when a tool starts, before the agent asks). Waiting is a waiting phrase near the bottom ("Do you want to proceed?", "Enter to select", "↑/↓ to navigate", "Press enter to confirm", "(y/n)", …) or a numbered menu with at least two answers (`❯ 1. Allow` / `2. Deny`, `› 1. Yes, proceed` / `3. No, and tell Codex …`). This covers the Claude Code, Codex, and Grok approval prompts.

`background: true` (in `list --json` and `get`) is a note, not an activity: the screen says a shell the agent started is still running in the background ("Running in the background", "N background tasks", a background terminal) while the agent itself is free. Such a pane reads `idle` even while a footer timer ticks; a working or waiting marker still wins. The note clears when the line goes away.

Lifecycle (`starting`, `running`, `exited`) stays separate from activity (`unknown`, `working`, `idle`, `blocked`, `done`). Each report includes a source and a confidence: `hook` / high, `screen` / medium, or `unknown`. Hooks are the high-confidence source and the only source of `done`. Without hook evidence the daemon reads each live pane's screen twice a second: an approval or yes/no prompt near the bottom is `blocked` (waiting for input), an agent's "esc to interrupt" line, a screen the agent keeps changing, or an OSC title that keeps flipping is `working`, and a screen that stays still for three seconds is `idle`. Screen changes right after input are typing echo and do not count. Screens are not judged in the first two seconds after spawn. Silence, the screen, and process exit do not create `done`. An agent first seen as idle is not `done`. `unknown` means there is no evidence.

`done` is a hook transition from working or blocked to idle whose completion id has not been acknowledged. `bird list` does not acknowledge it. `bird seen <name>` acknowledges the completion id just observed. `bird seen --all` acknowledges each current completion. A new user prompt clears `done`. A later completion is not cleared by an older id.

`bird hook <claude|codex>` reads one JSON object from stdin, keeps the event name, session id, cwd, notification type, and tool name, and drops everything else. It prints nothing and exits 0. It does not start `birdd`. If the socket is down it appends one line to a mode `0600` spool under the runtime directory. The daemon attributes a report from the connecting process's ancestors, not from a pid inside the JSON. `bird hooks print` shows the opt-in snippet. `install` and `uninstall` require `--dir`, show the change, write a backup, and do nothing on a second identical install.

## The birdd app

For a person at a terminal: type `birdd` (no arguments) in an interactive
terminal, or `bird tui` (alias `bird ui`). It is a full-screen client of the
same socket; quitting it (`q`) stops nothing.

- **Agents**: every agent with a state glyph (`●` working, `◆` waiting, `✓`
  done, `○` idle, `✕` exited), waiting ones first, the open question with
  its options, and a live colored preview. Enter attaches and you type into
  the agent; `o` observes. `p` prompt, `a` answer, `m` mark seen, `n` new
  agent (from the enabled harnesses), `e` rename, `s` stop, `r`/`R`
  resume/restart, `x` remove: each stop, resume, restart, and remove asks
  first and shows the exact `bird` command.
- **Attached**: every key goes to the agent (Escape, Tab, and Shift-Tab
  included) except the leader, `Ctrl-]`. `Ctrl-] d` detaches, `Ctrl-]
  Ctrl-]` sends a real `Ctrl-]`, `Ctrl-] n` / `Ctrl-] p` move to the next or
  previous agent. The agent is drawn under a one-line bar that names it;
  `bird config tui.attach passthrough` hands the whole terminal over instead,
  like `bird attach`.
- **Inbox** (while `bird inbox on`): newest first, unread bold; ack, answer,
  clear, and jump to the agent.
- **Commands**: every `bird` command from the same table as `bird help
  --json`, with search, details, and a form that shows the exact argv before
  it runs (ask-first commands confirm twice).
- **Config**: every setting as an on/off switch (with the word on it) or a
  value, each naming the command it runs: Bird itself, alerts and their
  per-event switches, notify and its fields, the inbox, each harness, and the
  app's own `tui.*` settings (mouse, off by default; ASCII glyphs; motion,
  off by default; attach style; leader).

Tab and Shift-Tab move between tabs; `?` lists the keys of the current tab.
The look follows the Neovim `grok` colorscheme. `NO_COLOR` turns color off
(focus stays readable through reverse video, bold, and the `▌` bar); without
`COLORTERM=truecolor` the app uses the 256-color palette. Nothing moves by
itself and an idle app writes nothing to the terminal.

`birdd` opens the app only with no arguments, a terminal on stdin and
stdout, and as the terminal's foreground job. Every other start is the
daemon, exactly as before (`bird daemon start`, the launchd item,
`birdd &`). `birdd --daemon` always starts the daemon, `birdd --tui` always
opens the app, `birdd --help` says so. The design is
[docs/TUI-DESIGN.md](docs/TUI-DESIGN.md).

## Pane lifecycle

This is the stable surface for any client (the Neovim float is one). Every call is on the daemon socket and every CLI form accepts `--json`.

- **Ids.** Every pane has a stable `id` (12 hex characters) next to its name, in `pane.list`, `pane.get`, and every launch reply. The id stays through stop, resume, restart, rename, and `bird daemon restart`, and ends with `remove`. Socket methods take `{"id": …}` or `{"name": …}`; `name` may also hold an id (a name wins when both match). CLI commands that say `<id|name>` take either.
- **Stop / exit.** `bird stop` (`pane.stop`) ends the agent and keeps the named pane, its id, and its last screen. It stays listed as `exited` until `remove`. Nothing drops out on its own.
- **Reattach.** `bird reattach <id|name>` attaches to a live pane like `attach`. On an exited pane it prints the frozen last screen and the commands that start it again. `--json` never attaches: it prints `{"pane", "live", "screen"}`.
- **Resume.** `bird resume <id|name>` (`pane.resume`) starts the agent again on its own conversation: `claude --resume ID`, `codex resume ID`, `grok --resume ID`, keeping the other launch flags. The session id comes from the agent's hooks, or, with no hooks installed, from the agent's own records while it runs (read only, the pane's own processes only): Claude's `sessions/<pid>.json` under `$CLAUDE_CONFIG_DIR` or `~/.claude`, Grok's `active_sessions.json` under `$GROK_HOME` or `~/.grok`, and the Codex `rollout-…-<id>.jsonl` transcript the process has open. birdd checks every few seconds and again just before a stop, and keeps the last id after the agent exits. With no usable session id, or another program, it restarts clean. The reply says `"resumed": true|false`.
- **Restart.** `bird restart <id|name>` (`pane.restart`) runs the original argv in the original cwd.
- Resume and restart refuse a live pane with `pane_running` unless `--stop` (`"stop": true`), which stops it first. Both keep the name and id.
- **Remove.** `bird remove <id|name>` (`pane.remove`) drops a pane from the list. A live pane needs `--stop`.
- **Daemon restart.** `bird daemon restart` (`daemon.restart`) stops birdd and its panes, starts the birdd binary on disk, and brings back every pane that was live, with its name, id, cwd, and argv, resuming the agent's conversation where a session id is known. Exited panes stay exited. Against an older birdd without `daemon.restart`, the CLI reads each live pane's argv, cwd, and session id first and starts them on the new daemon itself (ids are new then).
- **Outdated daemon.** `bird status` and `bird daemon status` say when the birdd on disk is newer than the running daemon (`"daemon_outdated": true`). Bird never restarts itself; run `bird daemon restart`.
- **Settings.** `bird config show_last_screen on|off` (default on) says whether clients show an exited agent's last screen in its preview. `bird config --json` lists every setting. Over the socket: `config.get` returns the same object, and `config.set {"key": "show_last_screen", "value": false}` changes `sounds`, `notifications`, or `show_last_screen` and returns them all.
- `pane.spawn` also takes `"resume_session"` (start `argv` on that agent session) and `"env"` (an object of variables from the client). Omitting `env`, as an older client does, uses the daemon's own environment. `pane.restart` and `pane.resume` take the same `"env"`.
- Pane fields for clients: `id`, `agent` (`claude`, `codex`, `grok`, or null), `resumable` (resume would reopen a conversation), `restartable` (a launch argv is stored), `resumed` (this run is a resume), `exit_code`, and `screen_kept` (false for a pane from an earlier daemon). `pane.get` adds `argv` (launch), `run_argv` (running), and `launch_cwd`.

Named keys: `Enter`, `Tab`, `Esc`, `C-c`, `C-d`, `C-z`, `Up`, `Down`, `Left`, `Right`, `BSpace`.

## Runtime directory

On macOS the default directory is the per-user temporary directory from `confstr(_CS_DARWIN_USER_TEMP_DIR)` plus `bird/`. `BIRD_RUNTIME_DIR` overrides it. The directory is mode `0700` and must be a real directory owned by the user. The socket is `bird.sock`, mode `0600`. Every connection is checked with `getpeereid` and rejected unless the peer uid matches the daemon.

## What survives

The daemon, not the client, holds the PTYs and the screen. A new `bird list` or `bird read` works after the previous CLI exits.

A daemon exit does not hand the PTYs off. The kernel signals the pane sessions when the master side closes, and the in-memory screen is gone. `bird daemon status` says this when the daemon is stopped. Only `bird daemon restart` starts panes again, and only the ones that were live when it ran.

A state file remembers each pane's name, id, launch argv and cwd, completion marks, and the last hook session id and cwd. It does not store the screen, a live process, or the pane's environment. The launch argv is stored as given to `bird run`, so keep secrets out of it. The path is `$XDG_DATA_HOME/bird/state.json`, or `~/.local/share/bird/state.json` when `XDG_DATA_HOME` is unset. The directory is mode `0700` and the file is mode `0600`. After a restart those names show as lifecycle `exited` with pid 0. A new process can reuse a remembered name only when its pid and start time match.

`bird remove` drops a pane from the list (`--stop` stops a live one first). Exited panes stay until removed.

`bird stop` signals only that pane's process group: `SIGHUP`, 250 ms, `SIGTERM`, 250 ms, `SIGKILL`, then reap.

## Environment

Pane processes are started from an argv list. Bird does not pass the command through a shell.

A pane inherits the environment of the `bird` process that started it (`bird run`, `bird new`, `bird restart`, `bird resume`, and those same commands from the app). That is the environment of the terminal you ran `bird` in, so API keys, proxy and CA settings, `XDG_*`, `SSH_AUTH_SOCK`, and anything else you exported are kept. This still holds when `birdd` was started earlier by launchd or left running from another shell: the client sends its environment with the launch request. An older client that leaves `env` out gets the daemon's own environment instead. `bird daemon restart` brings live panes back with the new daemon's environment, which is the environment of the `bird` that ran the restart, because that environment is not saved.

Host terminal and multiplexer identifiers are removed so the pane's PTY is not mistaken for the terminal Bird is running in: `TERM`, `COLORTERM`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`, `TMUX`, `TMUX_PANE`, `STY`, `WT_SESSION`, `TERMINAL_EMULATOR`, `LC_TERMINAL`, `LC_TERMINAL_VERSION`, and names starting with `GHOSTTY_`, `KITTY_`, `ITERM_`, `VSCODE_`, `WEZTERM_`, `ALACRITTY_`, `KONSOLE_`, or `BIRD_`. Bird then sets `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=bird`, `BIRD_INSTANCE_ID`, `BIRD_SOCKET`, and `BIRD_PANE` (the pane's stable id, for `bird rename --self`). If `PATH` is missing it becomes `/usr/bin:/bin:/usr/sbin:/sbin`.

Environment values are not written to the state file, the daemon log, the inbox, or a webhook.

The default screen is 120 columns by 40 rows. Scrollback keeps 2,000 rows or about 3 MiB per pane, whichever is reached first.

## Logging

`birdd` logs event names, pane names, pids, state names, and errors under the runtime directory. It does not log input, prompts, argv, titles, hook prompt fields, session ids, or screen contents.

## License

MIT. See `LICENSE` and `LICENSES.md`.
