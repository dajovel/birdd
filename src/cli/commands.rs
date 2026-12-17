//! Every `bird` command, defined once. `dispatch` runs a command only
//! through this table, and `bird help --json` / `bird help <command>` print
//! it, so the help cannot list a command the CLI does not have, or miss one.

use super::*;

pub(super) struct Ctx<'a> {
    pub args: &'a [&'a str],
    pub right: &'a [String],
    pub has_dd: bool,
    pub json: bool,
}

type Run = fn(&Ctx) -> Result<Outcome, BirdError>;

pub(super) struct CommandDef {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// One or more usage lines, without the leading `bird `.
    pub usage: &'static [&'static str],
    pub purpose: &'static str,
    /// (argument or flag, what it does)
    pub args: &'static [(&'static str, &'static str)],
    /// What `--json` prints on success.
    pub output: &'static str,
    pub example: &'static str,
    /// Changes or ends something the user may care about: ask first.
    pub ask_first: bool,
    pub run: Run,
}

pub(super) fn find_command(name: &str) -> Option<&'static CommandDef> {
    COMMANDS.iter().find(|c| c.name == name || c.aliases.contains(&name))
}

const PANE: &str = "pane object: {\"id\",\"name\",\"pid\",\"lifecycle\",\"activity\",\"source\",\"confidence\",\"completion_id\",\"cwd\",\"cmd\",...}";

pub(super) static COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "status",
        aliases: &[],
        usage: &["status [--json]"],
        purpose: "Whether Bird is enabled, notify and inbox on/off, whether birdd runs, and the socket path. Never starts the daemon.",
        args: &[],
        output: "{\"enabled\":bool,\"notify\":bool,\"inbox\":bool,\"daemon\":\"running|stopped\",\"socket\",\"pid\"?,\"daemon_outdated\"?}",
        example: "bird status --json",
        ask_first: false,
        run: |c| cmd_feature_status(c.args, c.json),
    },
    CommandDef {
        name: "enable",
        aliases: &[],
        usage: &["enable"],
        purpose: "Turn Bird on (it is off by default). Does not start panes.",
        args: &[],
        output: "{\"enabled\":true}",
        example: "bird enable",
        ask_first: true,
        run: |c| cmd_enable(c.args, c.json),
    },
    CommandDef {
        name: "disable",
        aliases: &[],
        usage: &["disable"],
        purpose: "Turn Bird off. Running panes keep running; new work is refused.",
        args: &[],
        output: "{\"enabled\":false}",
        example: "bird disable",
        ask_first: true,
        run: |c| cmd_disable(c.args, c.json),
    },
    CommandDef {
        name: "agents",
        aliases: &[],
        usage: &["agents --json"],
        purpose: "Every agent pane with a one-word state (idle, working, waiting, exited, starting, unknown).",
        args: &[],
        output: "[{\"name\",\"agent\",\"state\",\"cwd\"}]",
        example: "bird agents --json",
        ask_first: false,
        run: |c| cmd_agents(c.args, c.json),
    },
    CommandDef {
        name: "state",
        aliases: &[],
        usage: &["state <name> --json"],
        purpose: "One agent's state and read cursor, plus the open question while it is waiting.",
        args: &[("<name>", "pane id or name")],
        output: "{\"name\",\"agent\",\"state\",\"cursor\",\"question\"?:{\"text\",\"options\":[[1,\"Allow\"],...]}}",
        example: "bird state api --json",
        ask_first: false,
        run: |c| cmd_state(c.args, c.json),
    },
    CommandDef {
        name: "reply",
        aliases: &[],
        usage: &["reply <name> --json"],
        purpose: "The agent's answer to the last prompt, without the input box or footer.",
        args: &[("<name>", "pane id or name")],
        output: "{\"name\",\"state\",\"reply\"}",
        example: "bird reply api --json",
        ask_first: false,
        run: |c| cmd_reply(c.args, c.json),
    },
    CommandDef {
        name: "pending",
        aliases: &[],
        usage: &["pending --json"],
        purpose: "Every agent waiting for an answer, with its question and numbered options.",
        args: &[],
        output: "[{\"name\",\"agent\",\"question\":{\"text\",\"options\":[[1,\"Allow\"],...]}}]",
        example: "bird pending --json",
        ask_first: false,
        run: |c| cmd_pending(c.args, c.json),
    },
    CommandDef {
        name: "answer",
        aliases: &[],
        usage: &[
            "answer <name> <number|key|label>[,more] [--question ID] [--wait] [--until idle|waiting] [--timeout 60s] --json",
            "answer <name> --text TEXT [--question ID] [--wait] [--until idle|waiting] [--timeout 60s] --json",
        ],
        purpose: "Answer the open question: pick an option, or fill its free-text field. Only while the agent is waiting; nothing is approved for you. A label that matches several options is refused (ambiguous); --question refuses an answer meant for an earlier question (stale_question).",
        args: &[
            ("<name>", "pane id or name"),
            ("<number|key|label>", "the option number or key (1, z), or a label such as yes, no, allow, deny; several comma separated only when the question has checkboxes (multi)"),
            ("--text TEXT", "type TEXT into the question's free-text field (free_text in bird state) and submit it"),
            ("--question ID", "the question id from bird state or pending: refused if another question is open now"),
            ("--wait --until idle|waiting", "wait for the agent to be idle again or to ask again"),
            ("--timeout D", "how long to wait: 500ms, 25s, 2m"),
        ],
        output: "{\"name\",\"question\",\"chose\",\"label\",\"enter\",\"advanced\",\"warning\"?}; with --wait also {\"state\",\"reply\"?,\"question\"?,\"answered\"}; errors not_waiting, ambiguous, stale_question",
        example: "bird answer api 1 --question 3f2a9c0d1b7e --wait --until idle --timeout 25s --json",
        ask_first: false,
        run: |c| cmd_answer(c.args, c.json),
    },
    CommandDef {
        name: "prompt",
        aliases: &[],
        usage: &[
            "prompt <name> <text> --wait --until idle|waiting [--timeout 25s] --json",
            "prompt <name> [--wait] [--until STATE] [--timeout 60s] -- <text>",
        ],
        purpose: "Type the text into the pane and press Enter. Refused mid-turn for agent panes (busy, waiting).",
        args: &[
            ("<name>", "pane id or name"),
            ("<text>", "the prompt; after -- it is taken as is"),
            ("--wait --until STATE", "idle, waiting, settled (poll), or quiet, working, done, exited, running"),
            ("--timeout D", "500ms, 25s, 2m; a bare number is seconds"),
        ],
        output: "with --until idle|waiting: {\"name\",\"state\",\"reply\"?,\"question\"?,\"timed_out\"?}",
        example: "bird prompt api \"run the tests\" --wait --until idle --timeout 25s --json",
        ask_first: false,
        run: |c| cmd_prompt(c.args, c.right, c.has_dd, c.json),
    },
    CommandDef {
        name: "read",
        aliases: &[],
        usage: &["read <name> [--lines N] [--history] [--screen] [--since LINE] [--json]"],
        purpose: "The pane's text. With --since only lines from that cursor on, without the agent's input box or footer.",
        args: &[
            ("<name>", "pane id or name"),
            ("--since LINE", "a cursor from state, read, or a webhook/inbox entry"),
            ("--history --lines N", "include scrollback, up to N lines"),
        ],
        output: "with --since: {\"from\",\"cursor\",\"lines\":[...],\"gap\"?}",
        example: "bird read api --since 120 --json",
        ask_first: false,
        run: |c| cmd_read(c.args, c.json),
    },
    CommandDef {
        name: "events",
        aliases: &[],
        usage: &["events [--since CURSOR] [--wait 25s] --json"],
        purpose: "State changes since a cursor (in memory; reset when birdd restarts). --wait returns as soon as one arrives.",
        args: &[("--since CURSOR", "the cursor from the last reply"), ("--wait D", "block up to D for a change")],
        output: "{\"cursor\",\"events\":[{\"seq\",\"t\",\"name\",\"from\",\"to\"}],\"reset\"?}",
        example: "bird events --since 42 --wait 25s --json",
        ask_first: false,
        run: |c| cmd_events(c.args, c.json),
    },
    CommandDef {
        name: "inbox",
        aliases: &[],
        usage: &[
            "inbox [--since N | --unread] [--limit N] [--wait 25s] [--bot ID] [--json]",
            "inbox ack N [--bot ID] [--json]",
            "inbox clear [<agent>] [--json]",
            "inbox on|off|status [--json]",
        ],
        purpose: "The on-disk inbox birdd keeps while it is on: one numbered entry per waiting, done, exited, or notify event. Survives exits and daemon restarts; an agent's entries are deleted when it is removed (bird remove). Off by default.",
        args: &[
            ("--since N", "entries numbered above N (oldest first)"),
            ("--unread", "entries above the acknowledged number (this bot's own with --bot ID or BIRD_BOT)"),
            ("--bot ID", "a read cursor of this bot's own: --unread and ack use it, other bots are not affected"),
            ("--limit N", "at most N entries (default 100; 20 newest when neither --since nor --unread)"),
            ("--wait D", "long-poll: return as soon as an entry arrives, or empty with timed_out after D (at most 2m); resume with the same --since"),
            ("ack N", "mark everything up to N as read (never moves back)"),
            ("clear [<agent>]", "delete every entry, or one agent's (pane name or id); numbers keep rising"),
            ("on|off|status", "the switch; off keeps the entries"),
        ],
        output: "{\"latest\",\"acked\",\"enabled\",\"gap\",\"more\",\"entries\":[{\"seq\",\"ts\",\"name\",\"agent\",\"kind\",\"from\",\"to\",\"text\",\"question\",\"cursor\",\"id\"}]}; status: {\"enabled\",\"max_entries\",\"kept\",\"latest\",\"acked\",\"unread\"}; ack: {\"acked\"}; clear: {\"cleared\",\"latest\"}",
        example: "bird inbox --since 17 --json",
        ask_first: false,
        run: |c| cmd_inbox(c.args, c.json),
    },
    CommandDef {
        name: "notify",
        aliases: &[],
        usage: &[
            "notify <text> [--agent NAME] [--json]",
            "notify on|off|status|test [--json]",
            "notify replay --since N [--json]",
            "notify route add <route> --match GLOB --url URL [--secret-file PATH] [--json]",
            "notify route remove <route> [--json]",
            "notify route list [--json]",
        ],
        purpose: "Webhook notifications: the switch (off by default), a test POST, a note, or a replay. Deliveries are queued on disk with an event_id and survive a daemon restart; a waiting question is never dropped for rate limits and keeps retrying (up to a day). status shows delivery health.",
        args: &[
            ("<text>", "a note, 1 to 2000 characters; named after the pane it runs in"),
            ("--agent NAME", "name the note after this pane instead"),
            ("on|off|status", "the switch; on needs notify.url and a 0600 secret file"),
            ("test", "one test POST now, even while off"),
            ("replay --since N", "POST the inbox entries numbered above N again (at most 100), with replay: true and new event ids"),
            ("route add NAME --match GLOB --url URL", "send events of panes whose name matches GLOB (* and ?) to this url (and --secret-file) instead; every matching route gets one; panes no route matches use notify.url. URLs are never shown"),
        ],
        output: "note: {\"queued\":true,\"name\",\"inbox\"?,\"notify\"?}; status: {\"enabled\",\"url\":\"set|unset|invalid\",\"secret\":\"ok|missing|too_open|...\",\"delivery\":{\"ok\",\"queued\",\"queued_waiting\",\"oldest_age_s\",\"sent\",\"retried\",\"dropped\",\"last_ok_ms\",\"last_error\",...}}; test: {\"sent\",\"status\",\"enabled\"}; replay: {\"queued\",\"more\"}",
        example: "bird notify \"build is green\" --json",
        ask_first: false,
        run: |c| cmd_notify(c.args, c.right, c.has_dd, c.json),
    },
    CommandDef {
        name: "list",
        aliases: &[],
        usage: &["list [--json]"],
        purpose: "Every pane, live or exited, with lifecycle, activity, source, and confidence.",
        args: &[],
        output: PANE,
        example: "bird list --json",
        ask_first: false,
        run: |c| cmd_list(c.args, c.json),
    },
    CommandDef {
        name: "get",
        aliases: &[],
        usage: &["get <name> [--json]"],
        purpose: "One pane's details.",
        args: &[("<name>", "pane id or name")],
        output: PANE,
        example: "bird get api --json",
        ask_first: false,
        run: |c| cmd_get(c.args, c.json),
    },
    CommandDef {
        name: "run",
        aliases: &[],
        usage: &["run <name> [--cwd PATH] -- <cmd> [args...]", "run --name <name> [--cwd PATH] -- <cmd> [args...]"],
        purpose: "Start a program in a new named pane. Pass an argv list after --.",
        args: &[
            ("<name>", "[A-Za-z0-9._-], 1 to 64 characters, not starting with -"),
            ("--cwd PATH", "working directory (default: here)"),
            ("-- <cmd> [args...]", "the program and its arguments"),
        ],
        output: "{\"name\",\"pid\",\"id\",...}",
        example: "bird run api --cwd /tmp -- claude",
        ask_first: false,
        run: |c| cmd_run(c.args, c.right, c.has_dd, c.json),
    },
    CommandDef {
        name: "new",
        aliases: &[],
        usage: &["new <harness> [--name NAME] [--cwd PATH] [--model M] [--json] [-- ARGS...]"],
        purpose: "Start a new agent from a harness in bird harness list. A disabled harness is refused (harness_disabled). The name defaults to <harness>-<folder>, then -2, -3, ... --model and the arguments after -- apply to this launch only (restart and resume keep them).",
        args: &[
            ("<harness>", "a harness name from bird harness list (grok, claude, codex by default)"),
            ("--name NAME", "pane name (default: <harness>-<folder of --cwd>)"),
            ("--cwd PATH", "working directory (default: here)"),
            ("--model M", "the model for this agent (passed as --model M); list and state show model_requested and the model_seen on its screen"),
            ("-- ARGS...", "more arguments for the agent, appended as they are"),
        ],
        output: "{\"name\",\"id\",\"pid\",\"lifecycle\",\"argv\",\"harness\",\"launch\",\"model_requested\"?,...}",
        example: "bird new claude --cwd /tmp --model opus --json",
        ask_first: false,
        run: |c| harness_cmd::cmd_new(c.args, if c.has_dd { c.right } else { &[] }, c.json),
    },
    CommandDef {
        name: "harness",
        aliases: &["harnesses"],
        usage: &[
            "harness list [--enabled] [--json]",
            "harness add <name> --command CMD [--label L] [--shell SH] [--env K=V]... [--waiting TEXT]... [--permission TEXT]... [--disabled] [--args ARG...] [--json]",
            "harness edit <name> [--command CMD] [--label L] [--shell SH|none] [--env K=V]... [--clear-env] [--waiting TEXT]... [--permission TEXT]... [--clear-hints] [--args ARG...] [--json]",
            "harness remove|enable|disable <name> [--json]",
        ],
        purpose: "The agent programs bird new and the Neovim new-agent menu offer (harnesses.json next to config.json, owner-only; default grok, claude, codex, all enabled). Disabled ones are hidden from the menu and refused by bird new; agents already running keep running. --shell runs the command through an interactive login shell so a shell function or alias from the rc files works; arguments are passed as positional parameters, never pasted into the script.",
        args: &[
            ("<name>", "harness name: 1 to 32 of [A-Za-z0-9._-]"),
            ("--command CMD", "program name or path; with --shell, one plain word (a function or alias is fine)"),
            ("--args ARG...", "arguments; takes everything after it, so put it last (or use -- ARG...); empty --args clears them"),
            ("--label L", "text shown in the menu (default: the name)"),
            ("--shell SH", "bash, zsh, sh, ksh, dash, an absolute path to one, or login ($SHELL); runs SH -lic 'CMD \"$@\"' CMD ARGS...; none turns it off"),
            ("--env K=V", "environment for the agent (repeat; replaces the list on edit; --clear-env empties it)"),
            ("--waiting TEXT", "screen text meaning the agent asks a question: the pane is waiting (repeat)"),
            ("--permission TEXT", "screen text of a permission prompt: the pane is waiting (repeat; --clear-hints empties both)"),
            ("--enabled", "list: only enabled harnesses (what the menu shows)"),
            ("--disabled", "add: start out disabled"),
        ],
        output: "list: [{\"name\",\"label\",\"command\",\"args\",\"env\",\"enabled\",\"shell\",\"waiting\",\"permission\",\"argv\",\"available\"}]; add/edit: {\"harness\":{...}}; remove: {\"removed\"}; enable/disable: {\"name\",\"enabled\"}",
        example: "bird harness add cursor --command agent --shell bash --label Cursor --json",
        ask_first: false,
        run: |c| harness_cmd::cmd_harness(c.args, c.right, c.json),
    },
    CommandDef {
        name: "send",
        aliases: &[],
        usage: &["send <name> -- <text>"],
        purpose: "Write the text to the pane as given, without Enter.",
        args: &[("<name>", "pane id or name"), ("-- <text>", "the bytes to type")],
        output: "{\"bytes\"}",
        example: "bird send api -- \"y\"",
        ask_first: false,
        run: |c| cmd_send(c.args, c.right, c.has_dd, c.json),
    },
    CommandDef {
        name: "claim",
        aliases: &[],
        usage: &["claim <name> --bot ID [--ttl 30m] [--json]", "claim <name> --release [--bot ID] [--force] [--json]"],
        purpose: "A bot's lease on a pane (default 30 minutes, renew by claiming again). While claimed, prompt, answer, send and keys from any other bot (or with no --bot) are refused with claimed. The person can take it back with --release --force.",
        args: &[
            ("<name>", "pane id or name"),
            ("--bot ID", "the claiming bot (or BIRD_BOT); also pass it on prompt, answer, send, keys"),
            ("--ttl D", "how long: 1s to 24h (default 30m)"),
            ("--release", "drop the claim (your own, or anyone's with --force)"),
        ],
        output: "{\"name\",\"claim\":{\"bot\",\"until_ms\"}|null}; error claimed",
        example: "bird claim api --bot herd --ttl 30m --json",
        ask_first: false,
        run: |c| cmd_claim(c.args, c.json),
    },
    CommandDef {
        name: "keys",
        aliases: &[],
        usage: &["keys <name> <KEY>..."],
        purpose: "Press named keys: Enter Tab S-Tab Space BSpace Up Down Left Right Home End PageUp PageDown C-c C-d C-l C-r C-z, or one letter or digit (1, z, Y). Never send Esc unless the user asked.",
        args: &[("<name>", "pane id or name"), ("<KEY>...", "key names; an unknown name sends nothing")],
        output: "{\"bytes\"}",
        example: "bird keys api Enter",
        ask_first: false,
        run: |c| cmd_keys(c.args, c.json),
    },
    CommandDef {
        name: "wait",
        aliases: &[],
        usage: &["wait <name> [--until STATE] [--timeout 60s] [--json]"],
        purpose: "Wait for a state: exited, quiet, running, working, idle, blocked, done (or idle, waiting, settled by polling).",
        args: &[("<name>", "pane id or name"), ("--until STATE", "the state to wait for"), ("--timeout D", "at most 2m daemon-side")],
        output: "the pane state, or {\"timed_out\":true,...} for idle/waiting/settled",
        example: "bird wait api --until done --timeout 60s --json",
        ask_first: false,
        run: |c| cmd_wait(c.args, c.json),
    },
    CommandDef {
        name: "seen",
        aliases: &[],
        usage: &["seen <name> [--id N]", "seen --all"],
        purpose: "Acknowledge a completion (done). Prefer --id with the completion_id you read.",
        args: &[("<name>", "pane id or name"), ("--id N", "the completion_id to acknowledge"), ("--all", "every current completion")],
        output: "the pane state",
        example: "bird seen api --id 3 --json",
        ask_first: false,
        run: |c| cmd_seen(c.args, c.json),
    },
    CommandDef {
        name: "rename",
        aliases: &[],
        usage: &["rename <old> <new>", "rename --self <new>"],
        purpose: "Rename a live or remembered pane. Another pane only when the user asked; --self (inside a Bird pane) renames your own pane and needs no question: keep it current with your task.",
        args: &[("<old>", "current name"), ("<new>", "new name: [A-Za-z0-9._-], 1 to 64, not starting with -"), ("--self", "the pane this command runs in (refused with not_in_pane elsewhere)")],
        output: "the pane state",
        example: "bird rename api api-2 --json",
        ask_first: true,
        run: |c| cmd_rename(c.args, c.json),
    },
    CommandDef {
        name: "attach",
        aliases: &[],
        usage: &["attach <name> [--observe] [--cols N --rows N]"],
        purpose: "Live, colored view of the pane for a person at a terminal (raw mode). Bots should use read, prompt, answer.",
        args: &[("<name>", "pane id or name"), ("--observe", "watch without writing")],
        output: "a terminal stream, not JSON",
        example: "bird attach api --observe",
        ask_first: false,
        run: |c| cmd_attach(c.args),
    },
    CommandDef {
        name: "reattach",
        aliases: &[],
        usage: &["reattach <id|name> [--observe]"],
        purpose: "Attach to a live pane, or print the frozen last screen of an exited one.",
        args: &[("<id|name>", "pane id or name"), ("--observe", "watch without writing")],
        output: "a terminal stream, or the last screen",
        example: "bird reattach api",
        ask_first: false,
        run: |c| cmd_reattach(c.args, c.json),
    },
    CommandDef {
        name: "stop",
        aliases: &["exit"],
        usage: &["stop <id|name>"],
        purpose: "End the pane's process; the pane and its last screen stay listed. Only when the user asked.",
        args: &[("<id|name>", "pane id or name")],
        output: "the pane state",
        example: "bird stop api --json",
        ask_first: true,
        run: |c| cmd_stop(c.args, c.json),
    },
    CommandDef {
        name: "remove",
        aliases: &["rm"],
        usage: &["remove <id|name> [--stop]"],
        purpose: "Drop an exited pane from the list for good, and delete its inbox entries; --stop stops a live one first. Only when the user asked.",
        args: &[("<id|name>", "pane id or name"), ("--stop", "stop a live pane first")],
        output: "{\"name\",\"removed\":true,\"stopped\":bool,\"inbox_deleted\":N}",
        example: "bird remove api --json",
        ask_first: true,
        run: |c| cmd_remove(c.args, c.json),
    },
    CommandDef {
        name: "resume",
        aliases: &[],
        usage: &["resume <id|name> [--stop] [--model M]"],
        purpose: "Start the agent again on its own conversation, or clean when there is none. Refuses a live pane unless --stop.",
        args: &[("<id|name>", "pane id or name"), ("--stop", "stop a live pane first"), ("--model M", "launch with this model from now on (replaces the --model in its argv)")],
        output: "the launch: {\"name\",\"pid\",\"resumed\"?,...}",
        example: "bird resume api --json",
        ask_first: true,
        run: |c| cmd_relaunch(c.args, c.json, true),
    },
    CommandDef {
        name: "restart",
        aliases: &[],
        usage: &["restart <id|name> [--stop] [--model M]"],
        purpose: "Run the original argv in the original cwd. Refuses a live pane unless --stop.",
        args: &[("<id|name>", "pane id or name"), ("--stop", "stop a live pane first"), ("--model M", "launch with this model from now on (replaces the --model in its argv)")],
        output: "the launch: {\"name\",\"pid\",...}",
        example: "bird restart api --json",
        ask_first: true,
        run: |c| cmd_relaunch(c.args, c.json, false),
    },
    CommandDef {
        name: "config",
        aliases: &[],
        usage: &[
            "config [--json]",
            "config sounds|notifications|show_last_screen on|off",
            "config notify.url URL|off",
            "config notify.secret_file PATH",
            "config notify.events waiting,done,exited,notify",
            "config inbox.max_entries N",
            "config notify.hold_s|notify.agent_gap_s|notify.max_per_hour N",
            "config sound_events.done|sound_events.blocked|notification_events.done|notification_events.blocked on|off",
            "config tui.mouse|tui.ascii|tui.motion on|off",
            "config tui.leader C-]|C-b|C-a|... (a Ctrl key)",
            "config tui.attach rendered|passthrough",
            "config tui.labels words|shapes",
        ],
        purpose: "Show or change settings. Never prints the webhook secret.",
        args: &[("KEY VALUE", "one setting to change; with none, show all")],
        output: "{\"enabled\",\"sounds\",\"notifications\",...,\"notify\":{...,\"secret\":\"ok|...\"},\"inbox\":{\"enabled\",\"max_entries\"}}",
        example: "bird config --json",
        ask_first: false,
        run: |c| cmd_config(c.args, c.json),
    },
    CommandDef {
        name: "hook",
        aliases: &[],
        usage: &["hook <claude|codex>"],
        purpose: "Read one agent hook payload on stdin and report it to birdd. Prints nothing, exits 0. Called by the agent's hook config.",
        args: &[("<claude|codex>", "which agent sent the payload")],
        output: "nothing",
        example: "bird hook claude < payload.json",
        ask_first: false,
        run: |_| Err(usage("usage: bird hook <claude|codex> (reads one JSON payload on stdin)")),
    },
    CommandDef {
        name: "hooks",
        aliases: &[],
        usage: &[
            "hooks status [claude|codex|grok] [--json]",
            "hooks on|off <claude|codex|grok> [--dir PATH] [--json]",
            "hooks print|install|uninstall <claude|codex|grok> [--dir PATH]",
        ],
        purpose: "Agent hooks: off by default. on adds Bird's entries to the agent's own config (~/.claude/settings.json, ~/.codex/hooks.json, ~/.grok/hooks/bird.json) with a backup; off removes only Bird's entries. With hooks a finished turn is confirmed (done_by hook), not guessed from the screen. status shows health: off, ok, no_events_yet, partial, no_pane_matched, daemon_stopped.",
        args: &[
            ("status|on|off", "show, add, or remove Bird's hooks"),
            ("<claude|codex|grok>", "which agent"),
            ("--dir PATH", "the agent's config directory (default: $CLAUDE_CONFIG_DIR or ~/.claude, $CODEX_HOME or ~/.codex, $GROK_HOME or ~/.grok)"),
        ],
        output: "status: [{\"kind\",\"on\",\"health\",\"missing\",\"file\",\"last_event\",\"last_event_ms\"}]; on|off: {\"kind\",\"on\",\"changed\",\"file\",\"backup\"}",
        example: "bird hooks status --json",
        ask_first: true,
        run: |c| cmd_hooks(c.args, c.json),
    },
    CommandDef {
        name: "daemon",
        aliases: &[],
        usage: &["daemon start|stop|restart|status"],
        purpose: "Control birdd. stop and restart end every running agent: only when the user asked.",
        args: &[("start|stop|restart|status", "what to do")],
        output: "{\"daemon\",\"pid\"?,...}",
        example: "bird daemon status --json",
        ask_first: true,
        run: |c| cmd_daemon(c.args, c.json),
    },
    CommandDef {
        name: "tui",
        aliases: &["ui"],
        usage: &["tui"],
        purpose: "Open the birdd app for a person: agents with live state, a live preview, attach, every command with a form, the inbox, and every setting. Bare `birdd` in a terminal opens the same app. Needs a terminal; not for bots.",
        args: &[],
        output: "nothing (full-screen app; exit status 0 on quit)",
        example: "bird tui",
        ask_first: false,
        run: |c| cmd_tui(c.args),
    },
    CommandDef {
        name: "socket-path",
        aliases: &[],
        usage: &["socket-path"],
        purpose: "Print the daemon socket path.",
        args: &[],
        output: "text: the path",
        example: "bird socket-path",
        ask_first: false,
        run: |c| cmd_socket_path(c.args),
    },
    CommandDef {
        name: "help",
        aliases: &[],
        usage: &["help [<command>] [--json]", "help --agent"],
        purpose: "This help. --json lists every command with purpose, args, output, and an example; --agent prints AGENTS.md.",
        args: &[("<command>", "one command only"), ("--agent", "the full agent guide")],
        output: "{\"commands\":[{\"name\",\"aliases\",\"usage\",\"purpose\",\"args\":[{\"name\",\"about\"}],\"output\",\"example\",\"ask_first\"}],...}",
        example: "bird help inbox --json",
        ask_first: false,
        run: |c| cmd_help(c.args, c.json),
    },
];

pub(super) fn command_json(def: &CommandDef) -> Value {
    json!({
        "name": def.name,
        "aliases": def.aliases,
        "usage": def.usage.iter().map(|u| format!("bird {u}")).collect::<Vec<_>>(),
        "purpose": def.purpose,
        "args": def.args.iter().map(|(n, a)| json!({"name": n, "about": a})).collect::<Vec<_>>(),
        "output": def.output,
        "example": def.example,
        "ask_first": def.ask_first,
    })
}

pub(super) fn help_json() -> Value {
    json!({
        "program": "bird",
        "about": "Headless agent panes on this Mac. One-shot commands; add --json for one line of compact JSON.",
        "errors": {
            "shape": "{\"error\":{\"code\",\"message\"}} with exit status 1",
            "codes": ["busy", "waiting", "not_waiting", "not_found", "disabled", "unavailable", "invalid_request", "timeout", "harness_disabled", "name_taken", "invalid_name", "not_in_pane"],
        },
        "durations": "500ms, 25s, 2m; a bare number is seconds",
        "bot_flow": [
            "a webhook (or a poll) says something happened, with \"inbox\": N when the inbox is on",
            "bird inbox --since LAST --json",
            "bird answer NAME <number|label> --wait --until idle --json, or bird prompt NAME \"text\" --wait --until idle --json",
            "bird inbox ack N",
        ],
        "commands": COMMANDS.iter().map(command_json).collect::<Vec<_>>(),
    })
}

pub(super) fn command_text(def: &CommandDef) -> String {
    let mut lines: Vec<String> = def.usage.iter().map(|u| format!("bird {u}")).collect();
    if !def.aliases.is_empty() {
        lines.push(format!("aliases: {}", def.aliases.join(", ")));
    }
    lines.push(String::new());
    lines.push(def.purpose.to_string());
    if !def.args.is_empty() {
        lines.push(String::new());
        for (name, about) in def.args {
            lines.push(format!("  {name:<28} {about}"));
        }
    }
    lines.push(String::new());
    lines.push(format!("--json: {}", def.output));
    lines.push(format!("example: {}", def.example));
    if def.ask_first {
        lines.push("ask the user first: it changes or ends something".to_string());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_aliases_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for def in COMMANDS {
            for name in std::iter::once(&def.name).chain(def.aliases.iter()) {
                assert!(seen.insert(*name), "duplicate command name {name}");
            }
        }
    }

    #[test]
    fn every_entry_is_complete_and_its_usage_names_it() {
        for def in COMMANDS {
            assert!(!def.usage.is_empty() && !def.purpose.is_empty(), "{}", def.name);
            assert!(!def.output.is_empty() && def.example.starts_with("bird "), "{}", def.name);
            for u in def.usage {
                assert!(u.split_whitespace().next() == Some(def.name), "{}: {u}", def.name);
            }
            let example_cmd = def.example.split_whitespace().nth(1).unwrap();
            assert_eq!(find_command(example_cmd).map(|d| d.name), Some(def.name), "{}", def.example);
        }
    }

    /// The human help lists exactly the commands the table has.
    #[test]
    fn plain_help_lists_every_command_and_no_other() {
        let text = help_text();
        let mut listed = std::collections::BTreeSet::new();
        for line in text.lines() {
            let line = line.trim_start();
            if let Some(rest) = line.strip_prefix("bird ") {
                if let Some(word) = rest.split_whitespace().next() {
                    if word.starts_with(|c: char| c.is_ascii_lowercase())
                        && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
                    {
                        listed.insert(word.to_string());
                    }
                }
            }
        }
        let defined: std::collections::BTreeSet<String> = COMMANDS.iter().map(|d| d.name.to_string()).collect();
        assert_eq!(listed, defined);
    }

    #[test]
    fn help_json_lists_every_command_with_its_shape() {
        let v = help_json();
        let cmds = v["commands"].as_array().unwrap();
        assert_eq!(cmds.len(), COMMANDS.len());
        let inbox = cmds.iter().find(|c| c["name"] == "inbox").unwrap();
        assert!(inbox["usage"][0].as_str().unwrap().starts_with("bird inbox"));
        assert!(inbox["output"].as_str().unwrap().contains("\"latest\""));
        assert!(inbox["args"].as_array().unwrap().iter().any(|a| a["name"] == "--since N"));
        for key in ["name", "aliases", "usage", "purpose", "args", "output", "example", "ask_first"] {
            assert!(cmds.iter().all(|c| c.get(key).is_some()), "{key}");
        }
    }

    #[test]
    fn unknown_commands_are_refused_and_known_ones_reach_their_handler() {
        let err = dispatch(&["frobnicate".to_string()]).err().unwrap();
        assert_eq!(err.message, "unknown command");
        // `help` with a bad argument reaches cmd_help's own usage error.
        let err = dispatch(&["help".to_string(), "nope".to_string()]).err().unwrap();
        assert!(err.message.contains("unknown command: nope"), "{}", err.message);
        assert!(dispatch(&["help".to_string(), "inbox".to_string()]).is_ok());
        assert!(dispatch(&["help".to_string(), "rm".to_string()]).is_ok(), "aliases resolve");
    }
}
