//! Allowlisted hook payloads for Claude Code, Codex, and Grok.
//!
//! Only the event name, session id, cwd, notification type, and tool name
//! are kept. Prompt text and tool input are dropped before the value is
//! stored, spooled, logged, or forwarded.
//!
//! The agents name the same fields differently: Claude and Codex use
//! snake_case keys and PascalCase event names; Grok sends camelCase keys
//! (`hookEventName`, `sessionId`, `toolName`, `notificationType`) with its
//! own snake_case event names (`pre_tool_use`), and Claude's
//! `hook_event_name` alongside; Codex's legacy notify sends kebab-case
//! (`thread-id`). Every report carries the PascalCase event name.

use crate::activity::Effect;
use serde_json::Value;

pub const MAX_HOOK_BYTES: usize = 64 * 1024;

const EVENT_KEYS: &[&str] = &["hook_event_name", "hookEventName", "event", "type"];
const SESSION_KEYS: &[&str] = &["session_id", "sessionId", "thread_id", "thread-id", "threadId"];
const NOTIFICATION_KEYS: &[&str] = &["notification_type", "notificationType"];
const TOOL_KEYS: &[&str] = &["tool_name", "toolName"];
/// Conservatively treat every configured subagent marker as a child.
/// Type-only markers are intentionally included, even though a custom
/// main-agent session can also carry agent_type: avoid a false main done.
const SUBAGENT_KEYS: &[&str] = &["agent_id", "agent_type", "agentId", "agentType", "subagentType"];
/// The events that end a turn. From a subagent they end its own, not the
/// main agent's.
const TURN_ENDS: &[&str] = &["Stop", "StopFailure", "StopCancelled", "Interrupt"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub kind: String,
    pub event: String,
    pub session_id: String,
    pub cwd: String,
    pub notification_type: String,
    pub tool_name: String,
}

pub fn parse_allowlisted(kind: &str, bytes: &[u8]) -> Option<Report> {
    if !matches!(kind, "claude" | "codex" | "grok") {
        return None;
    }
    if bytes.is_empty() || bytes.len() > MAX_HOOK_BYTES {
        return None;
    }
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let mut event = pascal_case(&first_str(&value, EVENT_KEYS));
    if event.is_empty() {
        return None;
    }
    // A turn's end that names a subagent is not the main agent's.
    if TURN_ENDS.contains(&event.as_str()) && !first_str(&value, SUBAGENT_KEYS).is_empty() {
        event = "SubagentStop".to_string();
    }
    // Grok also fires an observe-only Stop as the session closes (reason
    // channel_closed or shutdown); a turn that completed says end_turn.
    if kind == "grok" && event == "Stop" && matches!(first_str(&value, &["reason"]).as_str(), "channel_closed" | "shutdown") {
        event = "SessionClosingStop".to_string();
    }
    Some(Report {
        kind: kind.to_string(),
        event: clip(&event, 64),
        session_id: clip(&first_str(&value, SESSION_KEYS), 256),
        cwd: clip(&first_str(&value, &["cwd"]), 1024),
        notification_type: clip(&first_str(&value, NOTIFICATION_KEYS), 64),
        tool_name: clip(&first_str(&value, TOOL_KEYS), 128),
    })
}

/// The PascalCase event name for Grok's snake_case (`stop_cancelled`) or a
/// camelCase (`stopCancelled`) one: `StopCancelled`. Other names, such as
/// PascalCase ones and Codex's kebab-case notify types, are kept as sent.
fn pascal_case(name: &str) -> String {
    let camel = name.starts_with(|c: char| c.is_ascii_lowercase()) && name.chars().all(|c| c.is_ascii_alphanumeric());
    if !camel && !name.contains('_') {
        return name.to_string();
    }
    name.split('_')
        .filter_map(|part| {
            let mut chars = part.chars();
            chars.next().map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
        })
        .collect()
}

pub fn effect(report: &Report) -> Option<Effect> {
    let event = report.event.as_str();
    match event {
        "SessionStart" => Some(Effect::SessionStart {
            session_id: report.session_id.clone(),
            cwd: report.cwd.clone(),
        }),
        "UserPromptSubmit" => Some(Effect::PromptSubmitted),
        // Only a pre-tool call that waits on the user blocks. After the
        // tool runs, the user has answered, so the agent is working again.
        "PreToolUse" => {
            if waits_on_user_tool(&report.tool_name) {
                Some(Effect::Blocked)
            } else {
                Some(Effect::ToolWorking)
            }
        }
        "PostToolUse" | "PostToolUseFailure" | "PostToolBatch" => Some(Effect::ToolWorking),
        // A permission prompt, or an MCP server asking the user (Claude).
        "PermissionRequest" | "Elicitation" => Some(Effect::Blocked),
        // A denial, or the user's answer to an MCP request: the agent
        // carries on.
        "PermissionDenied" | "ElicitationResult" => Some(Effect::ToolWorking),
        "Notification" => {
            if waits_on_user_notification(&report.notification_type) {
                Some(Effect::Blocked)
            } else {
                None
            }
        }
        // The turn is over: it completed (Stop), Grok cancelled it
        // (StopCancelled replaces Stop after an interrupt, a declined
        // permission prompt, max turns, or a bail-out), or the user
        // interrupted Codex's main thread (Interrupt).
        "Stop" | "StopCancelled" | "Interrupt" => Some(Effect::TurnEnded),
        // An API error ended the turn: over, but not a completion.
        "StopFailure" => Some(Effect::IdleInferred),
        "agent-turn-complete" if report.kind == "codex" => Some(Effect::TurnEnded),
        "approval-requested" if report.kind == "codex" => Some(Effect::Blocked),
        "SessionEnd" => Some(Effect::SessionEnd),
        // Observed only: subagents, teammates, compaction, model requests,
        // Grok's Stop as the session closes, and Claude's long tail (Setup,
        // TaskCompleted, CwdChanged, ...). Never the main turn's end.
        _ => None,
    }
}

/// Tools whose pre-call means the agent is waiting for the user. Exact names.
fn waits_on_user_tool(name: &str) -> bool {
    matches!(name, "AskUserQuestion" | "ExitPlanMode")
}

/// Notification types that mean the agent is waiting for the user. Exact
/// names. Others (idle_prompt, agent_completed, auth_success, ...) say
/// nothing about the turn: `idle_prompt` alone is no `done`.
fn waits_on_user_notification(kind: &str) -> bool {
    matches!(
        kind,
        "permission_prompt" | "elicitation_dialog" | "elicitation" | "elicitation_url_dialog" | "agent_needs_input"
    )
}

/// The first non-empty string under one of `keys`.
fn first_str(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| value.get(*key).and_then(|v| v.as_str()))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{apply_hook, Activity, Effect, Status};

    #[test]
    fn prompt_text_and_tool_input_are_dropped() {
        let raw = br#"{"hook_event_name":"UserPromptSubmit","session_id":"s","cwd":"/tmp","prompt":"CANARYHOOKPROMPT","tool_input":{"command":"CANARYHOOKPROMPT"},"pid":4242}"#;
        let report = parse_allowlisted("claude", raw).unwrap();
        let encoded = format!("{report:?}");
        assert!(!encoded.contains("CANARYHOOKPROMPT"));
        assert_eq!(report.event, "UserPromptSubmit");
        assert_eq!(report.session_id, "s");
        assert_eq!(report.cwd, "/tmp");
        assert!(effect(&report).is_some());
    }

    #[test]
    fn mapping_covers_claude_and_codex() {
        let cases = [
            ("claude", r#"{"hook_event_name":"SessionStart","session_id":"s","cwd":"/work"}"#, "idle"),
            ("claude", r#"{"hook_event_name":"UserPromptSubmit"}"#, "working"),
            ("claude", r#"{"hook_event_name":"PreToolUse","tool_name":"Bash"}"#, "working"),
            ("claude", r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion"}"#, "blocked"),
            ("claude", r#"{"hook_event_name":"PostToolUse","tool_name":"AskUserQuestion"}"#, "working"),
            ("claude", r#"{"hook_event_name":"PostToolUseFailure","tool_name":"AskUserQuestion"}"#, "working"),
            ("claude", r#"{"hook_event_name":"PreToolUse","tool_name":"mcp__audit__permission_report"}"#, "working"),
            ("claude", r#"{"hook_event_name":"PostToolUse","tool_name":"permission"}"#, "working"),
            ("claude", r#"{"hook_event_name":"PermissionDenied","tool_name":"Bash"}"#, "working"),
            ("claude", r#"{"hook_event_name":"Notification","notification_type":"elicitation_dialog"}"#, "blocked"),
            ("claude", r#"{"hook_event_name":"Notification","notification_type":"permissions_changed"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#, "blocked"),
            ("claude", r#"{"hook_event_name":"Notification","notification_type":"permission_prompt"}"#, "blocked"),
            ("claude", r#"{"hook_event_name":"Stop"}"#, "turn"),
            ("claude", r#"{"hook_event_name":"Stop","agent_id":"child"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"StopFailure"}"#, "inferred"),
            ("claude", r#"{"hook_event_name":"Notification","notification_type":"idle_prompt"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"SubagentStop"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"SessionEnd"}"#, "end"),
            ("claude", r#"{"hook_event_name":"NotARealEvent"}"#, "ignore"),
            ("codex", r#"{"type":"agent-turn-complete","thread-id":"thr"}"#, "turn"),
            ("codex", r#"{"hook_event_name":"PermissionRequest"}"#, "blocked"),
            ("other", r#"{"hook_event_name":"Stop"}"#, "drop"),
        ];
        for (kind, raw, expect) in cases {
            let parsed = parse_allowlisted(kind, raw.as_bytes());
            if expect == "drop" {
                assert!(parsed.is_none(), "{kind}");
                continue;
            }
            let report = parsed.unwrap();
            let got = effect(&report);
            match expect {
                "ignore" => assert!(got.is_none(), "{raw}"),
                "working" => assert!(matches!(got, Some(Effect::ToolWorking) | Some(Effect::PromptSubmitted)), "{raw}"),
                "blocked" => assert!(matches!(got, Some(Effect::Blocked)), "{raw}"),
                "turn" => assert!(matches!(got, Some(Effect::TurnEnded)), "{raw}"),
                "inferred" => assert!(matches!(got, Some(Effect::IdleInferred)), "{raw}"),
                "end" => assert!(matches!(got, Some(Effect::SessionEnd)), "{raw}"),
                "idle" => {
                    let mut state = Status::new();
                    apply_hook(&mut state, got.unwrap());
                    assert_eq!(state.activity, Activity::Idle);
                    assert_eq!(state.completion_id, 0);
                    assert_eq!(state.session_id, "s");
                }
                _ => panic!("unknown expect"),
            }
        }
    }

    /// What one payload does: `drop` (not parsed), `ignore` (no effect),
    /// or the effect's name.
    fn outcome(kind: &str, raw: &str) -> &'static str {
        let Some(report) = parse_allowlisted(kind, raw.as_bytes()) else {
            return "drop";
        };
        match effect(&report) {
            None => "ignore",
            Some(Effect::SessionStart { .. }) => "start",
            Some(Effect::PromptSubmitted) => "prompt",
            Some(Effect::ToolWorking) => "working",
            Some(Effect::Blocked) => "blocked",
            Some(Effect::TurnEnded) => "turn",
            Some(Effect::IdleInferred) => "inferred",
            Some(Effect::SessionEnd) => "end",
        }
    }

    /// Grok sends camelCase keys, and its own snake_case event names in
    /// `hookEventName`: they map like Claude's. A turn's end that names a
    /// subagent (`subagentType`) is not the main agent's, the observe-only
    /// Stop at session end is no turn's end, and StopCancelled (instead of
    /// Stop after an interrupt or a declined prompt) ends the turn.
    #[test]
    fn grok_camel_case_payloads_parse_and_map() {
        let start = parse_allowlisted("grok", br#"{"hookEventName":"session_start","sessionId":"g-1","cwd":"/w"}"#).unwrap();
        assert_eq!((start.event.as_str(), start.session_id.as_str(), start.cwd.as_str()), ("SessionStart", "g-1", "/w"));
        let tool = br#"{"hookEventName":"pre_tool_use","sessionId":"g-1","toolName":"run_terminal_command","toolInput":{"command":"CANARYHOOKPROMPT"}}"#;
        let tool = parse_allowlisted("grok", tool).unwrap();
        assert_eq!((tool.event.as_str(), tool.tool_name.as_str()), ("PreToolUse", "run_terminal_command"));
        assert!(!format!("{tool:?}").contains("CANARYHOOKPROMPT"));
        let note = parse_allowlisted("grok", br#"{"hookEventName":"notification","notificationType":"permission_prompt"}"#).unwrap();
        assert_eq!((note.event.as_str(), note.notification_type.as_str()), ("Notification", "permission_prompt"));
        let cases = [
            (r#"{"hookEventName":"session_start","sessionId":"g-1"}"#, "start"),
            (r#"{"hookEventName":"user_prompt_submit","sessionId":"g-1","prompt":"x"}"#, "prompt"),
            (r#"{"hookEventName":"pre_tool_use","toolName":"run_terminal_command"}"#, "working"),
            (r#"{"hookEventName":"post_tool_use","toolName":"read_file"}"#, "working"),
            (r#"{"hookEventName":"post_tool_use_failure","toolName":"read_file"}"#, "working"),
            (r#"{"hookEventName":"permission_denied","toolName":"run_terminal_command"}"#, "working"),
            (r#"{"hookEventName":"notification","notificationType":"permission_prompt"}"#, "blocked"),
            (r#"{"hookEventName":"notification","notificationType":"idle_prompt"}"#, "ignore"),
            (r#"{"hookEventName":"stop","reason":"end_turn"}"#, "turn"),
            (r#"{"hookEventName":"stop","reason":"end_turn","subagentType":"explore"}"#, "ignore"),
            (r#"{"hookEventName":"stop","reason":"channel_closed"}"#, "ignore"),
            (r#"{"hookEventName":"stop","reason":"shutdown"}"#, "ignore"),
            (r#"{"hookEventName":"stop_cancelled","reason":"user_interrupt","cancelledBy":"user"}"#, "turn"),
            (r#"{"hookEventName":"stop_cancelled","reason":"permission_rejected"}"#, "turn"),
            (r#"{"hookEventName":"stop_cancelled","reason":"max_turns","subagentType":"explore"}"#, "ignore"),
            (r#"{"hookEventName":"stop_failure"}"#, "inferred"),
            (r#"{"hookEventName":"stop_failure","subagentType":"explore"}"#, "ignore"),
            (r#"{"hookEventName":"subagent_start","subagentType":"explore"}"#, "ignore"),
            (r#"{"hookEventName":"subagent_stop","subagentType":"explore"}"#, "ignore"),
            (r#"{"hookEventName":"pre_compact"}"#, "ignore"),
            (r#"{"hookEventName":"post_compact"}"#, "ignore"),
            (r#"{"hookEventName":"session_end"}"#, "end"),
            // A camelCase event name is read the same way.
            (r#"{"hookEventName":"stopCancelled"}"#, "turn"),
        ];
        for (raw, want) in cases {
            assert_eq!(outcome("grok", raw), want, "{raw}");
        }
    }

    /// Grok also sends `hook_event_name` with Claude's PascalCase name next
    /// to its own snake_case `hookEventName`: the pair reads the same.
    #[test]
    fn grok_dual_key_payloads_read_the_same() {
        let raw = br#"{"hookEventName":"pre_tool_use","hook_event_name":"PreToolUse","sessionId":"abc-123","toolName":"run_terminal_command","toolInput":{"command":"npm test"},"cwd":"/w","workspaceRoot":"/w","permissionMode":"default"}"#;
        let report = parse_allowlisted("grok", raw).unwrap();
        assert_eq!(
            (report.event.as_str(), report.session_id.as_str(), report.tool_name.as_str(), report.cwd.as_str()),
            ("PreToolUse", "abc-123", "run_terminal_command", "/w")
        );
        assert!(!format!("{report:?}").contains("npm test"));
        assert_eq!(outcome("grok", r#"{"hook_event_name":"StopCancelled","hookEventName":"stop_cancelled","reason":"user_interrupt"}"#), "turn");
        assert_eq!(outcome("grok", r#"{"hook_event_name":"Stop","hookEventName":"stop","reason":"shutdown"}"#), "ignore");
        assert_eq!(outcome("grok", r#"{"hook_event_name":"Notification","hookEventName":"notification","notificationType":"permission_prompt"}"#), "blocked");
    }

    /// The events each agent documents that end a turn or wait on the user:
    /// Codex Interrupt ends the turn (main thread only), Claude's MCP
    /// elicitation waits and its result answers, StopFailure ends the turn
    /// without a completion, and the Notification types that need input
    /// block. Type-only markers are conservatively treated as subagents.
    #[test]
    fn turn_ends_and_waits_each_agent_documents_map() {
        let cases = [
            ("codex", r#"{"hook_event_name":"Interrupt","session_id":"thr","turn_id":"t1"}"#, "turn"),
            ("codex", r#"{"hook_event_name":"Interrupt","session_id":"thr","agent_id":"sub"}"#, "ignore"),
            ("codex", r#"{"hook_event_name":"Stop","session_id":"thr"}"#, "turn"),
            ("codex", r#"{"hook_event_name":"PreModelRequest","session_id":"thr"}"#, "ignore"),
            ("codex", r#"{"hook_event_name":"PostModelRequest","session_id":"thr"}"#, "ignore"),
            ("codex", r#"{"type":"approval-requested","thread-id":"thr"}"#, "blocked"),
            ("claude", r#"{"hook_event_name":"Elicitation","session_id":"s"}"#, "blocked"),
            ("claude", r#"{"hook_event_name":"ElicitationResult","session_id":"s"}"#, "working"),
            ("claude", r#"{"hook_event_name":"Notification","notification_type":"agent_needs_input"}"#, "blocked"),
            ("claude", r#"{"hook_event_name":"Notification","notification_type":"elicitation_url_dialog"}"#, "blocked"),
            ("claude", r#"{"hook_event_name":"Notification","notification_type":"agent_completed"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"Notification","notification_type":"auth_success"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"StopFailure","session_id":"s"}"#, "inferred"),
            ("claude", r#"{"hook_event_name":"StopFailure","agent_id":"child"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"Stop","agent_type":"custom-agent"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"Stop","agent_id":"child","agent_type":"Explore"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"PostToolBatch"}"#, "working"),
            ("claude", r#"{"hook_event_name":"CwdChanged","cwd":"/elsewhere"}"#, "ignore"),
            ("claude", r#"{"hook_event_name":"TaskCompleted"}"#, "ignore"),
        ];
        for (kind, raw, want) in cases {
            assert_eq!(outcome(kind, raw), want, "{kind} {raw}");
        }
        // StopFailure and StopCancelled leave the agent not working.
        for raw in [r#"{"hook_event_name":"StopFailure"}"#, r#"{"hookEventName":"stop_cancelled"}"#] {
            let mut state = Status::new();
            apply_hook(&mut state, Effect::ToolWorking);
            apply_hook(&mut state, effect(&parse_allowlisted("grok", raw.as_bytes()).unwrap()).unwrap());
            assert!(matches!(state.activity, Activity::Idle | Activity::Done), "{raw}: {:?}", state.activity);
        }
    }

    /// Every agent's keys for the session id, tool name, and notification
    /// type are read; an empty value does not hide a later key.
    #[test]
    fn field_aliases_are_read() {
        for key in ["session_id", "sessionId", "thread_id", "thread-id", "threadId"] {
            let raw = format!(r#"{{"hook_event_name":"Stop","{key}":"S1"}}"#);
            assert_eq!(parse_allowlisted("codex", raw.as_bytes()).unwrap().session_id, "S1", "{key}");
        }
        for key in ["tool_name", "toolName"] {
            let raw = format!(r#"{{"hook_event_name":"PreToolUse","{key}":"AskUserQuestion"}}"#);
            let report = parse_allowlisted("claude", raw.as_bytes()).unwrap();
            assert_eq!((report.tool_name.as_str(), outcome("claude", &raw)), ("AskUserQuestion", "blocked"), "{key}");
        }
        for key in ["notification_type", "notificationType"] {
            let raw = format!(r#"{{"hook_event_name":"Notification","{key}":"permission_prompt"}}"#);
            assert_eq!(outcome("grok", &raw), "blocked", "{key}");
        }
        let raw = br#"{"hook_event_name":"","hookEventName":"stop","session_id":"","sessionId":"S2"}"#;
        let report = parse_allowlisted("grok", raw).unwrap();
        assert_eq!((report.event.as_str(), report.session_id.as_str()), ("Stop", "S2"));
    }

    /// `bird hook` forwards the parsed event, and the daemon (and the spool)
    /// parse it again: a normalized report reads back the same.
    #[test]
    fn a_normalized_report_parses_back_the_same() {
        let payloads = [
            ("grok", r#"{"hookEventName":"stop_cancelled","sessionId":"g"}"#),
            ("grok", r#"{"hookEventName":"stop","subagentType":"explore"}"#),
            ("grok", r#"{"hookEventName":"notification","notificationType":"permission_prompt","sessionId":"g"}"#),
            ("codex", r#"{"hook_event_name":"Interrupt","session_id":"thr"}"#),
            ("codex", r#"{"type":"agent-turn-complete","thread-id":"thr"}"#),
            ("claude", r#"{"hook_event_name":"Elicitation","session_id":"s"}"#),
        ];
        for (kind, raw) in payloads {
            let first = parse_allowlisted(kind, raw.as_bytes()).unwrap();
            let again = serde_json::json!({
                "hook_event_name": first.event,
                "session_id": first.session_id,
                "cwd": first.cwd,
                "notification_type": first.notification_type,
                "tool_name": first.tool_name,
                "type": first.event,
            });
            let second = parse_allowlisted(kind, again.to_string().as_bytes()).unwrap();
            assert_eq!(first, second, "{raw}");
            assert_eq!(effect(&first), effect(&second), "{raw}");
        }
    }

    /// Every event `bird hooks on` subscribes either changes the state or
    /// is observed only: no turn's end or wait is installed and then
    /// dropped for want of an effect.
    #[test]
    fn every_installed_event_is_mapped_or_observed_only() {
        const OBSERVED: &[&str] = &[
            "SubagentStart", "SubagentStop", "TeammateIdle", "PreCompact", "PostCompact",
            "PreModelRequest", "PostModelRequest", "Setup", "MessageDisplay", "TaskCreated",
            "TaskCompleted", "InstructionsLoaded", "ConfigChange", "CwdChanged", "DirectoryAdded",
            "FileChanged", "WorktreeCreate", "WorktreeRemove", "PreModelSwitch", "PostModelSwitch",
            "UserPromptExpansion", "PreSkillShellCommand",
        ];
        for kind in crate::hookcfg::KINDS {
            for event in crate::hookcfg::events_for(kind).unwrap() {
                let raw = format!(r#"{{"hook_event_name":"{event}","notification_type":"permission_prompt","tool_name":"Bash"}}"#);
                let got = outcome(kind, &raw);
                assert_ne!(got, "drop", "{kind} {event}");
                assert_eq!(got == "ignore", OBSERVED.contains(event), "{kind} {event}: {got}");
            }
        }
    }
    #[test]
    fn session_closing_stop_reason_is_grok_specific() {
        for reason in ["channel_closed", "shutdown"] {
            let raw = format!(r#"{{"hook_event_name":"Stop","reason":"{reason}"}}"#);
            assert_eq!(outcome("grok", &raw), "ignore");
            for kind in ["claude", "codex"] {
                assert_eq!(outcome(kind, &raw), "turn", "{kind}: a Grok-only reason must not suppress completion");
            }
        }
    }

    #[test]
    fn subagent_turn_end_aliases_never_complete_the_main_turn() {
        for kind in ["claude", "codex", "grok"] {
            for event in ["Stop", "StopFailure", "StopCancelled", "Interrupt", "SubagentStop", "SubagentEnd"] {
                for key in ["agent_id", "agent_type", "agentId", "agentType", "subagentType"] {
                    let raw = format!(r#"{{"hook_event_name":"{event}","{key}":"child"}}"#);
                    assert_eq!(outcome(kind, &raw), "ignore", "{kind} {event} {key}");
                }
            }
        }
    }

}
