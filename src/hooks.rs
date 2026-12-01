//! Allowlisted hook payloads for Claude Code, Codex, and Grok (which
//! sends Claude-style payloads).
//!
//! Only the event name, session id, cwd, notification type, and tool name
//! are kept. Prompt text and tool input are dropped before the value is
//! stored, spooled, logged, or forwarded.

use crate::activity::Effect;
use serde_json::Value;

pub const MAX_HOOK_BYTES: usize = 64 * 1024;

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
    let mut event = first_str(&value, &["hook_event_name", "event", "type"]);
    if event.is_empty() {
        return None;
    }
    // A Stop payload that names a sub-agent is not the main agent's turn.
    if event == "Stop" && !first_str(&value, &["agent_id", "agent_type"]).is_empty() {
        event = "SubagentStop".to_string();
    }
    Some(Report {
        kind: kind.to_string(),
        event: clip(&event, 64),
        session_id: clip(&first_str(&value, &["session_id", "thread_id", "thread-id"]), 256),
        cwd: clip(&first_str(&value, &["cwd"]), 1024),
        notification_type: clip(&first_str(&value, &["notification_type"]), 64),
        tool_name: clip(&first_str(&value, &["tool_name"]), 128),
    })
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
        "PermissionRequest" => Some(Effect::Blocked),
        // A denial is the user's answer; the agent carries on.
        "PermissionDenied" => Some(Effect::ToolWorking),
        "Notification" => {
            if waits_on_user_notification(&report.notification_type) {
                Some(Effect::Blocked)
            } else {
                None
            }
        }
        "Stop" => Some(Effect::TurnEnded),
        "StopFailure" => Some(Effect::IdleInferred),
        "agent-turn-complete" if report.kind == "codex" => Some(Effect::TurnEnded),
        "approval-requested" if report.kind == "codex" => Some(Effect::Blocked),
        "SubagentStart" | "SubagentStop" | "TeammateIdle" => None,
        "SessionEnd" => Some(Effect::SessionEnd),
        _ => None,
    }
}

/// Tools whose pre-call means the agent is waiting for the user. Exact names.
fn waits_on_user_tool(name: &str) -> bool {
    matches!(name, "AskUserQuestion" | "ExitPlanMode")
}

/// Notification types that mean the agent is waiting for the user. Exact names.
fn waits_on_user_notification(kind: &str) -> bool {
    matches!(kind, "permission_prompt" | "elicitation_dialog" | "elicitation")
}

fn first_str(value: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(|v| v.as_str()) {
            return text.to_string();
        }
    }
    String::new()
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
}
