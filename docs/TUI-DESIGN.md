# birdd, the terminal app — design

Status: approved; building. Decisions taken: the app opens by typing bare
`birdd` in a terminal (section 1a); mouse off by default; `Ctrl-]` is the
attach leader. Mockups: `docs/tui-mockup-agents.svg`,
`docs/tui-mockup-commands.svg`, `docs/tui-mockup-config.svg`.

Typing `birdd` in a terminal opens a full-screen app for a person: see every agent and its
state at a glance, watch one live, type into it, start and wind down agents,
run any `bird` command with a form, read the inbox, and switch every setting
on or off. It is to Bird what herdr is to herdr's server, with calmer drawing
and no surprises in the keymap.

Agents keep using the CLI (`AGENTS.md`). The TUI adds no daemon feature an
agent could not reach through `bird`; it is a client of the same socket and
the same command table.

## 1. Decisions at a glance

| Question | Decision |
|---|---|
| Binary | No new binary. Bare `birdd` in an interactive terminal opens the app; every way the daemon is started today still starts the daemon (section 1a). `bird tui` (alias `ui`) is also in the command table, so `bird help --json` lists it; it opens the same app. INSTALL.md is unchanged. Code lives in `src/tui/`, in the library both binaries link. |
| Crates | None added. `std`, `libc` (raw mode, `poll`, `ioctl`, signals), `serde_json` (socket and CLI output). See section 9 for the honest assessment. |
| Reads | Straight from the socket: `pane.list`, `pane.get`, `events.list` (long poll), `pane.attach` (observe for the preview), `pane.pending`, `config.get`; inbox files read the way `bird inbox` reads them. |
| Changes | Every change runs the `bird` binary itself (`current_exe()`, argv list, never a shell, `--json`). The footer shows the exact command first. One code path for behaviour, validation, and `ask_first`. |
| Attach | Ctrl-] is the leader. Ctrl-] d detaches. Ctrl-] Ctrl-] sends a real Ctrl-]. Escape is never sent by the TUI; keys the person types while attached go through unchanged, Tab and Shift-Tab included. |
| Look | The Neovim config's `grok` colorscheme: `#171717` surface, teal `#73daca` focus ring, the same state colors as the Neovim Bird float. |
| Motion | None by default. No spinners, no pulsing. Redraw only on change, diffed, inside synchronized output. |

## 1a. Opening the app with bare `birdd`

Today `birdd` has one job: start the daemon (lock the runtime directory,
double-fork, bind the socket). Every launcher in the tree starts it the same
way, with no arguments and with stdin and stdout on `/dev/null`:

| Launcher | How it starts birdd |
|---|---|
| `bird daemon start`, any `bird` command that needs the daemon | `client::ensure_daemon` → `runtime::spawn_sibling`: stdin and stdout `/dev/null`, stderr a pipe |
| `bird daemon restart` (CLI and the Neovim `U` key) | old daemon exits, then the same `ensure_daemon` path |
| launchd login item (INSTALL.md step 8) | runs `bird daemon start`, so the same path |
| tests (`tests/m1.rs`) | `Command::output()`: stdin `/dev/null`, stdout and stderr pipes |

So the rule that keeps all of them working is:

**birdd opens the app only when it has no arguments, stdin and stdout are
both terminals, and it is the terminal's foreground process group.
Anything else is the daemon, exactly as now.**

- `isatty(0)` and `isatty(1)`, plus `tcgetpgrp(0) == getpgrp()`, checked in
  `src/bin/birdd.rs` before `daemon::run()` is called. Nothing in the daemon
  path changes, so its startup, lock, double fork, and error file stay
  byte-for-byte the same.
- `birdd &` from an interactive shell is not in the foreground, so it still
  starts the daemon instead of stopping on `SIGTTIN`. `birdd > log`,
  `birdd < /dev/null`, `nohup birdd`, and launchd jobs are not terminals on
  both ends, so they start the daemon.
- `birdd --daemon` always starts the daemon, terminal or not (for a person
  who wants the old behaviour by hand). `birdd --tui` always tries the app
  and fails with a clear message when there is no terminal. `birdd --help`
  prints both. Today birdd ignores its arguments; after this change any
  other argument is refused with a usage message instead of silently
  starting the daemon. No launcher passes arguments, so none is affected.
- The app is a client, never the daemon: when Bird is enabled and the
  socket is not live, it starts the daemon through the same
  `ensure_daemon` path as `bird` (so typing `birdd` still leaves a running
  daemon behind, as it did before), then connects. Quitting the app never
  stops the daemon or any agent.
- Bird disabled: plain daemon start fails with `disabled`, as now. The app
  opens on the Config tab with the "Bird is off" banner and does not start
  the daemon until Bird is enabled there.
- Inside a Bird pane (`BIRD_SOCKET` set) the app talks to that pane's
  daemon, like `bird` does.
- A new birdd started by an older `bird` (or the reverse) still works: the
  old launcher passes no arguments and redirects stdio, which this rule
  sends to the daemon.
- Integration tests (section 10) cover each launcher row above against a
  build with the app, plus `birdd &`, `birdd --daemon` in a pty, and bare
  `birdd` in a pty opening the app.

## 2. Layout and tabs

No header row and no footer row: the view's boxes fill the screen, as in
the split view. `birdd` and the daemon's shape lead the top border of the
left box (`╭─ birdd ● ─ AGENTS ───╮`; the box's own title follows); below a
banner (Config's "Bird is off") they sit on the box's top border under it.
The hints (or a toast) end the bottom border of the right box (the preview
on Agents): `── Tab birdd menu  ? keys  q quit ─╯`; a long one runs left
along the bottom row. The main view is **Agents**. No tabs, no waiting
count by `birdd` (the waiting box at the bottom of the agent list says who
waits).

- `Tab` / `Shift-Tab` move the focus between `birdd` and the agent list
  (from the preview too; `→` still focuses the preview).
- While it has the focus, `birdd` is a tight teal block (the five letters,
  dark bold on teal; reverse video without colour); otherwise it is plain
  teal bold. Nothing else in the border is filled.
- `Enter` on `birdd` drops a rounded teal menu right under it, over the view:
  **Commands** (`c`), **Config** (`g`), **Inbox** (`i`, only while the inbox
  is on, with its amber `◆N` unread badge). `↑` `↓` choose, `Enter` opens,
  `Esc` closes (birdd keeps the focus); `c` `g` `i` jump only while the menu
  is open. A click on `birdd` opens the menu; a click on a row opens it.
- `Esc` on Commands, Config, or Inbox goes back to Agents. The first `Esc`
  still closes a search field or a form.

Focus has three cues at once, so it reads without color too:

- **Focused birdd**: the teal block on `birdd` (above); the agent list's
  border turns grey meanwhile.
- **Focused pane** (inside a tab): its border is teal and its title (plain
  text in the border, as the split view's panes) is bold; unfocused borders
  are `#525252` grey with a grey title. No filled title blocks, in dialogs
  either.
- **Focused item** (list row): the full-row selection background `#383838`
  and bold text, with no half-block bar (ASCII mode adds `>`). The selected
  row of an *unfocused* pane keeps a faint `#222222` background, so you can
  tell where the selection is and that keys will not go there.

### Agents tab

```
╭─ birdd ● ─ AGENTS ────────────────╮╭─ ◆ codex-fix-login ──────────────────────────────────╮
│ ◆ codex-fix-login    waiting  2m  ││ ● Reading src/cli/commands.rs                        │
│ ● claude-tui-design  working 14m  ││   ⎿  Read 1210 lines                                 │
│ ✓ grok-notes         done     •   ││                                                      │
│ ○ claude-review      idle         ││ ● Writing docs/TUI-DESIGN.md                         │
│ ○ shell              idle         ││                                                      │
│ ✕ codex-old          exited 0     ││ ╭────────────────────────────────────────────────╮  │
│                                   ││ │ >                                              │  │
│                                   ││ ╰────────────────────────────────────────────────╯  │
│                                   ││   esc to interrupt                                   │
├───────────────────────────────────┤│                                                      │
│ codex · ~/src/app                 ││                                                      │
│ Do you want to proceed?           ││                                                      │
│ cargo test                        ││                                                      │
│ 1 Yes                             ││                                                      │
│ 2 Yes, and don't ask again for c… ││                                                      │
│ 3 No                              ││                                                      │
╰───────────────────────────────────╯╰──────────────────── Tab birdd menu  ? keys  q quit ─╯
```

- The list is the left pane, the live preview the right. `←`/`→` (or `h`/`l`)
  move focus between them. The preview follows the list selection after a
  150 ms pause, so scrolling the list does not reconnect for every row.
- Order is priority, like herdr's `agent_panel_sort = "priority"`: waiting,
  done-unseen, working, idle, starting, exited; by name inside each group.
  `S` toggles to plain name order.
- Each row: state glyph, name, state word, age in that state (whole minutes,
  updated once a minute). `•` after `done` means not yet seen. A background
  shell note (`background: true`) shows as a dim `bg` after the state word.
- Each row's state word can go: `bird config tui.labels shapes` (Config:
  *Agents › state labels as words*) leaves only the coloured shape before
  the name (`◆ ● ○ ✓ ✕`); `words` is the default.
- The box under the list shows the selected agent's harness, cwd, and, while
  waiting, the question from `pane.pending`: the real question line (the
  one ending in `?`, else the last), the command dimmed under it, then each
  option on its own row (cut with `…`), up to 6 (`… +N more` after). The box
  grows to fit (the list keeps at least 5 rows). When other agents wait, a
  line says `◆ N more: names` (`◆ N waiting: names` when the selected one
  does not wait) and `w` jumps to the next.
- The preview's title is the state's shape and the name; its border is
  amber while the agent waits, teal when focused, grey otherwise.
- The preview is the agent's real screen with its colors (an observe attach,
  rendered by the TUI, see section 6). It does not resize the agent: when the
  agent is wider or taller than the preview, the preview keeps the left
  columns and the bottom rows (where agents draw their input box) and shows a
  dim `⋯` on the clipped edge. Exited agents show the last screen when
  `show_last_screen` is on, otherwise "exited 0 · r resume · R restart".
- An empty list says so and offers `n new agent`.

### New agent (dialog over the Agents tab)

```
          ╭─ NEW AGENT ───────────────────────────────────────╮
          │ Harness   ▌claude      Claude Code                │
          │            codex       Codex                      │
          │            grok        Grok                       │
          │            cursor      Cursor  (not on PATH)      │
          │                                                   │
          │ Name      [claude-birdd                       ]   │
          │ Folder    [~/src/birdd                        ]   │
          │                                                   │
          │ runs: bird new claude --name claude-birdd         │
          │       --cwd ~/src/birdd                           │
          │                          [ Start ]   [ Cancel ]   │
          ╰───────────────────────────────────────────────────╯
```

The harness list is `bird harness list --enabled --json`; a harness with
`"available": false` is listed dim and cannot be picked. The name defaults to
what `bird new` would pick and updates as you change harness or folder until
you type in it.

### Commands tab

```
   Agents 6 ◆1   Inbox 3  ▸ Commands   Config                                     ●
╭─ COMMANDS  /re▏ ────────────╮╭─ rename ──────────────────────────────────────────────╮
│ read                        ││ bird rename <old> <new>                               │
│▌rename                      ││ bird rename --self <new>                              │
│ reattach                    ││                                                       │
│ remove              ask     ││ Rename a live or remembered pane in one step.         │
│ restart             ask     ││                                                       │
│ resume              ask     ││ Arguments                                             │
│ reply                       ││   <old>      current name                             │
│                             ││   <new>      new name                                 │
│                             ││   --self     the pane this command runs in            │
│                             ││ Output   {"name","old_name","id"}                     │
│                             ││ Example  bird rename claude-a claude-tui-design       │
│                             ││                                                       │
│                             ││                                    [ Run… ]  Enter    │
╰─────────────────────────────╯╰───────────────────────────────────────────────────────╯
 / search  Enter run…  y copy example  Esc agents                              q quit
```

- The list is the command table itself, read in-process from the same
  `COMMANDS` static that `bird help --json` prints (one exporter function,
  used by both). It cannot drift from the CLI.
- `/` filters by name, alias, and purpose words (case-insensitive substring;
  the match is drawn in cyan, like the Neovim completion match). `ask` marks
  `ask_first` commands.
- **Run…** opens a form built from the command's `usage` lines. Each usage
  line is one variant (a choice at the top when there is more than one, for
  example `inbox on|off|status` versus `inbox --since N`). A small grammar
  turns tokens into fields: `<x>` or `NAME` is a required text field,
  `[--flag]` a toggle, `[--flag VALUE]` an optional text field, `a|b|c` a
  choice. Fields that take a pane name offer the agent list; `<harness>`
  offers the harness list. An "extra arguments" field takes anything the
  grammar did not cover, split on spaces with simple quotes, and is shown
  as argv words before running.
- The form always shows the argv it will run. Enter on **Run** executes it;
  `ask_first` commands then need a second, explicit confirm (default
  button: Cancel). Output appears in the detail pane, pretty-printed JSON
  with `J` to switch to the human text; exit status and duration on top.
- Not runnable from the form (shown with the reason): `attach` and live
  `reattach` (use Enter on the Agents tab), `hook` (reads stdin), `tui`
  itself. Long waits (`events --wait`, `wait`, `prompt --wait`) run in the
  background with an elapsed counter updated once a second; `Ctrl-C` in the
  result pane kills that child.

### Inbox tab

Shown only while `bird inbox status` says on (turn it on from Config).

```
   Agents 6 ◆1  ▸ Inbox 3   Commands   Config                                     ●
╭─ INBOX  3 unread · 41 kept ───────────────────────────────────────────────────────────╮
│▌◆ 412  14:02  codex-fix-login   waiting  Do you want to proceed? 1 Yes 2 Always 3 No  │
│ ✓ 411  13:58  grok-notes        done     Added the summary to notes/2026-11-30.md     │
│ ✉ 410  13:40  claude-review     notify   build is green                               │
│   409  13:12  claude-tui-design done     Committed docs/TUI-DESIGN.md                 │
│   408  12:55  codex-old         exited   exit 0                                       │
╰───────────────────────────────────────────────────────────────────────────────────────╯
 Enter go to agent  a answer  k ack to here  K ack all  c clear…  Esc agents   q quit
```

Unread rows are bold; read rows plain. Enter jumps to the agent on the
Agents tab. `a` on a `waiting` entry first checks `bird state NAME` is still
waiting, then offers the options; otherwise it says the question is gone.
`k` runs `bird inbox ack N` for the selected row. `c` asks, then runs
`bird inbox clear` (or `clear NAME` with the row's agent, chosen in the
dialog).

### Config tab

```
   Agents 6 ◆1   Inbox 3   Commands  ▸ Config                                     ●
╭─ SETTINGS ──────────────────────────────────╮╭─ notify ─────────────────────────────╮
│ Bird                                        ││ Webhook on state changes.            │
│   Bird enabled                    [■ on ]   ││                                      │
│   Show last screen of exited      [■ on ]   ││ url       set                        │
│ Alerts                                      ││ secret    ok                         │
│   Sounds                          [ off□]   ││ events    waiting,done,exited,notify │
│     on done                       [■ on ]   ││ hold      2 s                        │
│     on waiting                    [■ on ]   ││ gap       10 s                       │
│   Notifications                   [ off□]   ││ per hour  30                         │
│ Bot channels                                ││                                      │
│▌  Notify (webhook)                [ off□]   ││ Space toggles. Enter edits a field.  │
│   Inbox                           [■ on ]   ││ runs: bird notify on                 │
│ Harnesses                                   ││                                      │
│   claude   Claude Code            [■ on ]   ││ `on` is refused until url is set and │
│   codex    Codex                  [■ on ]   ││ the secret file is ok (bird notify   │
│   grok     Grok                   [■ on ]   ││ status says why).                    │
│ TUI                                         ││                                      │
│   Mouse                           [ off□]   ││                                      │
│   ASCII glyphs                    [ off□]   ││                                      │
╰─────────────────────────────────────────────╯╰──────────────────────────────────────╯
 Space toggle  Enter edit  Esc agents                                         q quit
```

- Every row is either a toggle or a value. A toggle is drawn as a fixed-width
  switch: `[■ on ]` in green, `[ off□]` in dim grey; the word is always
  there, so the state never depends on color alone. Sub-toggles of an off
  master (sounds on done) are drawn dim and say "(sounds off)".
- Space flips the focused toggle, Enter edits a value field in place, and
  the right pane explains the row and shows the exact command it runs.
- Rows and the commands they run:

| Row | Command |
|---|---|
| Bird enabled | `bird enable` / `bird disable` (ask first) |
| Show last screen of exited | `bird config show_last_screen on\|off` |
| Sounds, Notifications | `bird config sounds\|notifications on\|off` |
| on done / on waiting (sounds, notifications) | `bird config sound_events.done on\|off` and friends (new CLI keys, phase 5) |
| Notify (webhook) | `bird notify on\|off` |
| notify url / secret file / events / hold / gap / per hour | `bird config notify.KEY VALUE` (the URL is never shown, only `set`/`unset`) |
| Inbox | `bird inbox on\|off` |
| inbox max entries | `bird config inbox.max_entries N` |
| each harness | `bird harness enable\|disable NAME` |
| Mouse, ASCII glyphs, Motion, Attach style, Leader | `bird config tui.mouse on\|off` and friends (new keys, phase 5) |

- Adding, editing, or removing a harness stays a Commands-tab action
  (`harness add/edit/remove` forms); Config only flips what exists.
- While Bird is disabled the TUI opens on Config with a one-line banner
  ("Bird is off: Agents and Commands are read-only") and the Bird enabled row
  focused. Enabling asks first.
- After any change the tab re-reads `bird config --json`; the row shows what
  the daemon reports, not what was clicked.

## 3. Keymap

Principle: outside an attach, the TUI owns the keyboard. Inside an attach,
the agent owns it, with exactly one exception, the leader.

### Everywhere (not attached)

| Key | Action |
|---|---|
| `Tab` / `Shift-Tab` | focus `birdd` in the header, and back |
| `Enter` on `birdd` | its menu: Commands, Config, Inbox (`c` `g` `i` while it is open) |
| `Esc` on Commands, Config, Inbox | back to Agents (after closing a search or form) |
| `←` `→` or `h` `l` | focus the pane left / right inside the tab |
| `↑` `↓` or `k` `j` | move selection |
| `PgUp` `PgDn`, `g` `G` | page, first, last |
| `/` | search the focused list |
| `Enter` | the primary action of the focused item |
| `?` | key help overlay for the current tab |
| `q` | quit (nothing is stopped; agents keep running) |
| `Ctrl-C` | cancel the open dialog or search; with none open, quit |
| `Esc` | close the open dialog, search, or overlay (TUI only, never forwarded) |
| `Ctrl-L` | full redraw |
| `Ctrl-Z` | suspend to the shell, `fg` to come back |

In text fields: normal editing keys (`←` `→` `Home` `End` `Ctrl-A`
`Ctrl-E` `Ctrl-U` `Ctrl-W` `BSpace` `Del`), Enter submits, Tab moves to the
next field (inside a dialog, Tab moves between fields, not tabs).

### Agents tab

| Key | Action | Command |
|---|---|---|
| `Enter` | attach and type into the agent | `pane.attach` write |
| `o` | observe full screen (no input) | `pane.attach` observe |
| `p` | one-line prompt without attaching | `bird prompt NAME -- TEXT` (refused while busy or waiting: shown as is) |
| `a` | answer the open question (option list) | `bird answer NAME N` |
| `m` | mark done as seen | `bird seen NAME --id N` |
| `n` | new agent | `bird new HARNESS --name N --cwd D` |
| `e` | rename | `bird rename OLD NEW` |
| `s` | stop (asks) | `bird stop NAME` |
| `r` | resume (asks; live panes get `--stop` only after a second confirm) | `bird resume NAME` |
| `R` | restart (asks, same rule) | `bird restart NAME` |
| `x` | remove (asks; says how many inbox entries go with it) | `bird remove NAME` |
| `S` | toggle priority / name order | |
| `w` | select the next waiting agent (wrapping; none: a note) | |
| `v` | split view on this agent (its saved layout when it holds it) | `pane.attach` write, one per pane |

Destructive keys are lowercase-but-confirmed: every stop, resume, restart,
and remove opens a dialog that names the agent and shows the command, with
Cancel focused. There is no "don't ask again".

### Attached

| Key | Action |
|---|---|
| any key | sent to the agent unchanged, including `Tab`, `Shift-Tab`, `Ctrl-C`, `Ctrl-O`, `Ctrl-T`, `Ctrl-W`, `Ctrl-B`, `Ctrl-\` |
| `Ctrl-]` then `d` (or `q`) | detach, back to the Agents tab |
| `Ctrl-]` then `Ctrl-]` | send one real `Ctrl-]` |
| `Ctrl-]` then `n` / `p` | detach and attach to the next / previous agent in list order |
| `Ctrl-]` then `?` | show this table in the top bar for 4 s |
| `Ctrl-]` then `s` | open the split view on this agent, with its pane menu |
| `Ctrl-]` then anything else | nothing is sent; the top bar says "Ctrl-] d detaches" |

### Split view

Up to four agents on screen at once (mockups: `docs/tui-mockup-splits-*.svg`).
No header and no footer: every row goes to the panes. `birdd` and the
daemon status lead the top border of the top-left pane
(`╭─ birdd ● ─ ● name ───╮`; `╭─ birdd ● zoom ─ ...` while zoomed); the status line sits at the right end of the
bottom border of the pane that owns the bottom-right corner
(`──── Ctrl-] ? keys ─╯`), whatever
the layout (1 to 4 panes, or zoomed). Each pane has a
rounded border on all four corners (`#525252`, teal when focused), like a
Neovim float with `border = "rounded"`, and its title in the top border:
`╭─ ● name ───╮`: a shape per state, in the state's colour, so it reads
without colour too (`●` working blue, `◆` waiting amber, `○` idle
grey-blue, `✓` done green, `✕` exited plum; ASCII `* ! o + x`), and the
agent name, bold when focused (`observe` when another client holds the
writable attach; a long name is cut with `…` so `observe` always fits).
A waiting pane's border is amber, even when focused (focus then shows as
the bold name).
No harness, model, or state word: the model can change mid-session. No
filled title bar and no half blocks (macOS Terminal.app draws those from
the font, with a notch). Panes sit next to each other with no blank cells:
the borders of neighbours are in adjacent columns or rows. The status
line shows only `Ctrl-] ? keys`; the key list has every binding. It never
names a waiting pane: the amber borders show which panes wait (a hint on
one pane naming another, and only one of several, misled), and `Ctrl-] a`
jumps to the next one. The first time
the split view opens (once per install: `tui-split-hint` next to the
layout), the status line lists every split key for 8 s or until a key is
pressed; right after `Ctrl-]` it shows the leader's keys in amber; a note
(`no pane is waiting`, errors) shows there for 4 s. These may run left
along the bottom row past the corner pane so they read whole. The
daemon status after `birdd` is a shape too: `●` running
(green), `✕` stopped (red), `↑` a newer birdd on disk (amber), `○`
connecting (dim). The Model
field in the new-pane form is optional: empty starts the agent on its own
default (no `--model`). Typing goes to the focused pane.

| Key | Action |
|---|---|
| any key | sent to the focused agent unchanged |
| `Ctrl-]` then `s`, or a right-click (`tui.mouse` on) | the pane menu: Split right, Split down, Swap agent, Close pane (change model is `Ctrl-]` then `m`); at 4 panes both splits are greyed with `4 max` |
| `Ctrl-]` then an arrow | focus the pane in that direction |
| `Ctrl-]` then `z` | zoom the focused pane to the whole area / back |
| `Ctrl-]` then `x` | close the pane; the agent keeps running (the last pane goes back to the app) |
| `Ctrl-]` then `a` | focus the next waiting pane (wrapping; nothing waits: a note, the focus stays) |
| `Ctrl-]` then `w` | swap another agent into this pane (the picker) |
| `Ctrl-]` then `m` | change model: pick or type one, then confirm; runs `bird resume NAME --stop --model M` |
| `Ctrl-]` then `n` / `p` | focus the next / previous pane |
| `Ctrl-]` then `d` (or `q`) | back to the app; the layout is kept |
| `Ctrl-]` then `Ctrl-]` | send one real `Ctrl-]` |
| `Ctrl-]` then `?` | the split keys |
| click / drag a divider | focus a pane / resize the two sides (`tui.mouse` on) |

The new-pane picker (Split right / down, Swap) lists the agents not on
screen, then a form for a new one: Tool (the enabled harnesses), Model
(passed as `--model`), Folder (the focused agent's, to start), Name (empty:
`<tool>-<folder>`, then `-2`, `-3`, as `bird new`). Change model shows the
current model, the known ones for that harness, and a free-text one; the
second step warns that the agent restarts (and loses an open question)
and resumes its conversation only when a session id is known.

Each pane holds its own attach, write mode (observe when someone else is
attached for writing), sized to the pane's area under its title bar: every
agent fills its pane, and follows splits, closes, zoom, and window resizes.
birdd holds an agent's state through the redraw a resize causes, so a split
never reads as `working` or `done`.

The layout (the split tree, ratios, focus, zoom) is saved to
`tui-layout.json` next to `config.json` (0600) on every change. `Ctrl-] d`
keeps it closed; quitting the app while the split view is open (or a
SIGTERM) keeps it open, and the next start opens it again. Agents removed
meanwhile drop out of it.

The top bar shows `LEADER` while a leader is pending. There is no timeout:
the next key always completes it. A paste never triggers the leader (pasted
bytes arrive inside bracketed-paste markers and go through whole).

Why `Ctrl-]`:

- herdr's prefix is `Ctrl-B`; tmux uses `Ctrl-B`, screen `Ctrl-A`. Both pass
  through, so herdr or tmux inside a pane still work.
- Claude Code, Codex, and Grok bind `Esc`, `Ctrl-C`, `Ctrl-O`, `Ctrl-T`,
  `Ctrl-G`, `Ctrl-R`, `Shift-Tab`; none binds `Ctrl-]`.
- Neovim's `Ctrl-W` (windows), `Ctrl-O`/`Ctrl-I` (jumps) and `Ctrl-\ Ctrl-N`
  (leave terminal mode) all pass through. Neovim's `Ctrl-]` (jump to tag) is
  the one default it shadows, and `Ctrl-] Ctrl-]` delivers it.
- It is the escape character telnet taught a generation; it is not a shell
  signal key (`Ctrl-\` is SIGQUIT) and not flow control (`Ctrl-S`/`Ctrl-Q`).
- Escape never leaves an attach, so pressing Escape to get out of a
  dialog inside the agent does what the agent expects.

The leader is configurable: `bird config tui.leader C-b` (or the Config
tab's "attach leader" row). Any Ctrl key works except those that would
break things, which are refused with the reason: `C-c` (interrupts the
agent), `C-d` (ends input), `C-h` (Backspace), `C-i` (Tab), `C-j`/`C-m`
(Enter), `C-[` (Esc), `C-s`/`C-q` (flow control), `C-z` (suspends),
`C-\` (SIGQUIT), `C-@` (NUL), plain keys, and named keys (Enter, Esc,
Tab, Space). `C-]` is the default; it may be written `Ctrl-b`, `ctrl+B`,
or `^B`, and is stored as `C-b`. Every hint shows the configured key: the
attach top bar, the split view's border status and first-run hint, the
pane menu, the split key list, notes, and the `?` panel (this document
writes the default, `Ctrl-]`). The leader pressed twice sends it once; the
old default is then an ordinary key for the agent.

The host terminal is never switched to an extended keyboard protocol (kitty
or modifyOtherKeys), so the leader always arrives as the single byte `0x1d`.

## 4. Look

Colors come from the Neovim config's `grok` colorscheme and from the Neovim
Bird float, so the TUI sits next to the editor without a seam.

| Role | Color | Source |
|---|---|---|
| surface | `#171717` | `Normal` bg |
| bars (tab bar, status line) | `#0e0e0e` | `bg_dark` |
| dialog surface | `#242424` | completion menu surface |
| text | `#c8c8c8` | `fg` |
| secondary text | `#b2b2b2` | `fg_dark` |
| dim, hints | `#51597d` | `comment` |
| borders | `#525252` | `border` |
| focus ring, focused tab, `▌` bar | `#73daca` | `GrokSideFloatBorderActive` |
| selection | `#383838`; unfocused `#222222` | `selection`, `bg_visual` |
| search match | `#0db9d7` bold | `BlinkCmpLabelMatch` |
| working `●` | `#7aa2f7` | `BirdStateWorking` |
| waiting `◆` | `#e0af68` bold | `BirdStateWaiting` |
| done `✓` | `#9ece6a` | `BirdStateDone` |
| idle `○`, unknown `·` | `#51597d` | `BirdStateIdle` |
| exited `✕` | `#f7768e` blended 60% into the surface (`#713d5f`) | `BirdStateExited` |
| errors | `#ff5370` bold | `ErrorMsg` |
| on switch | `#9ece6a`; off `#51597d` | |

- Each state has its own glyph, so state reads without color. `tui.glyphs
  ascii` swaps to `*` working, `!` waiting, `+` done, `o` idle, `x` exited,
  `.` unknown, and ASCII box corners.
- Truecolor when `COLORTERM` is `truecolor` or `24bit`; otherwise the nearest
  xterm-256 index (a fixed table computed once). `NO_COLOR` set: no color at
  all; focus is then carried by the `▌` bar, `▸`, bold, and reverse video on
  the focused tab.
- Rounded corners `╭╮╰╯`, light lines. Titles in capitals inside the top
  border, like the Neovim float titles.
- The waiting count rides on the Agents tab label (`Agents 6 ◆1`) in the
  waiting color, so an agent that needs you is visible from any tab.

## 5. Drawing: no flicker, no motion

- **Two cell buffers.** Each frame draws into a back buffer of cells
  (char, width, fg, bg, attrs); the renderer compares it with the front
  buffer and writes only changed runs, with the fewest cursor moves and SGR
  changes. Then the buffers swap.
- **One write per frame**, wrapped in synchronized output (`CSI ? 2026 h` …
  `CSI ? 2026 l`). Terminals that do not know it ignore it. The cursor is
  hidden during the write and shown again only where a text field wants it.
- **No full clears** except on resize and `Ctrl-L`.
- **Redraw only on change**: a key, an event from birdd, preview bytes, a
  resize, or the once-a-minute age tick. An idle TUI writes nothing at all
  (the test plan checks zero bytes over 10 s).
- **Coalescing**: preview bytes and events wake the loop, but frames are
  capped at 30 per second; a burst of agent output becomes one frame.
- **Reduced motion by default**: no spinners, pulses, blinking, or animated
  transitions. "Working" is a steady blue `●`. Counters that must move
  (elapsed time of a running command) tick once a second. `tui.motion on`
  allows exactly one thing: a slow two-step brightness change on the working
  dot, at most once a second.
- **Resize**: `SIGWINCH` writes to a self-pipe; the loop re-reads the size
  with `TIOCGWINSZ`, rebuilds the layout, clears once, and redraws. Below
  60×16 it draws one centered line, "window too small (needs 60×16)".

## 6. Terminal and pane plumbing

### Terminal setup

Entering: `tcgetattr`, `cfmakeraw`, `tcsetattr` (as `src/attach.rs` already
does), alternate screen `?1049h`, hide cursor, bracketed paste `?2004h`,
mouse `?1000h ?1006h` only when `tui.mouse` is on. Leaving restores all of
it, in this order, from every exit path: normal return, `Drop`, a panic hook,
`SIGINT`/`SIGTERM`/`SIGHUP`. `Ctrl-Z` restores the terminal, raises
`SIGSTOP`, and re-enters on `SIGCONT`.

### Event loop

One thread runs the UI: `poll()` on stdin, the self-pipe, and the preview
socket. Helper threads only do blocking I/O and send messages over
`std::sync::mpsc`, writing one byte to the self-pipe to wake the loop:

- **events thread**: `events.list` with `wait` 25 s in a loop, keeping the
  cursor; on any event (or `reset: true`) it fetches `pane.list` and
  `pane.pending`. A plain `pane.list` every 2 s backs it up in case the
  daemon is older or restarting.
- **command threads**: one per running `bird` child, collecting stdout and
  stderr, with the timeout.
- **inbox**: re-read when an event arrives or every 5 s while the tab shows.

The daemon's status is one shape right after `birdd` in the top border, no words:
`●` running (green), `✕` stopped (red), `↑` a newer birdd on disk (amber),
`○` connecting (dim); ASCII `* x ^ o`.

If the socket goes away, the status turns into a red ✕ and the TUI
keeps the last list (dimmed); it never starts or restarts the daemon on its
own (`bird status` rules). Config still works, since config is files.

### Input decoding

A small decoder for what terminals send: UTF-8, C0 controls, `CSI` and `SS3`
sequences (arrows, Home/End, PgUp/PgDn, `CSI Z` for Shift-Tab, function
keys), bracketed paste, and SGR mouse. A lone `ESC` is Escape when nothing
follows within 25 ms. Unknown sequences are dropped, never typed into a field.

### Preview and attach

- **Preview**: an observe-mode `pane.attach` for the selected agent. The TUI
  feeds the stream (snapshot, then live bytes) into a local `bird::vt::Vt` —
  the same emulator birdd uses — and draws its cells into the preview rect.
  Observe never resizes the pane while a writer is attached, and the TUI does
  not send resize frames in observe mode at all.
- **Attach** has two styles (`tui.attach`):
  - `passthrough` (phase 3, the safe first step): the TUI leaves the
    alternate screen, hands the terminal to the pane exactly like
    `bird attach` (raw bytes, window size followed), and watches stdin only
    for the leader. On detach it re-enters and redraws. Full fidelity, no top
    bar.
  - `rendered` (phase 7, default once its tests pass): the attached pane is
    drawn by the TUI through the local `Vt` in the full window minus one top
    bar (`ATTACHED codex-fix-login · waiting · Ctrl-] d detach`), resized to
    that area. The TUI translates for the pane: arrow keys follow the pane's
    cursor-key mode, paste markers are stripped when the pane has not turned
    bracketed paste on, and mouse reports are forwarded (shifted by the bar)
    only when the pane asked for mouse. The host terminal's own modes never
    change, so nothing leaks after detach.
- Only one writable attach per pane (`attach_busy`): when Neovim or another
  `bird attach` already writes, Enter says so and offers `o` observe.

### Unicode width

`std` has no display-width function. The TUI needs one for its own text, and
the `Vt` needs one for agent output (it treats every character as one column
today, which misplaces CJK text and emoji). Plan: `src/width.rs`, a sorted
range table generated once from Unicode's `EastAsianWidth.txt` and
`emoji-data.txt` by a script kept in `support/`, committed as plain Rust
(~300 ranges, binary search). Wide = 2, combining marks and zero-width = 0
(attached to the previous cell), ambiguous = 1 (what macOS terminals do).
Grapheme clusters (ZWJ emoji, flags) are approximated as their first wide
character; terminals disagree on those anyway.

## 7. Agents renaming themselves

Agents should keep their pane name current with what they are doing, so the
list reads like a status board (`claude-tui-design`, not `claude-birdd-3`).

- birdd adds `BIRD_PANE=<pane id>` to each pane's environment (next to
  `BIRD_SOCKET`). The id is stable across renames, so it never goes stale.
- New CLI form: `bird rename --self NEW [--json]`. It sends
  `pane.rename {"self": true, "pane_id": $BIRD_PANE, "new_name": NEW}` to
  `BIRD_SOCKET`. birdd resolves the caller's pane from the connecting
  process's ancestors (as `bird notify` does) and refuses with
  `not_in_pane` when there is none or when it differs from `BIRD_PANE`. So an
  agent can rename only the pane it runs in.
- `ask_first` stays true for `rename OLD NEW`; `rename --self` is marked as
  not needing a question (the help entry says so), because it changes only
  the caller's own label.
- AGENTS.md gets a short section, "Keep your name current": inside a Bird
  pane, rename yourself when you start a task, to `<harness>-<task>` in a
  few words (`claude-fix-login`, `codex-tui-tests`), at most once per task;
  never rename another pane unless the user asked; names follow
  `[A-Za-z0-9._-]`, 1–64 characters.
- The TUI picks the new name up from the next event; the selection follows
  the pane id, not the name.

## 8. How the TUI talks to birdd

Same socket, same uid check, same `client::call` as the CLI; protocol
version 1. Nothing new on the wire except `pane.rename` `self` (section 7).

| Need | How |
|---|---|
| liveness, version, outdated | `hello`, plus the `bird status --json` fields |
| agent list and states | `pane.list` (`lifecycle`, `activity`, `completion_id`, `acked_id`, `background`, `harness`, `agent`, `id`) |
| change notifications | `events.list` long poll (`since`, `wait`) |
| questions | `pane.pending` |
| preview | `pane.attach` observe |
| typing | `pane.attach` write |
| settings | `config.get` (all keys), harness list via `bird harness list --json` |
| inbox | the inbox files, read like `bird inbox` (works with birdd stopped) |
| every change | the `bird` binary as a child: argv list, `--json`, 30 s timeout, output parsed; errors shown as the `{"error":{"code","message"}}` message |

Running the CLI for changes costs a few milliseconds per action and buys one
implementation of each rule (`busy`/`waiting` refusals, `pane_running`,
`ask_first`, notify and inbox validation). The status line shows each
command as it runs, so what the TUI does is always a command the person could
type.

## 9. Handmade drawing: honest assessment

It can be done well without new crates. What it takes:

| Piece | Effort | Notes |
|---|---|---|
| raw mode, restore, signals, suspend | small | `libc` is already a dependency; `src/attach.rs` already does raw mode and `SIGWINCH`. |
| alternate screen, cursor, synchronized output, colors | small | plain escape sequences. |
| cell buffer + diff renderer | medium | ~400 lines; the part that makes it look calm. |
| input decoder | medium | ~300 lines plus a test table of real byte sequences. |
| widgets (tab bar, list, scroll, text field, dialog, toggle, form) | medium | ~1,200 lines; a fixed small set, no general layout engine. |
| Unicode width | medium | a generated table; the one place a crate (`unicode-width`) would be clearly better, because it tracks Unicode releases. It is not needed: regenerate the table when Unicode changes. |
| `Vt` completeness for the rendered attach | large | today `vt.rs` lacks scroll regions (`DECSTBM`), insert/delete line and character (`IL` `DL` `ICH` `DCH` `ECH`), `VPA`/`HPA`, `REP`, insert and autowrap modes, wide characters, and some SGR attributes (dim, italic, strikethrough). Agents use several of these. This is real work, and it also makes `bird read` more accurate. Until it is done, attach uses `passthrough`, and the preview may show small glitches. |

Crates that would have saved time, named and not added: `crossterm`
(terminal I/O), `ratatui` (widgets and diff renderer), `unicode-width`,
`vte` (escape parser). None is required. Total estimate for the TUI proper:
about 3,000–4,000 lines, plus the `Vt` work.

## 10. Test plan

The author of this design runs these after each phase and reports the
output; the building agent does not need to.

**Unit tests** (`cargo test`, no terminal needed):

- renderer: given two buffers, the exact bytes written; an unchanged frame
  writes zero bytes; a one-cell change writes one cursor move plus the cell.
- input decoder: a table of byte sequences from Terminal.app, iTerm2, and
  Ghostty (arrows in both cursor modes, `CSI Z`, paste markers split across
  reads, SGR mouse, lone Escape with and without timeout, UTF-8 split across
  reads).
- leader: `0x1d d` detaches; `0x1d 0x1d` sends one `0x1d`; a paste containing
  `0x1d` is forwarded whole; `ESC`, `Tab`, `CSI Z` are forwarded unchanged.
- width table: ASCII, CJK, emoji, combining marks, box drawing.
- usage grammar: every `usage` line in `COMMANDS` parses into a form with no
  "unknown token", and every form's argv round-trips through the CLI's
  argument parser (dry run).
- layout: every tab at 60×16, 80×24, 120×40, 240×70: nothing drawn outside
  its rect, no line longer than the width.
- theme: each truecolor role maps to a 256 index; `NO_COLOR` drops all SGR
  color but keeps bold and reverse.

**Integration tests** (a private `BIRD_RUNTIME_DIR` and config dir, so the
real daemon is never touched):

- drive the TUI inside a Bird pane of the test daemon: `bird run tui-t --
  bird tui`, then `bird keys tui-t Tab`, `bird send`, and `bird read tui-t`
  to check what is on screen (focused tab marker moved, list rows, dialogs).
- start helper panes (`support/bird_m1_helper`) that print, go idle, ask a
  numbered question; check the list shows `working` → `waiting` → `idle`
  with the right glyphs within 2 s, and that `a 1` answers.
- attach (passthrough and rendered): type text, check it reached the helper;
  `Ctrl-] d` returns to the list; the helper keeps running; `Esc` typed by
  the test is delivered to the helper and does not detach; the TUI itself
  never sends `0x1b` on its own.
- every Config toggle: flip it, check `bird config --json` changed, flip back.
- every confirmed action: Cancel changes nothing; confirm runs exactly the
  shown argv (logged by a stub `bird` placed first in a test-only path).
- idle check: no input, no events for 10 s → zero bytes written to the pty.
- resize: `pane.attach` resize frames on the TUI's own pane while it runs;
  no panic, layout redrawn, too-small message below 60×16.
- daemon goes away mid-run: status line says stopped, no crash, no restart.
- terminal restore: kill the TUI with SIGTERM and SIGHUP, and force a panic
  in a test build; the pane's screen is back on the main screen, cursor
  visible, no mouse or paste mode left (check `Vt` modes).

**Manual pass** (by the reviewer, listed in the phase report): Terminal.app,
iTerm2, Ghostty; inside herdr; inside Neovim `:terminal`; `NO_COLOR`;
a 256-color terminal; ASCII glyphs; fast output from three agents at once
without visible tearing.

## 11. Phases

Each phase ends with `cargo test`, the tests above that apply, a commit,
and a push (never force).

1. **Terminal core.** `src/tui/{term,input,render,theme}.rs`, `src/width.rs`,
   the launch rule in `src/bin/birdd.rs` (section 1a, with its launcher
   tests), and `bird tui` / `ui` in the command table. Draws the tab bar and empty tabs;
   Tab/Shift-Tab, `1`–`4`, `?`, `q`, resize, suspend, restore.
2. **Agents list.** Events thread, priority list, state glyphs, side
   details, dialogs (confirm, picker, text field), actions through the `bird`
   child: new, prompt, answer, seen, rename, stop, resume, restart, remove.
3. **Preview and passthrough attach.** Observe preview through `Vt`,
   clipping rules, Enter/`o` attach with the leader, `attach_busy` handling.
4. **Commands tab.** Shared help exporter, search, detail, usage grammar,
   forms, run with confirm, output view, background runs.
5. **Config and Inbox.** New CLI keys (`sound_events.*`,
   `notification_events.*`, `tui.*`), every toggle and value row, banner
   when disabled; the Inbox tab with ack, clear, answer, jump.
6. **Self-rename.** `BIRD_PANE`, `pane.rename` `self`, `bird rename --self`,
   AGENTS.md "Keep your name current", help table entry.
7. **Vt completeness and rendered attach.** The sequences in section 9,
   wide characters, recorded transcripts from Claude Code, Codex, and Grok
   as golden tests; then the rendered attach with its top bar, default once
   its tests pass (`passthrough` stays as a setting).
8. **Polish and docs.** Mouse, ASCII glyphs, 256-color and `NO_COLOR`,
   README and AGENTS.md sections for the app (`birdd`, and `bird tui`).

## 12. Decisions

1. The app opens with bare `birdd` (section 1a); `bird tui`, alias `ui`,
   opens it too.
2. `q` never asks; quitting never ends anything.
3. Mouse is off by default (keeps the terminal's own text selection).
4. `Ctrl-]` is the attach leader; `Ctrl-] d` detaches; `Ctrl-] Ctrl-]`
   sends a real `Ctrl-]`.

## 13. Implementation notes

Built in phases 1 to 8 on this branch. Where the build differs from the
text above:

- **Width table**: `src/width.rs` is written by hand from the Unicode 15.1
  East Asian Width and emoji ranges, not generated by a script; a test
  checks it is sorted and disjoint.
- **Commands output**: there is no `J` key; the form has a "JSON output"
  switch (on by default) that decides whether `--json` is passed.
- **Inbox keys**: `k` acks up to the selected entry (as designed), so the
  Inbox tab moves with the arrow keys and `j`; `c` clears one agent's
  entries and `C` clears all, each after a confirm.
- **Golden transcripts**: `vt.rs` is tested with hand-written transcripts in
  the style of an inline viewport (scroll region and reverse index) and of
  an in-place redraw, not with recordings of real agents.
- **Rendered attach** is the default (`tui.attach rendered`); host mouse
  reporting is paused during a rendered attach, so mouse clicks are not
  forwarded to an attached agent.
- **New CLI keys**: `bird config sound_events.done|blocked`,
  `notification_events.done|blocked`, `tui.mouse|ascii|motion on|off`,
  `tui.leader C-]|C-b|...` (a Ctrl key), `tui.attach rendered|passthrough`,
  `tui.labels words|shapes`;
  `bird config --json` adds `tui` and `event_switches`. `bird rename --self`
  and the `not_in_pane` error are new; every pane gets `BIRD_PANE`.


### The keys panel and the minimal footer

The bottom bar keeps only `? keys` and `q quit` (plus `Enter`/`Esc` while a
search field is open and `Ctrl-C` while a command runs). The full key list
moved into the keys panel: `?` swaps the tab's left pane for a `KEYS` list
of that tab's actions; the right pane (preview, detail) stays. `↑ ↓` (or
`j k` before typing) move the teal bar, `Enter` closes the panel and runs
the action as if its key were pressed, typing filters by key or words, and
`?` or `q` (with an empty filter) put the left pane back. Entries that only
work elsewhere (`Ctrl-] d`) are dim and say so. Code: `src/tui/keys.rs`.
