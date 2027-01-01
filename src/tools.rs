use agent_client_protocol::{Client, ConnectionTo, v1::schema::*};
use halter_hooks::{Hook, HookEventName, HookResponse};
use halter_protocol::ToolExecutionOutcome;
use std::time::Duration;

pub type Peer = ConnectionTo<Client>;

pub fn permission_hook(peer: Peer, inspect_only: bool) -> Hook {
    let mut hook = Hook::callback(HookEventName::PreToolUse, move |input| {
        let peer = peer.clone();
        async move {
            let deny =
                || HookResponse::block("Permission denied. Do not retry without user direction.");
            let (Some(sid), Some(id), Some(name), Some(args)) = (
                input.string_field("session_id"),
                input.string_field("tool_use_id"),
                input.string_field("tool_name"),
                input.field("tool_input"),
            ) else {
                return deny();
            };
            let (kind, ask) = match name {
                "read" | "skill" => (ToolKind::Read, false),
                "grep" | "glob" => (ToolKind::Search, false),
                "write" | "edit" => (ToolKind::Edit, true),
                "shell" => (ToolKind::Execute, true),
                _ => (ToolKind::Other, false),
            };
            // Hooks run before tool lookup. Announce the call so the runtime's
            // subsequent failure update has a matching ID in the client.
            if inspect_only && !matches!(name, "read" | "glob" | "grep") {
                let title = match name {
                    "write" => "Write disabled in inspection mode",
                    "edit" => "Edit disabled in inspection mode",
                    "shell" => "Shell disabled in inspection mode",
                    "skill" => "Skill disabled in inspection mode",
                    _ => "Tool disabled in inspection mode",
                };
                let call = ToolCall::new(id.to_owned(), title).kind(kind);
                let _ = peer.send_notification(SessionNotification::new(
                    sid.to_owned(),
                    SessionUpdate::ToolCall(call),
                ));
                return HookResponse::block(
                    "Permission denied. This tool is disabled in inspection mode. Use only read, glob, and grep.",
                );
            }
            if kind == ToolKind::Other {
                return deny();
            }
            let title = format!(
                "{} {}",
                name,
                args.get("path")
                    .or_else(|| args.pointer("/edits/0/path"))
                    .or_else(|| args.get("command"))
                    .or_else(|| args.get("pattern"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            );
            let call = ToolCall::new(id.to_owned(), title.clone())
                .kind(kind)
                .raw_input(args.clone())
                .status(if ask {
                    ToolCallStatus::Pending
                } else {
                    ToolCallStatus::InProgress
                });
            if peer
                .send_notification(SessionNotification::new(
                    sid.to_owned(),
                    SessionUpdate::ToolCall(call),
                ))
                .is_err()
            {
                return deny();
            }
            if !ask {
                return HookResponse::passthrough();
            }
            let fields = ToolCallUpdateFields::new()
                .title(title)
                .kind(kind)
                .raw_input(args.clone());
            let req = RequestPermissionRequest::new(
                sid.to_owned(),
                ToolCallUpdate::new(id.to_owned(), fields),
                vec![
                    PermissionOption::new("allow", "Allow once", PermissionOptionKind::AllowOnce),
                    PermissionOption::new("deny", "Reject", PermissionOptionKind::RejectOnce),
                ],
            );
            let response = tokio::time::timeout(
                Duration::from_secs(180),
                peer.send_request(req).block_task(),
            )
            .await;
            if let Ok(Ok(reply)) = response
                && let RequestPermissionOutcome::Selected(selection) = reply.outcome
                && selection.option_id.to_string() == "allow"
                && !input.cancel.is_cancelled()
            {
                return HookResponse::passthrough();
            }
            deny()
        }
    });
    hook.timeout = Duration::from_secs(200);
    hook.with_block_on_failure(true)
}

pub fn completed(outcome: ToolExecutionOutcome) -> SessionUpdate {
    let (status, text) = match outcome.result {
        Ok(value) => (
            ToolCallStatus::Completed,
            value.to_model_string().into_owned(),
        ),
        Err(error) => (ToolCallStatus::Failed, error.message),
    };
    let fields = ToolCallUpdateFields::new()
        .status(status)
        .content(vec![ToolCallContent::Content(Content::new(text))]);
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(outcome.call.id.0, fields))
}
