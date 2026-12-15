use std::sync::Arc;

use ads_runtime::scheduler::{ScheduleNotifier, ScheduleTerminalEvent};
use serde_json::json;

use crate::ws::WebSocketHub;

pub struct WebSocketScheduleNotifier {
    hub: Arc<WebSocketHub>,
}

impl WebSocketScheduleNotifier {
    pub fn new(hub: Arc<WebSocketHub>) -> Self {
        Self { hub }
    }
}

pub(crate) fn schedule_terminal_payload(event: &ScheduleTerminalEvent) -> serde_json::Value {
    json!({
        "taskId": event.task_id,
        "title": event.title,
        "status": event.status,
        "workspaceRoot": event.workspace_root,
        "startedAt": event.started_at,
        "completedAt": event.completed_at,
        "result": event.result,
        "eventTs": event.event_ts,
    })
}

impl ScheduleNotifier for WebSocketScheduleNotifier {
    fn notify(&self, event: ScheduleTerminalEvent) {
        self.hub
            .broadcast_task_terminal(&schedule_terminal_payload(&event));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_web_task_terminal_payload_without_telegram_fields() {
        let payload = schedule_terminal_payload(&ScheduleTerminalEvent {
            task_id: "sch:1:2026".to_string(),
            title: "Daily summary".to_string(),
            status: "completed",
            workspace_root: "/tmp/ws".to_string(),
            started_at: Some(100),
            completed_at: 200,
            result: Some("ok".to_string()),
            event_ts: 200,
        });

        assert_eq!(payload["taskId"], "sch:1:2026");
        assert_eq!(payload["title"], "Daily summary");
        assert_eq!(payload["status"], "completed");
        assert_eq!(payload["workspaceRoot"], "/tmp/ws");
        assert_eq!(payload["startedAt"], 100);
        assert_eq!(payload["completedAt"], 200);
        assert_eq!(payload["result"], "ok");
        assert_eq!(payload["eventTs"], 200);
        assert!(payload.get("telegramChatId").is_none());
    }
}
