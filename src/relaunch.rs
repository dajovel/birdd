//! How to start an agent pane again.
//!
//! `restart` runs the pane's original argv in its original cwd. `resume`
//! asks the agent to reopen its own conversation from the session id that
//! its hooks reported: `claude --resume ID`, `codex resume ID`,
//! `grok --resume ID`. Anything else, or a pane without a usable session id,
//! falls back to a clean restart.

/// Agents that can reopen a conversation by session id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Grok,
}

impl Agent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
        }
    }
}

/// Where the program sits in `argv`: 0, or past an `env K=V ...` prefix
/// (the Neovim float starts claude as `env CLAUDE_CODE_NO_FLICKER=0 claude`).
fn program_index(argv: &[String]) -> usize {
    let Some(first) = argv.first() else {
        return 0;
    };
    if first.rsplit('/').next() != Some("env") {
        return 0;
    }
    let mut index = 1;
    while argv.get(index).is_some_and(|a| a.contains('=') && !a.starts_with('-')) {
        index += 1;
    }
    index
}

/// The agent an argv starts, from the base name of its program (`argv[0]`,
/// or the first item after an `env K=V` prefix).
pub fn agent_of(argv: &[String]) -> Option<Agent> {
    let first = argv.get(program_index(argv))?;
    let base = first.rsplit('/').next().unwrap_or(first);
    match base {
        "claude" => Some(Agent::Claude),
        "codex" => Some(Agent::Codex),
        "grok" => Some(Agent::Grok),
        _ => None,
    }
}

/// A session id is passed as one argv item, never through a shell. It must
/// still look like an id, so it cannot be read as a flag.
pub fn session_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.')
}

/// The argv that resumes `session_id` with the same agent and flags, or
/// `None` when the agent is unknown or the id is missing or unusable.
pub fn resume_argv(argv: &[String], session_id: &str) -> Option<Vec<String>> {
    let agent = agent_of(argv)?;
    if !session_ok(session_id) {
        return None;
    }
    let at = program_index(argv);
    let rest = strip_resume(agent, &argv[at + 1..]);
    let mut out = argv[..=at].to_vec();
    match agent {
        Agent::Claude | Agent::Grok => {
            out.push("--resume".to_string());
            out.push(session_id.to_string());
        }
        Agent::Codex => {
            out.push("resume".to_string());
            out.push(session_id.to_string());
        }
    }
    out.extend(rest);
    Some(out)
}

/// Drop earlier resume or continue arguments, so a resumed pane does not
/// carry two of them.
fn strip_resume(agent: Agent, args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    if agent == Agent::Codex && args.first().map(String::as_str) == Some("resume") {
        index = 1;
        while index < args.len() {
            let arg = args[index].as_str();
            if arg == "--last" {
                index += 1;
            } else if !arg.starts_with('-') && session_ok(arg) {
                index += 1;
                break;
            } else {
                break;
            }
        }
    }
    while index < args.len() {
        let arg = args[index].as_str();
        let takes_value = match agent {
            Agent::Claude => matches!(arg, "--resume" | "-r" | "--session-id"),
            Agent::Grok => matches!(arg, "--resume" | "-r"),
            Agent::Codex => false,
        };
        let flag_only = match agent {
            Agent::Claude => matches!(arg, "--continue" | "-c"),
            _ => false,
        };
        if takes_value {
            index += 2;
            continue;
        }
        if flag_only || arg.starts_with("--resume=") || arg.starts_with("--session-id=") {
            index += 1;
            continue;
        }
        out.push(args[index].clone());
        index += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn each_agent_resumes_its_own_way() {
        assert_eq!(
            resume_argv(&v(&["claude", "--model", "opus"]), "abc-123"),
            Some(v(&["claude", "--resume", "abc-123", "--model", "opus"]))
        );
        assert_eq!(
            resume_argv(&v(&["/opt/bin/codex", "-m", "gpt"]), "0199a"),
            Some(v(&["/opt/bin/codex", "resume", "0199a", "-m", "gpt"]))
        );
        assert_eq!(
            resume_argv(&v(&["grok"]), "s1"),
            Some(v(&["grok", "--resume", "s1"]))
        );
    }

    #[test]
    fn old_resume_arguments_are_replaced() {
        assert_eq!(
            resume_argv(&v(&["claude", "--resume", "old", "-c", "--verbose"]), "new"),
            Some(v(&["claude", "--resume", "new", "--verbose"]))
        );
        assert_eq!(
            resume_argv(&v(&["claude", "--resume=old"]), "new"),
            Some(v(&["claude", "--resume", "new"]))
        );
        assert_eq!(
            resume_argv(&v(&["codex", "resume", "old", "-m", "x"]), "new"),
            Some(v(&["codex", "resume", "new", "-m", "x"]))
        );
        assert_eq!(
            resume_argv(&v(&["codex", "resume", "--last"]), "new"),
            Some(v(&["codex", "resume", "new"]))
        );
    }

    #[test]
    fn an_env_prefix_is_kept() {
        let argv = v(&["/usr/bin/env", "CLAUDE_CODE_NO_FLICKER=0", "claude", "--model", "x"]);
        assert_eq!(agent_of(&argv), Some(Agent::Claude));
        assert_eq!(
            resume_argv(&argv, "s9"),
            Some(v(&["/usr/bin/env", "CLAUDE_CODE_NO_FLICKER=0", "claude", "--resume", "s9", "--model", "x"]))
        );
        assert_eq!(agent_of(&v(&["env", "A=1"])), None);
        assert_eq!(agent_of(&v(&["env", "-i", "claude"])), None);
    }

    #[test]
    fn no_session_or_unknown_agent_means_no_resume() {
        assert_eq!(resume_argv(&v(&["claude"]), ""), None);
        assert_eq!(resume_argv(&v(&["claude"]), "--dangerous"), None);
        assert_eq!(resume_argv(&v(&["claude"]), "a b"), None);
        assert_eq!(resume_argv(&v(&["/bin/sh"]), "abc"), None);
        assert_eq!(resume_argv(&[], "abc"), None);
        assert_eq!(agent_of(&v(&["/usr/local/bin/grok"])), Some(Agent::Grok));
    }
}
