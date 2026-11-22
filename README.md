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
herd send <name> -- <text>
herd prompt <name> [--wait] [--until STATE] [--timeout MS] <text>
herd keys <name> <KEY>...
herd wait <name> [--until STATE] [--timeout MS]
herd stop <name>
herd daemon start|stop|status
herd socket-path
herd help --agent
```

Herd is off until `herd enable`. The flag is `$XDG_CONFIG_HOME/herd/config.json`, or `~/.config/herd/config.json` when `XDG_CONFIG_HOME` is unset. A missing file, a missing `enabled` field, or `"enabled": false` means disabled. The directory is mode `0700` and the file is mode `0600`. The file stores only that flag.

`herd enable` turns the flag on and does not spawn panes. `herd disable` turns it off for new work and does not kill panes that are already running. `herd run`, `herd send`, `herd prompt`, `herd keys`, and `herd daemon start` then fail with `disabled`. `list`, `read`, and `stop` can still talk to a daemon that is already up. `herd status` prints the flag, whether `herdd` is running, and the socket path, and it does not start the daemon.

When Herd is enabled, `herd` starts the `herdd` binary that sits next to it when the socket is not live. Closing the CLI does not stop a pane. Only `herd stop`, or the pane process exiting, ends it.

`herd help --agent` prints the agent guide. The same text is `AGENTS.md`.

`herd read` prints the visible screen with trailing blank lines removed. `--history` adds scrollback. `--lines N` keeps the last N non-empty lines of the selected view. `--json` adds size, cursor, and title.

`send` writes the argument as-is and does not append a newline. `prompt` writes the text and then one Enter (`CR`). In this milestone, `--wait` and `wait` understand `exited`, `quiet` (no new output for a short settle, or the process has exited), and `running`. Rich activity states are not detected; activity stays `unknown`.

Named keys: `Enter`, `Tab`, `Esc`, `C-c`, `C-d`, `C-z`, `Up`, `Down`, `Left`, `Right`, `BSpace`.

## Runtime directory

On macOS the default directory is the per-user temporary directory from `confstr(_CS_DARWIN_USER_TEMP_DIR)` plus `herd/`. `HERD_RUNTIME_DIR` overrides it. The directory is mode `0700` and must be a real directory owned by the user. The socket is `herd.sock`, mode `0600`. Every connection is checked with `getpeereid` and rejected unless the peer uid matches the daemon.

## What survives

The daemon, not the client, holds the PTYs and the screen. A new `herd list` or `herd read` works after the previous CLI exits.

A daemon exit does not hand the PTYs off. The kernel signals the pane sessions when the master side closes, and the in-memory screen is gone. `herd daemon status` says this when the daemon is stopped. Nothing here resurrects a process.

`herd stop` signals only that pane's process group: `SIGHUP`, 250 ms, `SIGTERM`, 250 ms, `SIGKILL`, then reap.

## Environment

Pane processes are started from an argv list. Herd does not pass the command through a shell. The child environment is an allowlist (`HOME`, `USER`, `LOGNAME`, `PATH`, `SHELL`, `LANG`, `LC_ALL`, `LC_CTYPE`, `LC_MESSAGES`, `TMPDIR`, `TZ`) plus `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=herd`, `HERD_INSTANCE_ID`, and `HERD_SOCKET`. Host terminal identifiers are not copied.

The default screen is 120 columns by 40 rows. Scrollback keeps 2,000 rows or about 3 MiB per pane, whichever is reached first.

## Logging

`herdd` logs event names, pane names, pids, byte counts, and errors under the runtime directory. It does not log input, prompts, argv, titles, or screen contents.

## License

MIT. See `LICENSE` and `LICENSES.md`.
