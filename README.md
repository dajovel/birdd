# Herd

Herd is a headless supervisor for named agent panes. The daemon `herdd` owns each pane's PTY and an in-memory screen. The `herd` CLI lists panes, reads that screen, sends input, and stops panes. Herd does not open a terminal window.

Milestone 1 speaks protocol version 1 over one local Unix socket. There is no TCP, UDP, or remote access.

## Commands

```
herd enable
herd disable
herd status
herd run <name> [--cwd PATH] -- <cmd> [args...]
herd list
herd get <name>
herd read <name> [--lines N] [--history] [--screen]
herd attach <name> [--observe] [--cols N --rows N]
herd send <name> -- <text>
herd prompt <name> [--wait] [--until STATE] [--timeout MS] <text>
herd keys <name> <KEY>...
herd wait <name> [--until STATE] [--timeout MS]
herd seen <name>
herd seen --all
herd hook <claude|codex>
herd hooks print|install|uninstall <claude|codex> [--dir PATH]
herd stop <name>
herd remove <name> [--stop]
herd daemon start|stop|status
herd socket-path
herd help --agent
```

Herd is off until `herd enable`. The flag is `$XDG_CONFIG_HOME/herd/config.json`, or `~/.config/herd/config.json` when `XDG_CONFIG_HOME` is unset. A missing file, a missing `enabled` field, or `"enabled": false` means disabled. The directory is mode `0700` and the file is mode `0600`. The file stores only that flag.

`herd enable` turns the flag on and does not spawn panes. `herd disable` turns it off for new work and does not kill panes that are already running. `herd run`, `herd send`, `herd prompt`, `herd keys`, `herd attach`, and `herd daemon start` then fail with `disabled`. `list`, `read`, and `stop` can still talk to a daemon that is already up. `herd status` prints the flag, whether `herdd` is running, and the socket path, and it does not start the daemon.

When Herd is enabled, `herd` starts the `herdd` binary that sits next to it when the socket is not live. Closing the CLI does not stop a pane. Only `herd stop`, or the pane process exiting, ends it.

`herd help --agent` prints the agent guide. The same text is `AGENTS.md`.

`herd read` prints the visible screen with trailing blank lines removed. `--history` adds scrollback. `--lines N` keeps the last N non-empty lines of the selected view. `--json` adds size, cursor, and title.

`herd attach` streams one pane's live screen, with its colors, on the current terminal and forwards keys to it unchanged (raw mode, window size followed). It uses the same `0600` socket: one JSON request line, one JSON reply line, then the connection streams. One writable attach per pane; a second fails with `attach_busy`, and `--observe` watches without writing. Closing attach detaches and leaves the pane running. See `AGENTS.md` for the frame format.

`send` writes the argument as-is and does not append a newline. `prompt` writes the text and then one Enter (`CR`). `--wait` and `wait` understand `exited`, `quiet` (no new output for a short settle, or the process has exited), `running`, `working`, `idle`, `blocked`, and `done`. `quiet` is byte settle. It is not an activity state.

Lifecycle (`starting`, `running`, `exited`) stays separate from activity (`unknown`, `working`, `idle`, `blocked`, `done`). Each report includes a source and a confidence: `hook` / high, `screen` / medium, or `unknown`. Hooks are the high-confidence source and the only source of `done`. Without hook evidence the daemon reads each live pane's screen twice a second: an approval or yes/no prompt near the bottom is `blocked` (waiting for input), an agent's "esc to interrupt" line, a screen the agent keeps changing, or an OSC title that keeps flipping is `working`, and a screen that stays still for three seconds is `idle`. Screen changes right after input are typing echo and do not count. Screens are not judged in the first two seconds after spawn. Silence, the screen, and process exit do not create `done`. An agent first seen as idle is not `done`. `unknown` means there is no evidence.

`done` is a hook transition from working or blocked to idle whose completion id has not been acknowledged. `herd list` does not acknowledge it. `herd seen <name>` acknowledges the completion id just observed. `herd seen --all` acknowledges each current completion. A new user prompt clears `done`. A later completion is not cleared by an older id.

`herd hook <claude|codex>` reads one JSON object from stdin, keeps the event name, session id, cwd, notification type, and tool name, and drops everything else. It prints nothing and exits 0. It does not start `herdd`. If the socket is down it appends one line to a mode `0600` spool under the runtime directory. The daemon attributes a report from the connecting process's ancestors, not from a pid inside the JSON. `herd hooks print` shows the opt-in snippet. `install` and `uninstall` require `--dir`, show the change, write a backup, and do nothing on a second identical install.

Named keys: `Enter`, `Tab`, `Esc`, `C-c`, `C-d`, `C-z`, `Up`, `Down`, `Left`, `Right`, `BSpace`.

## Runtime directory

On macOS the default directory is the per-user temporary directory from `confstr(_CS_DARWIN_USER_TEMP_DIR)` plus `herd/`. `HERD_RUNTIME_DIR` overrides it. The directory is mode `0700` and must be a real directory owned by the user. The socket is `herd.sock`, mode `0600`. Every connection is checked with `getpeereid` and rejected unless the peer uid matches the daemon.

## What survives

The daemon, not the client, holds the PTYs and the screen. A new `herd list` or `herd read` works after the previous CLI exits.

A daemon exit does not hand the PTYs off. The kernel signals the pane sessions when the master side closes, and the in-memory screen is gone. `herd daemon status` says this when the daemon is stopped. Nothing here resurrects a process.

A state file remembers pane names, completion marks, and the last hook session id and cwd. It does not store the screen or a live process. The path is `$XDG_DATA_HOME/herd/state.json`, or `~/.local/share/herd/state.json` when `XDG_DATA_HOME` is unset. The directory is mode `0700` and the file is mode `0600`. After a restart those names show as lifecycle `exited` with pid 0. A new process can reuse a remembered name only when its pid and start time match.

`herd remove` drops an exited pane from the list (`--stop` stops a live one first). Exited panes also drop out on their own five minutes after they exit, and names remembered from an earlier daemon five minutes after it starts.

`herd stop` signals only that pane's process group: `SIGHUP`, 250 ms, `SIGTERM`, 250 ms, `SIGKILL`, then reap.

## Environment

Pane processes are started from an argv list. Herd does not pass the command through a shell. The child environment is an allowlist (`HOME`, `USER`, `LOGNAME`, `PATH`, `SHELL`, `LANG`, `LC_ALL`, `LC_CTYPE`, `LC_MESSAGES`, `TMPDIR`, `TZ`) plus `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=herd`, `HERD_INSTANCE_ID`, and `HERD_SOCKET`. Host terminal identifiers are not copied.

The default screen is 120 columns by 40 rows. Scrollback keeps 2,000 rows or about 3 MiB per pane, whichever is reached first.

## Logging

`herdd` logs event names, pane names, pids, state names, and errors under the runtime directory. It does not log input, prompts, argv, titles, hook prompt fields, session ids, or screen contents.

## License

MIT. See `LICENSE` and `LICENSES.md`.
