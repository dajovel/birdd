# Herd

Herd supervises named agent panes on this machine. The daemon `herdd` owns each pane's PTY and screen. The `herd` CLI is how you list, read, and write those panes. Herd has no window. The user already has a terminal. `herd read` is the attach-free view.

Herd is off by default. A missing config file, a missing `enabled` field, or `"enabled": false` all mean disabled. Fresh use does nothing until `herd enable`. `herd enable` does not spawn panes. Check `herd status` first. If it says disabled, stop and say so.

Any agent running as the same user may use this CLI. The socket accepts only that uid.

## Discover

```
herd status
herd socket-path
herd list
herd list --json
```

`herd status` prints `enabled: true` or `enabled: false`, whether `herdd` is running, and the socket path. It does not start the daemon.

## Read

```
herd read NAME
herd read NAME --history --lines 200
herd read NAME --json
```

## Send

```
herd send NAME -- "text"
herd prompt NAME --wait --until quiet -- "text"
herd keys NAME Enter
```

`send` writes the argument as given and does not add a newline. `prompt` writes the text and then Enter. Wait states in this build are `quiet`, `exited`, and `running`. `--until idle` and `--until done` are not accepted yet.

## Wait and stop

```
herd wait NAME --until exited --timeout 60000
herd stop NAME
```

Run `herd stop` only when the user asked you to stop that pane. Leave panes you were not asked to stop, including someone else's pane.

## Start

```
herd run NAME -- /bin/sh
herd run NAME --cwd /tmp -- /usr/bin/env
```

Pass an argv list after `--`. Keep untrusted names out of `sh -c`.

`herd run`, `herd send`, `herd prompt`, `herd keys`, and `herd daemon start` fail with `disabled` while the flag is off. `herd list`, `herd read`, and `herd stop` can still reach a daemon that is already running, so live panes can be inspected and wound down. `herd disable` does not kill those panes. While Herd is disabled, Neovim uses herdr again.

## Safety

- Never send Escape (`herd keys NAME Esc`) unless the user clearly asked for that key.
- Do not put secrets, tokens, or prompt text into log-facing arguments, and do not ask Herd to log screen dumps. Herd does not log send or prompt payloads.
- Do not add a git remote, push, or edit the Neovim config unless the user asked.
