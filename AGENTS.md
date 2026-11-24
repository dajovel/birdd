# Herd

Herd supervises named agent panes on this machine. The daemon `herdd` owns each pane's PTY and screen. The `herd` CLI is how you list, read, and write those panes. Herd has no window. The user already has a terminal. `herd read` is the attach-free text view. `herd attach` is the live, colored view for a person at a terminal.

Herd is off by default. A missing config file, a missing `enabled` field, or `"enabled": false` all mean disabled. Fresh use does nothing until `herd enable`. `herd enable` does not spawn panes. Check `herd status` first. If it says disabled, stop and say so.

Any agent running as the same user may use this CLI. The socket accepts only that uid. That same user may run `herd hook`.

## Discover

```
herd status
herd socket-path
herd list
herd list --json
```

`herd status` prints `enabled: true` or `enabled: false`, whether `herdd` is running, and the socket path. It does not start the daemon.

`herd list` and `herd get` show lifecycle, activity, source, and confidence. Lifecycle is `starting`, `running`, or `exited`, and follows the process only. A pane is `starting` until its first output or one second after spawn, then `running`. It is `exited` only after the process has been reaped. Activity is `unknown`, `working`, `idle`, `blocked`, or `done`. Source `hook` is high confidence. Source `screen` is medium confidence: without hooks the daemon reads the pane's screen, and an approval or yes/no prompt is `blocked` (waiting for input), an "esc to interrupt" line or a moving screen is `working`, and a still screen is `idle`. The screen never reports `done`. Source `unknown` means there is no evidence yet. `unknown` is a real activity. Listing a pane does not acknowledge a completion.

## Read

```
herd read NAME
herd read NAME --history --lines 200
herd read NAME --json
```

## Attach

```
herd attach NAME
herd attach NAME --observe
herd attach NAME --cols 120 --rows 40
```

`herd attach` shows the pane's live screen, with color, on the terminal it runs in, and forwards every key you type to the pane unchanged. It puts that terminal in raw mode and follows its window size. Start it as an argv list, for example `jobstart({ "herd", "attach", name }, { term = true })`, never through a shell. It needs Herd enabled; a live attach ends within about a second of `herd disable`.

Only one writable attach per pane. A second one fails with `attach_busy`. `--observe` watches the same stream and ignores input; it may resize the pane only while no writer is attached. Closing the attach process, or its terminal, detaches. The pane keeps running. Only `herd stop` ends the process. When the pane exits, attach prints a short note and exits 0.

Agents should prefer `read`, `send`, and `prompt`. Attach is for a person at a terminal.

Protocol: the client sends one JSON line, `{"id":1,"method":"pane.attach","params":{"name":N,"mode":"write"|"observe","cols":C,"rows":R}}`, and gets one JSON reply line. After an ok reply the same connection streams. The daemon sends raw terminal bytes: first a snapshot of the current screen rebuilt with SGR colors, cursor, and replayed modes, then the pane's own PTY output. The client sends frames `[kind u8][len u16 big-endian][payload]`: kind 0 is input bytes, kind 1 is a resize (`cols u16`, `rows u16`), kind 2 detaches. Herd never interprets the input bytes.

## Send

```
herd send NAME -- "text"
herd prompt NAME --wait --until quiet -- "text"
herd keys NAME Enter
```

`send` writes the argument as given and does not add a newline. `prompt` writes the text and then Enter. When the program has bracketed paste on, `prompt` wraps the text in paste markers, so an embedded newline or CR is pasted, not submitted. `prompt --wait --until quiet` waits for output after the prompt, then for output to settle.

## Wait, done, and seen

```
herd wait NAME --until exited --timeout 60000
herd wait NAME --until working --timeout 60000
herd wait NAME --until idle --timeout 60000
herd wait NAME --until blocked --timeout 60000
herd wait NAME --until done --timeout 60000
herd seen NAME --id N
herd seen NAME
herd seen --all
herd stop NAME
herd remove NAME
```

`--until` also accepts `quiet` and `running`. `quiet` means output has settled, or the process has exited. It does not mean the agent is idle. `--until idle` also matches `done`, because a finished turn is idle. Use `--until done` when you need an unacknowledged completion. `--timeout` is milliseconds, at most 120000. A miss fails with `timeout`.

`done` is a hook report that the main agent went from working or blocked to idle, and that completion has not been acknowledged. Silence, a CPU drop, a hint, or the process exiting does not create `done`. An agent that starts out idle is not `done`. Exit is lifecycle `exited`. A recorded completion stays recorded on its own. A `SessionEnd` hook sets `session_ended: true` but does not change lifecycle; `/clear` ends one session and starts another while the process keeps running, and `wait --until exited` still waits for the process.

`herd seen NAME --id N` acknowledges completion `N`, the `completion_id` you read from `list`, `get`, `wait`, or `prompt --wait`. Prefer it: a newer completion that arrived after you looked stays `done`. `herd seen NAME` without `--id` acknowledges whatever completion is current. `herd seen --all` acknowledges each current completion. A new user prompt clears `done`. A late seen of an older completion does not clear a newer one.

`herd remove` drops an exited pane from `herd list`; it refuses a live pane unless `--stop` is given. Exited panes stay listed, with their last screen, until removed. Run `herd stop` only when the user asked you to stop that pane. Stopping a pane that already exited sends no signal. Leave panes you were not asked to stop, including someone else's pane.

## Hooks

```
herd hook claude
herd hook codex
herd hooks print claude
herd hooks install claude --dir PATH
herd hooks uninstall claude --dir PATH
```

`herd hook` reads one JSON payload from stdin. It keeps the event name, session id, cwd, notification type, and tool name. It exits 0 and prints nothing. It does not start `herdd`. If the socket is down it appends one spool line and still exits 0. Do not put secrets or prompt text in hook payloads. Herd drops those fields and does not log them.

Install and uninstall are opt-in. They require `--dir`, show the change, and write a backup before editing an existing file. Pass a directory you mean to edit.

## Lifecycle

```
herd list --json                 # each pane has a stable "id"
herd reattach NAME               # live: attach; exited: print the frozen screen
herd resume NAME                 # reopen the agent's own conversation, or restart clean
herd restart NAME                # run the original argv in the original cwd
herd remove NAME
herd daemon restart              # restart herdd; live panes come back, resumed where possible
```

Commands take the pane id or the name. `herd stop` keeps the pane and its last screen; it stays listed until `herd remove`. `resume` and `restart` refuse a live pane unless `--stop`. Run `stop`, `resume --stop`, `restart --stop`, `remove`, and `daemon restart` only when the user asked: each one ends a running agent. `herd status` says when the herdd on disk is newer than the running daemon; tell the user, do not restart it yourself.

## Start

```
herd run NAME -- /bin/sh
herd run --name NAME -- /bin/sh
herd run --name NAME --cwd /tmp -- /usr/bin/env
```

Pass an argv list after `--`. Keep untrusted names out of `sh -c`. Give the name once, either positionally or with `--name`. Names match `[A-Za-z0-9._-]`, are 1 to 64 characters, and do not start with `-`.

## Names

```
herd rename OLD NEW
herd rename --json OLD NEW
```

`herd rename` renames a live or remembered pane in one step. The new name shows at once in `list`, `get`, `wait`, `seen`, hook results, and the log, and it is saved with the remembered marks. An illegal name fails with `invalid_name`. A name already used by a live or remembered pane fails with `name_taken`. A missing pane fails with `not_found`. Renaming does not touch the process. Rename only panes the user asked you to rename.

## Sounds and notifications

```
herd config
herd config sounds on
herd config notifications on
herd config sounds off
herd config notifications off
```

Sounds and notifications are off until you turn them on, even after `herd enable`. When a live pane becomes `done` or `blocked`, Herd can play a system sound with `/usr/bin/afplay` (`Glass` for done, `Sosumi` for blocked) and show a notification with `/usr/bin/osascript`. The notification says only the pane name and the state, for example `agent: done`. It never includes prompt text, screen text, or hook payloads. Both run as argv lists, not through a shell, and Herd does not wait for them. `working`, `idle`, and `unknown` never alert.

The flags live in the same `config.json` as `enabled`, and `herd enable` and `herd disable` keep them:

```
{ "enabled": true, "sounds": false, "notifications": false,
  "sound_events": { "done": true, "blocked": true },
  "notification_events": { "done": true, "blocked": true } }
```

`sounds` and `notifications` default to false. Each per-event key defaults to true once its master flag is on; set one to `false` to silence that event. Do not turn alerts on unless the user asked for them.

`herd run`, `herd send`, `herd prompt`, `herd keys`, `herd attach`, `herd resume`, `herd restart`, `herd daemon start`, and `herd daemon restart` fail with `disabled` while the flag is off. The daemon enforces this too, so a direct socket client cannot bypass it. `herd list`, `herd read`, `herd wait`, `herd seen`, `herd stop`, and `herd remove` can still reach a daemon that is already running, so live panes can be inspected and wound down. `herd disable` does not kill those panes. While Herd is disabled, Neovim uses herdr again.

## After a restart

`herdd` keeps the screen in memory. When the daemon exits, the PTY closes. The process and the screen are gone. A small state file remembers pane names, completion marks, and the last hook session id and cwd. It does not remember the screen or a live process. After `herd daemon start`, those names show as lifecycle `exited` with pid 0. Herd does not resurrect the process. A later process can pick up a remembered name's marks only after its pid and start time match. A fresh `herd run NAME` reusing a remembered name starts clean: not `done`, no inherited session id.

## Safety

- Never send Escape (`herd keys NAME Esc`) unless the user clearly asked for that key.
- Do not put secrets, tokens, or prompt text into log-facing arguments, and do not ask Herd to log screen dumps. Herd does not log send or prompt payloads.
- Do not add a git remote, push, or edit the Neovim config unless the user asked.
