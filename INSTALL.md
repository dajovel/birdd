# Installing birdd

Step-by-step install for a fresh Mac (Apple Silicon, or Intel for the
prebuilt builds), written for a coding agent to follow. Run each block, then run its **Verify** block and
compare the output before going on. Stop and report to the user when a check
fails; do not improvise around it.

Rules for the agent:

- Do not install system software (Xcode tools, Rust, gh) without the user's
  explicit OK. Check, report what is missing, and ask.
- Use `$HOME`, never a literal home path.
- Never print or paste tokens. `gh auth status` is fine; `gh auth token` is not.
- Never overwrite an installed binary in place (see step 5).

The result: `bird` (CLI) and `birdd` (daemon) on PATH, in `$HOME/.local/bin`
(or Homebrew's `bin` for path A). Bird is off until `bird enable`.

## 0. Choose a path

There are three ways to get the two binaries. Ask the user which one they
want; with no preference, use B when a release exists, else C.

- **A. Homebrew**: `brew install dajovel/tap/birdd`. Needs Homebrew and the
  published tap. Then continue at step 7.
- **B. Download a build** from GitHub Releases (macOS arm64 or x86_64). No
  Rust needed. Then continue at step 6.
- **C. Build from source**: steps 1 to 6. Needs Rust and the Xcode command
  line tools.

### A. Homebrew

```sh
command -v brew && brew --version | head -1
brew install dajovel/tap/birdd
```

**Verify**

```sh
command -v bird birdd
bird help | head -1
```

Prints two paths in Homebrew's `bin` (`/opt/homebrew/bin` on Apple Silicon,
`/usr/local/bin` on Intel) and `bird — headless agent panes`. `No available
formula` or a failed tap means the tap is not published yet: use B or C.
Continue at step 7. Update with `brew upgrade birdd`; uninstall with `brew
uninstall birdd` (after `bird daemon stop`, ask first).

### B. Download a build

Each release has one archive per platform, `birdd-VERSION-macos-arm64.tar.gz`
and `birdd-VERSION-macos-x86_64.tar.gz`, each with a `.sha256` beside it, plus
`SHA256SUMS`. An archive holds one folder with `bird`, `birdd`, the licenses
and the docs. The builds are not notarized; files downloaded with `gh` or
`curl` are not quarantined, so macOS runs them. There is no Linux build:
birdd uses macOS-only APIs.

`gh` must be signed in (step 2).

```sh
command -v gh && gh --version | head -1
tag=$(gh release view --repo dajovel/birdd --json tagName --jq .tagName)
case "$(uname -m)" in
  arm64) platform=macos-arm64 ;;
  x86_64) platform=macos-x86_64 ;;
esac
dl=$(mktemp -d)
gh release download "$tag" --repo dajovel/birdd --dir "$dl" \
  --pattern "birdd-${tag#v}-$platform.tar.gz" --pattern "birdd-${tag#v}-$platform.tar.gz.sha256"
(cd "$dl" && shasum -a 256 -c "birdd-${tag#v}-$platform.tar.gz.sha256")
tar -xzf "$dl/birdd-${tag#v}-$platform.tar.gz" -C "$dl"
echo "$dl/birdd-${tag#v}-$platform"
```

Without `gh`, the same files are at
`https://github.com/dajovel/birdd/releases/download/TAG/birdd-VERSION-PLATFORM.tar.gz`
(and `.sha256`); `curl -fLO` them.

**Verify**: `shasum` prints `birdd-VERSION-PLATFORM.tar.gz: OK`, and the last
line is the extracted folder. `release not found` means nothing is published
yet: use C. A checksum that does not match: stop and tell the user.

Install from that folder with the copy-then-`mv` rule of step 5:

```sh
src="$dl/birdd-${tag#v}-$platform"
mkdir -p "$HOME/.local/bin"
for b in bird birdd; do
  cp "$src/$b" "$HOME/.local/bin/$b.new" &&
  chmod 755 "$HOME/.local/bin/$b.new" &&
  mv -f "$HOME/.local/bin/$b.new" "$HOME/.local/bin/$b"
done
"$HOME/.local/bin/bird" help | head -1; echo "rc=$?"
rm -rf "$dl"
```

**Verify**: prints `bird — headless agent panes` and `rc=0`. Continue at
step 6. To update, run B again with the new release (then see "Update" about
restarting the daemon).

### C. Build from source

Steps 1 to 6 below.

## 1. Prerequisites

```sh
uname -sm
xcode-select -p
command -v git
command -v cargo && cargo --version
command -v rustc && rustc --version
command -v gh && gh --version | head -1
```

**Verify**

- `uname -sm` prints `Darwin arm64`.
- `xcode-select -p` prints a path (for example `/Library/Developer/CommandLineTools`).
- `git`, `cargo`, `rustc`, and `gh` each print a path and a version.

**If something is missing**, tell the user and ask before installing:

| Missing | Install command (only with the user's OK) |
|---|---|
| Xcode command line tools | `xcode-select --install` (opens a dialog the user must accept) |
| Rust (`cargo`, `rustc`) | `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \| sh -s -- -y`, then `source "$HOME/.cargo/env"` |
| GitHub CLI | `brew install gh` (needs Homebrew) |

## 2. GitHub access

`gh` clones the repository (and downloads releases for path B). The
repository is public, but `gh` must still be signed in.

```sh
gh auth status
```

**Verify**: the output says `Logged in to github.com`. If not, ask the user to
run `gh auth login` themselves (it is interactive); do not handle their
credentials.

```sh
gh repo view dajovel/birdd --json name,visibility
```

**Verify**: prints `{"name":"birdd","visibility":"PUBLIC"}`. An error here
means this account has no access; stop and tell the user.

## 3. Clone

```sh
mkdir -p "$HOME/src"
gh repo clone dajovel/birdd "$HOME/src/birdd"
cd "$HOME/src/birdd"
```

**Verify**

```sh
git -C "$HOME/src/birdd" branch --show-current
ls "$HOME/src/birdd/Cargo.toml"
```

Prints `main` and the path to `Cargo.toml`.

## 4. Build

```sh
cd "$HOME/src/birdd"
cargo build --release
```

**Verify**

```sh
ls -l "$HOME/src/birdd/target/release/bird" "$HOME/src/birdd/target/release/birdd"
"$HOME/src/birdd/target/release/bird" help | head -1
```

Both files exist, and the second line prints `bird — headless agent panes`.

Optional, slower: `cargo test` runs the unit and integration tests. They use
temporary directories and do not touch the user's Bird config.

## 5. Install into `$HOME/.local/bin`

macOS kills a signed binary that was overwritten in place (it then exits with
code 137 at launch). Always copy to a temporary file in the same directory and
`mv` it over the old one, which gives it a new inode.

```sh
mkdir -p "$HOME/.local/bin"
for b in bird birdd; do
  cp "$HOME/src/birdd/target/release/$b" "$HOME/.local/bin/$b.new" &&
  chmod 755 "$HOME/.local/bin/$b.new" &&
  mv -f "$HOME/.local/bin/$b.new" "$HOME/.local/bin/$b"
done
```

`bird` starts the `birdd` that sits next to it, so keep both in the same
directory.

**Verify**

```sh
"$HOME/.local/bin/bird" help | head -1; echo "rc=$?"
```

Prints `bird — headless agent panes` and `rc=0`. An `rc` of 137 (or `Killed:
9`) means a binary was overwritten in place: redo this step.

## 6. PATH

```sh
command -v bird
```

**Verify**: prints `$HOME/.local/bin/bird` (expanded). If it prints nothing or
another path, add the directory for zsh and reload:

```sh
grep -qs 'HOME/.local/bin' "$HOME/.zshrc" || echo 'export PATH="$HOME/.local/bin:$PATH"' >> "$HOME/.zshrc"
export PATH="$HOME/.local/bin:$PATH"
command -v bird
```

Tell the user that apps started from the Dock (a GUI Neovim, for example) may
not see this PATH until they log out and back in.

## 7. Enable and start

Bird does nothing until it is enabled. Ask the user before enabling it.

```sh
bird enable
bird daemon start
bird status
```

**Verify**: `bird status` prints

```
enabled: true
daemon: running
pid: <a number>
socket: <path>/bird/bird.sock
```

A quick end-to-end check (starts and removes one throwaway pane):

```sh
bird run install-check -- /bin/sh -c 'echo bird-ok; sleep 30'
sleep 1
bird read install-check | grep bird-ok
bird stop install-check
bird remove install-check
```

**Verify**: the `grep` prints `bird-ok`.

The person can now open the app by typing `birdd` in their terminal (or
`bird tui`); `q` quits it and stops nothing. An agent following this guide
does not open it: it needs an interactive terminal.

## 8. Optional: start birdd at login (launchd)

Only when the user asks for it. This writes a LaunchAgent that runs
`bird daemon start` once at login (it does nothing while Bird is disabled).

```sh
mkdir -p "$HOME/Library/LaunchAgents"
cat > "$HOME/Library/LaunchAgents/local.birdd.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>local.birdd</string>
  <key>ProgramArguments</key>
  <array>
    <string>$HOME/.local/bin/bird</string>
    <string>daemon</string>
    <string>start</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><false/>
</dict>
</plist>
EOF
plutil -lint "$HOME/Library/LaunchAgents/local.birdd.plist"
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/local.birdd.plist"
```

**Verify**

```sh
launchctl print "gui/$(id -u)/local.birdd" | grep -E 'state|last exit code'
bird status
```

`plutil` says `OK`, the job is listed (`last exit code = 0`), and `bird status`
says `daemon: running`.

To remove it: `launchctl bootout "gui/$(id -u)/local.birdd"` and delete the
plist.

## 8b. Optional: webhook notifications

birdd can POST to a webhook when an agent waits for an answer, finishes, or
exits (see "Notifications" in AGENTS.md). It is off by default and stays off
until the last step, `bird notify on`. It needs a URL and a secret. The
secret is the user's: **ask the user to run the next block themselves** (it
prompts for the secret without echoing it and keeps it out of shell history).
Never ask for the secret in chat and never print it.

```sh
mkdir -p "$HOME/.config/birdd" && chmod 700 "$HOME/.config/birdd"
( umask 077; read -rs "s?Webhook secret: "; echo; printf '%s\n' "$s" > "$HOME/.config/birdd/webhook-secret" )
chmod 600 "$HOME/.config/birdd/webhook-secret"
```

Then set the URL (the user gives it):

```sh
bird config notify.url 'https://<the webhook URL>'
```

**Verify**

```sh
stat -f '%Lp' "$HOME/.config/birdd/webhook-secret"
bird notify status
bird notify test --json
```

Prints `600`, then `url: set` and `secret: ok` (with `notify: off`), then
`{"sent":true,"status":200,"enabled":false}` (any 2xx). The test is sent even
while notify is off.
`secret` other than `ok` (`missing`, `too_open`, `not_owned`, `empty`) means
nothing will be sent: fix the file (`chmod 600`). birdd reads the settings at
send time, but a running birdd from before this version must be restarted
(`bird daemon restart`, ask first) to send at all.

**Turn it on** (the last step):

```sh
bird notify on
```

Prints `notify: on`. It refuses, and stays off, if the URL is not set or the
secret is not `ok`. `bird status` now shows `notify: on`. To turn it off
again, keeping the URL and the secret file: `bird notify off`.

## 8c. Optional: the inbox

birdd can keep a local, numbered record of what happened (agents waiting
with their question, done, exited, `bird notify` notes), so a bot reads it
with `bird inbox --since N --json` after a wake-up (see "Inbox" in
AGENTS.md). It is off by default and independent of webhook notify. Turn it
on only when the user asks:

```sh
bird inbox on
```

**Verify**

```sh
bird status | grep inbox
bird inbox status --json
ls -ld "${XDG_DATA_HOME:-$HOME/.local/share}/bird/inbox" 2>/dev/null
```

Prints `inbox: on`, then `{"enabled":true,...}`. The directory appears with
the first entry, mode `drwx------`. A running birdd from before this version
records nothing until it is restarted (`bird daemon restart`, ask first).
To stop recording, keeping what is there: `bird inbox off`. `bird remove NAME` deletes that
agent's entries; `bird inbox clear` deletes them all (ask first).

## 8d. Optional: harnesses (which agents the new-agent menu offers)

The new-agent menu and `bird new` offer grok, claude, and codex by default.
To add or hide one, see "Harnesses" in AGENTS.md, for example:

```sh
bird harness add cursor --command agent --shell bash --label Cursor
bird harness disable codex
bird harness list
```

**Verify**: `bird harness list --enabled --json` lists what the menu will
show; `stat -f '%Lp' "${XDG_CONFIG_HOME:-$HOME/.config}/bird/harnesses.json"`
prints `600` once anything was changed. Only change the list when the user
asks.

## 9. Neovim integration (optional)

The Neovim front end (the birdd float, `:BirdEnable`, `:BirdStatus`) lives in
the `nvim-config` repository, under `lua/bird/`. It calls
the `bird` CLI, so `bird` must be on Neovim's PATH (step 6). With that config
installed:

```vim
:BirdEnable
:BirdStatus
```

**Verify**: `:BirdStatus` shows `enabled: true` and the pane list. Do not
change the user's Neovim config without asking.

## Update

Homebrew (path A): `brew upgrade birdd`. A downloaded build (path B): run B
again. From source (path C):

```sh
cd "$HOME/src/birdd"
git status --short            # must be empty; stop if the user has local changes
git pull --ff-only
cargo build --release
for b in bird birdd; do
  cp "target/release/$b" "$HOME/.local/bin/$b.new" &&
  chmod 755 "$HOME/.local/bin/$b.new" &&
  mv -f "$HOME/.local/bin/$b.new" "$HOME/.local/bin/$b"
done
bird help | head -1
bird status
```

**Verify**: `bird help` runs (rc 0). If `bird status` shows an `update:` line,
the running birdd is older than the binary on disk. `bird daemon restart`
loads the new one, but it stops every running agent and starts them again
(resuming their conversations where it can), so ask the user first.

## Uninstall

```sh
bird daemon stop
launchctl bootout "gui/$(id -u)/local.birdd" 2>/dev/null
rm -f "$HOME/Library/LaunchAgents/local.birdd.plist"
rm -f "$HOME/.local/bin/bird" "$HOME/.local/bin/birdd"   # paths B and C
brew uninstall birdd 2>/dev/null                           # path A
```

`bird daemon stop` ends every running agent pane; ask first if any are live
(`bird list`). Settings and the remembered pane list stay in
`${XDG_CONFIG_HOME:-$HOME/.config}/bird` and
`${XDG_DATA_HOME:-$HOME/.local/share}/bird`; delete those only if the user asks.

**Verify**: `command -v bird` prints nothing.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `bird` exits with code 137 or `Killed: 9` right away | The binary was overwritten in place and macOS rejects it. Reinstall with the copy-then-`mv` loop from step 5. |
| `bird status` says `enabled: false` | Bird is off by default. Run `bird enable` (with the user's OK). |
| `bird status` says `daemon: stopped` | Run `bird daemon start`, then `bird status` again. |
| `bird status` shows an `update:` line | The running birdd is older than the one on disk. `bird daemon restart` (ask first: agents restart). |
| `bird notify on` refused, or `bird notify test` fails: secret file | `bird notify status` shows `secret`. Create it (step 8b) or `chmod 600` it. |
| `bird notify test` fails: http 4xx | The URL or the secret is wrong; the webhook refused it. |
| macOS says `bird` "cannot be opened because the developer cannot be verified" | The archive was downloaded with a browser, which quarantines it. Use `gh release download` or `curl` (path B), or, with the user's OK, `xattr -d com.apple.quarantine` on the two binaries. |
| `gh release view` says `release not found` | No build is published yet. Build from source (path C). |
| `command not found: bird` | `$HOME/.local/bin` is not on PATH (step 6). |
| `cargo` not found right after installing Rust | `source "$HOME/.cargo/env"` or open a new shell. |
| A pane looks stuck or wrong | `bird list`, then `bird read <name>`. Never send Escape to a pane unless the user asked for it. |
