# Bird

> **Installing or updating Bird?** Follow [INSTALL.md](INSTALL.md) step by step, and run each Verify block. Do not install system software without the user's OK, and never overwrite an installed binary in place (copy to a temp file, then `mv`).

Bird supervises named agent panes on this machine. The daemon `birdd` owns each pane's PTY and screen. The `bird` CLI is how you list, read, and write those panes. Bird has no window. The user already has a terminal. `bird read` is the attach-free text view. `bird attach` is the live, colored view for a person at a terminal.

Bird is off by default. A missing config file, a missing `enabled` field, or `"enabled": false` all mean disabled. Fresh use does nothing until `bird enable`. `bird enable` does not spawn panes. Check `bird status` first. If it says disabled, stop and say so.

Any agent running as the same user may use this CLI. The socket accepts only that uid. That same user may run `bird hook`.

## For bots (one-shot shell calls)

This section is for assistants that reach this Mac through one-shot,
non-interactive shell commands (zsh, no TTY, no stdin, about 30 s per call,
paid per output token). Every command below is a single call that returns one
line of compact JSON. Nothing needs a socket held open; poll instead.

States (`state`): `idle` (ready for a prompt), `working`, `waiting` (a
question or permission prompt needs an answer), `exited`, `starting`,
`unknown`.

```
bird agents --json                       # [{"name","agent","state","cwd"}]
bird state NAME --json                   # {"name","agent","state","cursor"} + "question" while waiting
bird prompt NAME "text" --wait --until idle --timeout 25s --json
bird prompt NAME "text" --json           # {"bytes","turn"}: the turn id this prompt started
bird wait NAME --turn N --timeout 25s --json      # until turn N is over (or a question, or exit)
bird reply NAME --json                   # {"name","state","reply","turn"}: answer to the last prompt
bird read NAME --since LINE --json       # {"from","cursor","lines"}: only lines from LINE on
bird pending --json                      # [{"name","agent","question":{"id","text","options":[[1,"Allow"],...],...}}]
bird answer NAME 1 --question ID --wait --until idle --json   # or a label: yes, no, allow, deny, Red
bird answer NAME --text "blue" --question ID --json           # the question's free-text field
bird events --since CURSOR --json        # {"cursor","events":[{"seq","t","name","from","to"}]}
bird events --since CURSOR --wait 25s --json    # returns as soon as something changes
bird inbox --since N --json              # {"latest","acked","entries":[...]}: what happened, kept on disk
bird inbox ack N --json                  # mark entries up to N as read
bird help --json                         # every command: usage, purpose, args, output, example
bird help NAME --json                    # one command
```

`bird help --json` is generated from the same table the CLI dispatches on,
so it lists exactly the commands `bird` has. Each entry has `name`,
`aliases`, `usage`, `purpose`, `args` (`[{"name","about"}]`), `output`
(the `--json` shape), `example`, and `ask_first` (true for commands that
change or end something the user cares about: ask before running them).

### How a bot uses birdd

1. Wake up. The webhook POST (see "Notifications") wakes you; with the inbox
   on, its body has `"inbox": N`. Without a webhook, poll
   `bird inbox --unread --json` or `bird events --wait 25s --json`.
2. Read what happened: `bird inbox --since LAST --json`, where `LAST` is the
   highest `seq` you handled (or `--unread`). Each entry has `kind`
   (`waiting`, `done`, `exited`, `notify`), `name` (the pane), `agent`,
   `text`, `question` (`{"text","options"}` while waiting, else null), and
   `cursor` (for `bird read NAME --since CURSOR`).
3. Act: for `waiting`, check `bird state NAME --json` is still `waiting`,
   then `bird answer NAME <number|label> --wait --until idle --json`. For
   `done`, read `bird reply NAME --json`, then send the next task with
   `bird prompt NAME "text" --wait --until idle --timeout 25s --json`.
4. Acknowledge: `bird inbox ack N` with the highest `seq` you handled. A
   newer entry that arrived meanwhile stays unread.

The loop for one task:

1. `bird state NAME --json`. Prompt only when `state` is `idle`.
2. `bird prompt NAME "text" --wait --until idle --timeout 25s --json`. It
   returns when the agent is idle again (with `reply`, the answer without the
   input box or footer), when it asks something (`state: waiting` with
   `question`), or after the timeout (`timed_out: true`: the agent keeps
   working; check later with `bird state`, then `bird reply`).
3. On `waiting`: read `question.text` and `question.options`, decide, then
   `bird answer NAME <number|label> --question ID --wait --until idle --json`.
   The reply comes back the same way.

Questions: `question` is
`{"id","text","options":[[n,label],...],"multi","selected","free_text":{"key","label"}|null,"choices":[{"key","label","about"?,"text"?}]}`.
It covers Claude and Codex numbered menus and Grok's radio `(○)`/`(●)`
and checkbox `[ ]` cards, with lettered keys such as Grok's `z` text field.
`id` names this question (same text and choices, same id); pass it as
`--question ID` and an answer meant for an earlier question is refused
with `stale_question` instead of landing on a new one. A label that
matches several options (`yes` when two start with Yes) is refused with
`ambiguous`: give the number. Several options, comma separated (`1,3`),
only when `multi` is true. A free-text field is answered with
`--text "..."` (one line; control characters, including Escape, are
dropped), never by its key. The answer reply has `advanced`: true when the
question left the screen or changed; false (with `warning`) means it is
still up, so read it again before answering again.

Turns: every `bird prompt` starts a turn and returns its id (`"turn": N`);
`bird answer` continues the open turn (or starts one) and returns it too.
Enter typed in an attach (or sent with `send`/`keys`) starts one as well
(kind `input`). So does an agent that wakes up on its own (kind `self`)
when a background task it left running ends (Claude's `1 shell still
running`): the task leaves the agent's footer (Claude's `1 shell`), and
within 30 s the agent shows its own working sign (a spinner or `esc to
interrupt` line, a spinner title, or its hook). Background text left in the
transcript, or a footer that still counts the task, is no end, so a spinner
next to it is no turn, and a count that comes back cancels the end. Without
hooks, other turns an agent starts by itself send no `done`. A working
agent is idle only 3 s after its last sign of work (its spinner, its title,
its output changing), even with a background note on screen, so a short
gap (the spinner gone for a moment) does not end a turn.
A `done` event (webhook and inbox) is sent once per turn,
when that turn ends, or when the agent's own hook reports a completion;
never for a screen that moved and went still without a turn (a start, a
resume, a redraw, a resize by an attach or the app's preview), and never
twice for the same turn. After a resize (an attach, the app's preview)
the agent redraws for the new size, Codex for seconds: until its screen
has been still for 1 s (at most 10 s), nothing on it counts as work and
the state stays as it was; only a question shows.
`bird state`, `bird reply`, `bird get`, `wait --turn N`, and the `done`
inbox entry and webhook all carry
`"turn": {"id","kind","done","done_by","started_ms","done_ms"}` (inbox
entries: `"turn": N, "done_by"`). `done_by` says how the end was known:
`hook` (the agent's own hook confirmed it: see `bird hooks`), `screen`
(guessed from a screen that went still), or `exited`. `prompt --wait` and
`answer --wait` wait for their own turn to end, so an early still screen
before the agent starts is not taken for the answer.

Rules the daemon enforces:

- A prompt to an agent pane (claude, codex, grok) is refused mid-turn:
  error `busy` while working, `waiting` while a question is open (use
  `bird answer`), so a prompt never lands in the middle of a turn.
- `bird answer` works only while the agent is `waiting` (`not_waiting`
  otherwise) and only picks the option you name. Nothing is approved for you;
  there is no default and no auto-approve.
- The socket is owner-only (mode 0600, same uid). There is no network
  listener.

Cursors: `bird state` and `bird read` return `cursor`, a line number. Pass it
as `--since` next time to get only what came after. `read --since` leaves out
the agent's input box, footer, and spinner or timing line, and its cursor
stops where they start (the agent draws its next output there), so nothing is
sent twice. Rows still on screen may be redrawn. `gap: true` means older
lines are gone.

Durations (`--timeout`, `events --wait`) take a unit: `500ms`, `25s`, `2m`.
A bare number is seconds.
Events: keep the `cursor` from each `bird events` reply; `reset: true` means
birdd restarted (all kept events are returned again).

Errors are `{"error":{"code","message"}}` with exit status 1. Codes: `busy`,
`waiting`, `not_waiting`, `not_found`, `disabled`, `unavailable`,
`invalid_request`, `ambiguous`, `stale_question`, `claimed`, `blocked`.

## Several bots

```
bird notify route add ops --match 'claude-*' --url https://example.invalid/hook [--secret-file PATH]
bird notify route list [--json]          # never shows a url
bird notify route remove ops
bird inbox --unread --bot ops --json     # this bot's own read cursor
bird inbox ack N --bot ops --json
bird claim NAME --bot ops [--ttl 30m] --json
bird claim NAME --release [--bot ops] [--force]
bird config guard.block_esc on|off       # default on
bird config guard.refuse_mid_turn on|off # default on
```

- Routes: an event of a pane whose name matches a route's glob (`*`, `?`)
  goes to that route's url (with its own secret file, or the default one);
  every matching route gets one delivery; a pane no route matches goes to
  `notify.url`, the fallback. Each delivery has `route` and its own
  `event_id`.
- `--bot ID` (or `BIRD_BOT=ID`) names the calling bot. The inbox keeps a
  read cursor per bot (`acks/ID`); the plain `ack` stays the shared one.
- `bird claim NAME --bot ID` leases a pane (default 30 min; claim again to
  renew). While claimed, `prompt`, `answer`, `send`, and `keys` without that
  bot id are refused with `claimed`, so two bots never answer the same
  question. `get` and `state` show `claim`. The person can take it back
  with `--release --force`. Claims live in the daemon (a restart drops them).
- Guards, both on by default: `guard.block_esc` refuses `bird keys Esc`
  and a lone Escape byte in `bird send` (`blocked`; arrow keys still work);
  `guard.refuse_mid_turn` refuses `send` and `keys` to an agent while it is
  working (`busy`; a waiting question can still be navigated). Attach, the
  person at the keyboard, is never affected. Error codes: `claimed`,
  `blocked`.

## Notifications (webhook)

So a remote assistant is woken without polling, birdd can POST to a webhook
when an agent starts waiting for an answer (`waiting`), finishes a turn
(`done`: once per turn, see "Turns"), or exits (`exited`; not when Bird
itself stops it to relaunch it: `daemon restart`, `restart --stop`,
`resume --stop`), and when anyone runs
`bird notify` (`notify`). It is an on/off switch and is **off by default**:
a config with no `notify.enabled` field is off. While off birdd sends
nothing, neither events nor `bird notify` notes, and keeps `notify.url` and
the secret file as they are. `bird notify on` refuses, and says why, unless
the URL is set and the secret file is `ok`. birdd reads the switch at send
time; no restart is needed.

```
bird notify status [--json]       # notify: on|off, url: set|unset|invalid, secret: ok|missing|too_open|...
bird notify on [--json]           # needs a valid url and secret; otherwise refused, stays off
bird notify off [--json]          # url and secret file are kept
bird config notify.url https://example.invalid/webhook/ID    # or: off
bird config notify.secret_file '$HOME/.config/birdd/webhook-secret'   # the default
bird config notify.events waiting,done,exited,notify          # the default
bird config --json                                            # "notify": {..., "secret": "ok"}
bird notify test --json                                       # one test POST now, even while off: {"sent":true,"status":200,"enabled":false}
bird notify "build is green" [--agent NAME] --json            # a note; inside a pane it is named after that pane (refused while off)
bird notify replay --since N --json                           # POST inbox entries above N again (replay: true)
bird inbox --since N --wait 25s --json                        # long-poll the inbox; resume with the same --since
```

Delivery is durable: every POST has an `event_id` (the same on each retry,
so a bot can drop duplicates) and waits in a queue on disk
(`outbox.jsonl` next to the inbox, 0600, no URL or secret in it) until it is
delivered, so a daemon restart sends what was still pending. A `waiting`
event (a question) is never dropped for the rate limits: it goes out over
`notify.max_per_hour` too and keeps retrying (2 s up to every 5 min, for a
day). `done`, `exited`, and notes give up after three retries, as before.
`bird notify status` adds `delivery`:
`{"ok","queued","queued_waiting","oldest_age_s","sent","retried","dropped","last_ok_ms","last_error",...}`
(`ok` is false while something waits for a retry or the last try failed).

`bird notify status` never prints the URL or the secret. `bird status`
shows `notify: on|off` (`"notify": true|false` with `--json`).

Each POST is `Content-Type: application/json` with
`Authorization: Bearer <secret>` and one compact object:
`{"event","name","agent","from","to","question":{"text","options"}|null,"reply_tail","cursor","ts"}`
(`text` too for `notify` and `test`). While the inbox is on, the body also
has `"inbox": N`, the number of the matching inbox entry, so a bot can fetch
it with `bird inbox --since N-1 --json`. `reply_tail` is the last 500
characters of the reply (or the screen's text), `cursor` works with
`bird read --since`, `ts` is Unix milliseconds.

- The secret is read from `notify.secret_file` at send time. The file must be
  a regular file owned by this user with mode 0600; otherwise nothing is sent
  and birdd logs a warning (`bird config` shows `secret: missing`,
  `too_open`, ...). The secret is never logged or printed, and curl gets it on
  stdin, not in its arguments.
- One POST per transition, after the state has lasted `notify.hold_s`
  (2 s): a state that flaps back sooner is not sent. At most one POST per
  agent per `notify.agent_gap_s` (10 s; the newest state waits its turn) and
  `notify.max_per_hour` (30) in all; beyond that `done`, `exited`, and notes
  are dropped and logged, while a `waiting` question is still sent. Network
  errors, 429, and 5xx are retried after 2, 8, and 30 s (a question keeps
  going). Sending never blocks the daemon.
- The URL must be https (plain http only to 127.0.0.1 or localhost).

## Inbox

So nothing is missed between wake-ups, birdd can keep a local inbox: one
numbered entry per event it sees, the same events the webhook sends (an
agent `waiting` with its question and options, `done`, `exited`, and
`bird notify` notes). It is an on/off switch, **off by default**: a config
without `inbox.enabled` is off. Off records nothing and keeps the entries
already there. It is independent of `bird notify on|off`. birdd reads the
switch at each event; no restart is needed (a birdd from before this version
must be restarted once to record at all).

```
bird inbox status [--json]        # inbox: on|off, latest, acked, unread, kept (max)
bird inbox on [--json]
bird inbox off [--json]           # entries are kept
bird inbox --since N [--limit 100] --json    # entries numbered above N, oldest first
bird inbox --unread --json        # entries above the acknowledged number
bird inbox [--limit 20]           # the newest entries, for a person
bird inbox ack N [--json]         # read up to N: {"acked"}
bird inbox clear [<agent>] [--json]          # delete all, or one agent's: {"cleared","latest"}
bird config inbox.max_entries 1000           # keep the newest N (10 to 100000)
```

The read returns `{"latest","acked","enabled","gap","more","entries":[...]}`.
Each entry is
`{"seq","ts","id","name","agent","kind","from","to","text","question","cursor"}`
(`id` is the pane id, null for a note to a name that is no pane):
`seq` rises by one per entry and keeps rising across daemon restarts and
clears, `latest` is the highest number given so far (kept or not), `ts` is
Unix milliseconds, and `text` is the note, the question, or the end of the
reply (at most 500 characters). `gap: true` means entries after `N` are
gone (trimmed or cleared); `more: true` means `--limit` cut the list (page with
`--since` the last `seq`). `ack` never moves backwards and never past
`latest`.

Cleanup:

- `bird remove NAME` removes an agent for good, and deletes its entries
  (matched by pane id, so entries from before a rename go too). The reply
  says how many: `"inbox_deleted": N`. Only run it when the user asked.
- A plain exit, `bird stop`, `resume`, `restart`, and a daemon restart keep
  the entries.
- When birdd starts it deletes entries whose pane id it no longer remembers
  (a pane removed while another birdd ran, for example). Entries without a
  pane id stay.
- `bird inbox clear` deletes every entry; `bird inbox clear NAME` deletes
  one agent's (pane name or id; with birdd running, also the pane's
  entries under an earlier name). Numbers keep rising afterwards, and the
  acknowledged number stays.
- birdd sees a pane being removed, not an agent's own conversation files:
  deleting a conversation outside Bird does not touch the inbox until the
  pane is removed (or `bird inbox clear NAME`).

An event is recorded once its state has lasted `notify.hold_s` (2 s), like
the webhook, but the webhook's event filter and rate limits do not apply to
the inbox. With the inbox on, `bird notify TEXT` is accepted even while
notify is off (it goes to the inbox only; the reply says `"notify": false`).

The files are in `${XDG_DATA_HOME:-$HOME/.local/share}/bird/inbox/` (mode
0700): `entries.jsonl`, `ack`, `seq` (the highest number given), and
`.lock` (writers take it), all mode 0600. `bird inbox` reads them
directly, so it works while birdd is stopped and while the inbox is off.
`bird status` shows `inbox: on|off` (`"inbox": true|false` with `--json`).

## Discover

People have an app for all of this: bare `birdd` in an interactive terminal,
or `bird tui`. It can show up to four agents at once in split panes (`v`
on the Agents tab, or `Ctrl-] s` while attached; change the leader with
`bird config tui.leader C-b`, `C-]` is the default); each pane holds a
writable attach, so `bird attach NAME` to an agent on screen there gets
`attach_busy` (or `--observe`). It needs a terminal, so agents do not run it; use the
commands here. Bare `birdd` without a terminal (one-shot shells, launchd)
is still the daemon; to start the daemon on purpose use `bird daemon start`.

```
bird status
bird socket-path
bird list
bird list --json
```

`bird status` prints `enabled: true` or `enabled: false`, whether `birdd` is running, and the socket path. It does not start the daemon. `daemon: unreachable` (with `pid` and `daemon_note`) means a birdd is running but this process cannot reach its socket (a sandbox, for example, or it is busy): it is not stopped, so do not start or restart it.

`bird list` and `bird get` show lifecycle, activity, source, and confidence. Lifecycle is `starting`, `running`, or `exited`, and follows the process only. A pane is `starting` until its first output or one second after spawn, then `running`. It is `exited` only after the process has been reaped. Activity is `unknown`, `working`, `idle`, `blocked`, or `done`. Source `hook` is high confidence. Source `screen` is medium confidence: without hooks the daemon reads the pane's screen, and an approval or yes/no prompt is `blocked` (waiting for input), an "esc to interrupt" line or a moving screen is `working`, and a still screen is `idle`. The screen never reports `done`. Source `unknown` means there is no evidence yet. `unknown` is a real activity. Listing a pane does not acknowledge a completion.

## Read

```
bird read NAME
bird read NAME --history --lines 200
bird read NAME --json
```

## Attach

```
bird attach NAME
bird attach NAME --observe
bird attach NAME --cols 120 --rows 40
```

`bird attach` shows the pane's live screen, with color, on the terminal it runs in, and forwards every key you type to the pane unchanged. It puts that terminal in raw mode and follows its window size. Start it as an argv list, for example `jobstart({ "bird", "attach", name }, { term = true })`, never through a shell. It needs Bird enabled; a live attach ends within about a second of `bird disable`.

Only one writable attach per pane. A second one fails with `attach_busy`. `--observe` watches the same stream and ignores input; it may resize the pane only while no writer is attached. Closing the attach process, or its terminal, detaches. The pane keeps running. Only `bird stop` ends the process. When the pane exits, attach prints a short note and exits 0.

Agents should prefer `read`, `send`, and `prompt`. Attach is for a person at a terminal.

Protocol: the client sends one JSON line, `{"id":1,"method":"pane.attach","params":{"name":N,"mode":"write"|"observe","cols":C,"rows":R}}`, and gets one JSON reply line. After an ok reply the same connection streams. The daemon sends raw terminal bytes: first a snapshot of the current screen rebuilt with SGR colors, cursor, and replayed modes, then the pane's own PTY output. The client sends frames `[kind u8][len u16 big-endian][payload]`: kind 0 is input bytes, kind 1 is a resize (`cols u16`, `rows u16`), kind 2 detaches. Bird never interprets the input bytes.

## Send

```
bird send NAME -- "text"
bird prompt NAME --wait --until quiet -- "text"
bird keys NAME Enter
bird keys NAME Down Down Space Enter
```

Named keys: `Enter Tab S-Tab Space BSpace Up Down Left Right Home End
PageUp PageDown C-c C-d C-l C-r C-z`, and any single letter or digit
(`1`, `z`, `Y`). An unknown name sends nothing. `Esc` exists but is never
sent unless the user asked for it.

`send` writes the argument as given and does not add a newline. `prompt` writes the text and then Enter. When the program has bracketed paste on, `prompt` wraps the text in paste markers, so an embedded newline or CR is pasted, not submitted. `prompt --wait --until quiet` waits for output after the prompt, then for output to settle. A prompt to an agent pane (claude, codex, grok) is refused while the agent is working (`busy`) or waiting for an answer (`waiting`); other programs are not gated.

## Wait, done, and seen

```
bird wait NAME --until exited --timeout 60s
bird wait NAME --until working --timeout 60s
bird wait NAME --until idle --timeout 60s
bird wait NAME --until blocked --timeout 60s
bird wait NAME --until done --timeout 60s
bird seen NAME --id N
bird seen NAME
bird seen --all
bird stop NAME
bird remove NAME
```

`--until` also accepts `quiet` and `running`. `quiet` means output has settled, or the process has exited. It does not mean the agent is idle. `--until idle` also matches `done`, because a finished turn is idle. Use `--until done` when you need an unacknowledged completion. `--timeout` takes a unit: `500ms`, `60s`, `2m` (a bare number is seconds); the daemon-side waits allow at most 2m. A miss fails with `timeout`, except for `--until idle`, `waiting`, and `settled`: those poll from the CLI, also return when the agent asks a question (`state: waiting`) or exits, and on a miss answer normally with `timed_out: true` (see "For bots").

`done` is a hook report that the main agent went from working or blocked to idle, and that completion has not been acknowledged. Silence, a CPU drop, a hint, or the process exiting does not create `done`. An agent that starts out idle is not `done`. Exit is lifecycle `exited`. A recorded completion stays recorded on its own. A `SessionEnd` hook sets `session_ended: true` but does not change lifecycle; `/clear` ends one session and starts another while the process keeps running, and `wait --until exited` still waits for the process.

`bird seen NAME --id N` acknowledges completion `N`, the `completion_id` you read from `list`, `get`, `wait`, or `prompt --wait`. Prefer it: a newer completion that arrived after you looked stays `done`. `bird seen NAME` without `--id` acknowledges whatever completion is current. `bird seen --all` acknowledges each current completion. A new user prompt clears `done`. A late seen of an older completion does not clear a newer one.

`bird remove` drops an exited pane from `bird list` for good, with its inbox entries; it refuses a live pane unless `--stop` is given. Exited panes stay listed, with their last screen, until removed. Run `bird stop` only when the user asked you to stop that pane. Stopping a pane that already exited sends no signal. Leave panes you were not asked to stop, including someone else's pane.

## Hooks

```
bird hooks status [--json]       # per agent: on/off and health
bird hooks on claude             # or codex, grok: ask the user first
bird hooks off claude            # removes only Bird's entries
bird hook claude
bird hook codex
bird hook grok
bird hooks print claude
bird hooks install claude --dir PATH
bird hooks uninstall claude --dir PATH
```

Hooks are off by default, per agent. `bird hooks on KIND` adds Bird's
entries to the agent's own config, keeping a backup: Claude
`$CLAUDE_CONFIG_DIR/settings.json` (`~/.claude`), Codex
`$CODEX_HOME/hooks.json` (`~/.codex`), Grok `$GROK_HOME/hooks/bird.json`
(`~/.grok`, a file of Bird's own). `bird hooks off KIND` removes only
Bird's entries (from any Bird path) and keeps everything else; Grok's file
is deleted when nothing else is in it. Only run `on` when the user asked:
it edits the agent's settings. With hooks on, turns end `done_by: hook`.
The app's Config tab has one switch per agent (it asks first).
`bird hooks status` health: `off`, `ok` (this daemon heard a hook that
matched a pane), `no_events_yet` (on, nothing heard since birdd started:
start or prompt that agent; Codex may ask once to trust the hook, or need
`features.hooks` on), `partial` (some events missing, as after an update
that subscribes more: `bird hooks on KIND` again), `no_pane_matched`
(heard, but not from a Bird pane), `daemon_stopped`.

Bird's command is subscribed, with no matcher, to every hook event the
agent documents (Claude 34, Codex 14, Grok 15). A prompt, a tool, or a
permission answer means working. A permission prompt, a question tool
(`AskUserQuestion`, `ExitPlanMode`), an MCP elicitation, or a Notification
that needs input (`permission_prompt`, `elicitation_dialog`,
`elicitation_url_dialog`, `agent_needs_input`) means waiting. `Stop`, Grok's
`StopCancelled` (an interrupt, a declined prompt), and Codex's `Interrupt`
end the turn; `StopFailure` (an API error) ends it without a completion.
A subagent's turn end (`agent_id`, `agent_type`, `agentId`, `agentType`,
or Grok's `subagentType`) and Grok's observe-only Stop as a session closes
are not the main agent's. Type-only markers are conservatively suppressed:
a main Claude session launched with `--agent` can also carry `agent_type`,
so its marked turn-end reports are ignored too. The other events are
observed only.

`bird hook` reads one JSON payload from stdin. It keeps the event name, session id, cwd, notification type, and tool name, under whichever keys the agent uses (Grok's `hookEventName`, `sessionId`, `toolName`, `notificationType`; Codex notify's `thread-id`). It exits 0 and prints nothing. It does not start `birdd`. If the socket is down it appends one spool line and still exits 0. Do not put secrets or prompt text in hook payloads. Bird drops those fields and does not log them.

Install and uninstall are opt-in. They require `--dir`, show the change, and write a backup before editing an existing file. Pass a directory you mean to edit.

## Lifecycle

```
bird list --json                 # each pane has a stable "id"
bird reattach NAME               # live: attach; exited: print the frozen screen
bird resume NAME                 # reopen the agent's own conversation, or restart clean
                                 # (session id from hooks, or read from the agent's own records)
bird restart NAME                # run the original argv in the original cwd
bird resume NAME --stop --model M   # (and restart) a new model, kept for later launches
bird remove NAME
bird daemon restart              # restart birdd; live panes come back, resumed where possible
```

Every launch says how it started: `launch` in `get`, `list`, and the
`restart`/`resume`/`new` replies is `{"mode","why","session_id"}` with
mode `fresh` (a new pane), `restarted` (the launch argv again: a new
conversation), `resumed` (the agent's own conversation, `session_id`), or
`clean` (a resume that had to start fresh; `why` says why, for example no
session id known). `bird daemon restart` lists each pane the same way.

Commands take the pane id or the name. `bird stop` keeps the pane and its last screen; it stays listed until `bird remove`. `resume` and `restart` refuse a live pane unless `--stop`. Run `stop`, `resume --stop`, `restart --stop`, `remove`, and `daemon restart` only when the user asked: each one ends a running agent. `bird status` says when the birdd on disk is newer than the running daemon; tell the user, do not restart it yourself.

## Start

```
bird run NAME -- /bin/sh
bird run --name NAME -- /bin/sh
bird run --name NAME --cwd /tmp -- /usr/bin/env
```

Pass an argv list after `--`. Keep untrusted names out of `sh -c`. Give the name once, either positionally or with `--name`. Names match `[A-Za-z0-9._-]`, are 1 to 64 characters, and do not start with `-`.

## Harnesses (which agents `bird new` and the Neovim menu offer)

A harness is a named way to start an agent. `bird new HARNESS` starts one in
a new pane, and the Neovim float's new-agent menu (`n`) lists the enabled
ones (`bird harness list --enabled --json`). The default list is `grok`,
`claude`, `codex`, all enabled. The list lives in `harnesses.json` next to
`config.json` (directory 0700, file 0600); a missing file means the
defaults, and a file that is not owner-only (0600) is refused, because its
commands get run.

```
bird harness list [--enabled] --json
bird harness add NAME --command CMD [--label L] [--shell SH] [--env K=V]... [--waiting TEXT]... [--permission TEXT]... [--disabled] [--args ARG...] --json
bird harness edit NAME [--command CMD] [--label L] [--shell SH|none] [--env K=V]... [--clear-env] [--waiting TEXT]... [--permission TEXT]... [--clear-hints] [--args ARG...] --json
bird harness remove NAME --json
bird harness enable NAME --json
bird harness disable NAME --json
bird new NAME [--name PANE] [--cwd PATH] [--model M] --json [-- ARGS...]
```

`--model M` (passed to the agent as `--model M`) and the arguments after
`--` apply to that launch only; restart and resume keep them, and the pane
still counts as started from the harness. `bird list`, `get`, `state`,
and `agents` report `model` (seen on the agent's footer, else requested),
`model_requested`, `model_seen`, `context_left` (percent of the context
window left, from the footer: Codex `80% left`, Claude `Context left until
auto-compact`), and `telemetry_ms` (when last seen); null when unknown.

Examples:

```
bird harness add cursor --command agent --shell bash --label Cursor   # Cursor CLI defined as a function or alias in ~/.bashrc
bird harness add pi --command pi --label Pi                           # pi on PATH
bird harness disable codex                                            # hide it from the menu; bird new codex is refused
bird harness enable codex
bird new cursor --cwd "$HOME/src/project" --json
```

- `--command` is a program name on PATH or a path. `--args` takes every
  word after it, so put it last (`-- ARG...` works too). On `edit`, a field
  you give replaces the old value; fields you leave out stay. An empty
  `--args` clears the arguments.
- `--shell SH` runs the command through an interactive login shell, so a
  shell function or alias from the user's rc files works. `SH` is `bash`,
  `zsh`, `sh`, `ksh`, `dash`, an absolute path to one of them, or `login`
  (the user's `$SHELL`). Bird runs the argv
  `SH -lic 'CMD "$@"' CMD ARG...`: the script is fixed text plus the
  command word, which must be one plain word (`[A-Za-z0-9._+-]`), and every
  argument is a positional parameter, never pasted into the script, so
  nothing in an argument is run as shell code. `bash -lic` reads
  `~/.bash_profile`; when the command is still not defined after that, bash
  sources `~/.bashrc` once before running it. `--shell none` turns it off.
- `--env K=V` sets environment for the agent (it runs as `env K=V ... CMD`).
  The default `claude` harness uses this for its classic renderer.
- `--waiting TEXT` and `--permission TEXT` are screen hints: when that text
  (case-insensitive) shows near the bottom of a pane started from this
  harness, the pane is `waiting` (activity `blocked`): a question or a
  permission prompt needs an answer. They add to the built-in markers.
  Hints follow the harness while the pane's launch argv still matches it.
- A disabled harness is hidden from the menu (`--enabled`) and `bird new`
  refuses it with `harness_disabled`. Agents already running from it keep
  running. `bird run` with an explicit argv is not affected.
- `list --json` returns
  `[{"name","label","command","args","env","enabled","shell","waiting","permission","argv","available"}]`;
  `argv` is what `bird new` would run, `available` says whether the program
  (or, for `--shell`, the shell) is found on PATH. A pane started from a
  harness shows `"harness": NAME` in `bird get --json` and `bird list --json`.
- Errors: `invalid_name` (bad harness name), `name_taken` (`add` of an
  existing name: use `edit`), `not_found`, `invalid_request` (a field
  failed its check: the message says which), `unavailable`
  (`harnesses.json` is not owner-only, `chmod 600` it), `harness_disabled`.

### Adding a harness yourself (for agents)

1. `bird harness list --json`. If the name exists, use `edit`, not `add`.
2. Find how the user starts the agent. On PATH (`command -v CMD` prints a
   path): no `--shell`. Defined only in an rc file (`type CMD` in the
   user's shell says function or alias, or `command -v` finds nothing):
   add `--shell bash` (or `zsh`, or `login`).
3. `bird harness add NAME --command CMD --label "Label" [--shell SH] [--args ...] --json`.
   Keep the command one plain word with `--shell`; put flags in `--args`.
4. Check: `bird harness list --enabled --json` shows it with
   `"available": true` and the `argv` you expect.
5. Optional live check (ask first: it starts an agent):
   `bird new NAME --name NAME-check --json`, `bird read NAME-check`, then
   `bird stop NAME-check` and `bird remove NAME-check`.
6. Do not disable or remove harnesses the user did not ask about.

## Names

```
bird rename OLD NEW
bird rename --json OLD NEW
```

`bird rename` renames a live or remembered pane in one step. The new name shows at once in `list`, `get`, `wait`, `seen`, hook results, and the log, and it is saved with the remembered marks. An illegal name fails with `invalid_name`. A name already used by a live or remembered pane fails with `name_taken`. A missing pane fails with `not_found`. Renaming does not touch the process. Rename only panes the user asked you to rename.

### Keep your name current

Inside a Bird pane, name your own pane after what you are doing, so the
person's agent list reads like a status board (`claude-fix-login`, not
`claude-birdd-3`):

```
bird rename --self claude-fix-login --json
```

- Do it when you start a task, and again only when the task changes: at
  most once per task.
- Use `<harness>-<task>` in a few words: `claude-fix-login`,
  `codex-tui-tests`. Names are `[A-Za-z0-9._-]`, 1 to 64 characters, not
  starting with `-`.
- `--self` renames only the pane you run in. birdd checks that from your
  process ancestry, and from `BIRD_PANE` (your pane's stable id, set in
  every pane). Outside a pane it fails with `not_in_pane`. No question is
  needed for `--self`.
- Never rename another pane unless the user asked.
- A name already in use fails with `name_taken`: pick another.

## Sounds and notifications

```
bird config
bird config sounds on
bird config notifications on
bird config sounds off
bird config notifications off
bird config show_last_screen off   # previews of exited agents skip the last screen
```

Sounds and notifications are off until you turn them on, even after `bird enable`. When a live pane becomes `done` or `blocked`, Bird can play a system sound with `/usr/bin/afplay` (`Glass` for done, `Sosumi` for blocked) and show a notification with `/usr/bin/osascript`. The notification says only the pane name and the state, for example `agent: done`. It never includes prompt text, screen text, or hook payloads. Both run as argv lists, not through a shell, and Bird does not wait for them. `working`, `idle`, and `unknown` never alert.

The flags live in the same `config.json` as `enabled`, and `bird enable` and `bird disable` keep them:

```
{ "enabled": true, "sounds": false, "notifications": false,
  "sound_events": { "done": true, "blocked": true },
  "notification_events": { "done": true, "blocked": true } }
```

`sounds` and `notifications` default to false. Each per-event key defaults to true once its master flag is on; set one to `false` to silence that event. Do not turn alerts on unless the user asked for them.

`bird run`, `bird send`, `bird prompt`, `bird keys`, `bird attach`, `bird resume`, `bird restart`, `bird daemon start`, and `bird daemon restart` fail with `disabled` while the flag is off. The daemon enforces this too, so a direct socket client cannot bypass it. `bird list`, `bird read`, `bird wait`, `bird seen`, `bird stop`, and `bird remove` can still reach a daemon that is already running, so live panes can be inspected and wound down. `bird disable` does not kill those panes.
## After a restart

`birdd` keeps the screen in memory. When the daemon exits, the PTY closes. The process and the screen are gone. A small state file remembers pane names, completion marks, and the last hook session id and cwd. It does not remember the screen or a live process. After `bird daemon start`, those names show as lifecycle `exited` with pid 0. Bird does not resurrect the process. A later process can pick up a remembered name's marks only after its pid and start time match. A fresh `bird run NAME` reusing a remembered name starts clean: not `done`, no inherited session id.

## Safety

- Never send Escape (`bird keys NAME Esc`) unless the user clearly asked for that key.
- Do not put secrets, tokens, or prompt text into log-facing arguments, and do not ask Bird to log screen dumps. Bird does not log send or prompt payloads.
- Do not add a git remote, push, or edit the Neovim config unless the user asked.

## Versioning

- Every pull request that will be merged bumps the minor version by one (1.1.0 → 1.2.0 → 1.3.0 and so on). The `[package]` version in `Cargo.toml` is the single source of truth. Update the `bird` package version in `Cargo.lock` to match, by text edit if Cargo is unavailable.
- In the same PR, add an entry at the top of `CHANGELOG.md` headed `## X.Y (YYYY-MM-DD)` with one or two plain-language sentences about what changed.
- After each merge, tag the merge commit on `main` as `vX.Y.0` and publish a GitHub Release titled `X.Y` using that changelog entry as the release notes. The owner has approved tagging and publishing every merge, so do both without asking.
- Use three parts in `Cargo.toml` and tags (`1.1.0`, `v1.1.0`). Text for people may say `1.1`.
- Never include names, usernames or personal paths in shipped files, the changelog or release notes.
