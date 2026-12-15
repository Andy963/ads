use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const SCHEDULE_SPEC_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleSpec {
    pub version: u32,
    pub name: String,
    pub enabled: bool,
    pub schedule: ScheduleCron,
    pub instruction: String,
    pub delivery: ScheduleDelivery,
    pub policy: SchedulePolicy,
    pub compiled_task: CompiledScheduleTask,
    pub questions: Vec<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleCron {
    #[serde(rename = "type")]
    pub kind: String,
    pub cron: String,
    pub timezone: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleDelivery {
    pub channels: Vec<DeliveryChannel>,
    pub web: WebDelivery,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryChannel {
    Web,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebDelivery {
    pub audience: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchedulePolicy {
    pub workspace_write: bool,
    pub network: ScheduleNetworkPolicy,
    pub max_duration_ms: i64,
    pub max_retries: i64,
    pub concurrency_key: String,
    pub idempotency_key_template: String,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleNetworkPolicy {
    Deny,
    Allow,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledScheduleTask {
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub expected_result_schema: Value,
    pub verification: ScheduleVerification,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleVerification {
    pub commands: Vec<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl ScheduleSpec {
    /// Deserializes a stored SQLite `spec_json` payload, stripping legacy
    /// Telegram delivery fields and channels from pre-ADR-0080 records while
    /// preserving strict schema validation for all active fields.
    pub fn from_stored_json(raw: &str) -> Result<Self, String> {
        let mut value: Value = serde_json::from_str(raw).map_err(|error| error.to_string())?;
        strip_legacy_telegram_delivery(&mut value);
        serde_json::from_value::<Self>(value).map_err(|error| error.to_string())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != SCHEDULE_SPEC_VERSION {
            return Err("version must be 1".to_string());
        }
        if self.name.is_empty() {
            return Err("name is required".to_string());
        }
        if self.schedule.kind != "cron" {
            return Err("schedule.type must be cron".to_string());
        }
        if self.schedule.cron.is_empty() {
            return Err("schedule.cron is required".to_string());
        }
        if self.schedule.timezone.is_empty() {
            return Err("schedule.timezone is required".to_string());
        }
        if self.delivery.channels.is_empty() {
            return Err("delivery.channels must not be empty".to_string());
        }
        if self.delivery.web.audience.is_empty() {
            return Err("delivery.web.audience is required".to_string());
        }
        if self.delivery.extra.contains_key("telegram") {
            return Err("delivery.telegram is no longer supported".to_string());
        }
        if self.policy.max_duration_ms <= 0 {
            return Err("policy.maxDurationMs must be positive".to_string());
        }
        if self.policy.max_retries < 0 {
            return Err("policy.maxRetries must be non-negative".to_string());
        }
        if self.policy.concurrency_key.is_empty() {
            return Err("policy.concurrencyKey is required".to_string());
        }
        if self.policy.idempotency_key_template.is_empty() {
            return Err("policy.idempotencyKeyTemplate is required".to_string());
        }
        if self.compiled_task.title.is_empty() {
            return Err("compiledTask.title is required".to_string());
        }
        if self.compiled_task.prompt.is_empty() {
            return Err("compiledTask.prompt is required".to_string());
        }
        Ok(())
    }
}

fn strip_legacy_telegram_delivery(root: &mut Value) {
    let Some(delivery) = root.get_mut("delivery").and_then(Value::as_object_mut) else {
        return;
    };
    delivery.remove("telegram");
    let Some(channels) = delivery.get_mut("channels").and_then(Value::as_array_mut) else {
        return;
    };
    let mut had_legacy_telegram = false;
    channels.retain(|entry| {
        if entry.as_str() == Some("telegram") {
            had_legacy_telegram = true;
            false
        } else {
            true
        }
    });
    if had_legacy_telegram && channels.is_empty() {
        channels.push(Value::String("web".to_string()));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn spec_json(delivery: Value) -> Value {
        json!({
            "version": 1,
            "name": "daily",
            "enabled": true,
            "schedule": { "type": "cron", "cron": "0 9 * * *", "timezone": "UTC" },
            "instruction": "do work",
            "delivery": delivery,
            "policy": {
                "workspaceWrite": false,
                "network": "deny",
                "maxDurationMs": 60000,
                "maxRetries": 0,
                "concurrencyKey": "schedule:{scheduleId}",
                "idempotencyKeyTemplate": "sch:{scheduleId}:{runAtIso}"
            },
            "compiledTask": {
                "title": "Daily",
                "prompt": "Run task",
                "expectedResultSchema": { "type": "object" },
                "verification": { "commands": [] }
            },
            "questions": []
        })
    }

    #[test]
    fn active_contract_accepts_web_and_rejects_telegram_delivery() {
        let valid: ScheduleSpec = serde_json::from_value(spec_json(json!({
            "channels": ["web"],
            "web": { "audience": "owner" }
        })))
        .expect("web spec");
        assert!(valid.validate().is_ok());

        let with_telegram_channel = spec_json(json!({
            "channels": ["web", "telegram"],
            "web": { "audience": "owner" }
        }));
        assert!(serde_json::from_value::<ScheduleSpec>(with_telegram_channel).is_err());

        let with_telegram_field: ScheduleSpec = serde_json::from_value(spec_json(json!({
            "channels": ["web"],
            "web": { "audience": "owner" },
            "telegram": { "chatId": "chat-42" }
        })))
        .expect("parses into extra before validation");
        assert_eq!(
            with_telegram_field.validate().expect_err("reject telegram"),
            "delivery.telegram is no longer supported"
        );
    }

    #[test]
    fn stored_json_strips_legacy_telegram_channels_and_fields() {
        for delivery in [
            json!({
                "channels": ["web"],
                "web": { "audience": "owner" },
                "telegram": { "chatId": null }
            }),
            json!({
                "channels": ["web", "telegram"],
                "web": { "audience": "owner" },
                "telegram": { "chatId": "chat-42" }
            }),
            json!({
                "channels": ["telegram"],
                "web": { "audience": "owner" },
                "telegram": { "chatId": "chat-42" }
            }),
        ] {
            let raw = spec_json(delivery).to_string();
            let parsed = ScheduleSpec::from_stored_json(&raw).expect("legacy spec loads");
            parsed.validate().expect("sanitized legacy spec validates");
            assert_eq!(parsed.delivery.channels, vec![DeliveryChannel::Web]);
            assert!(!parsed.delivery.extra.contains_key("telegram"));
        }

        let empty_channels = spec_json(json!({
            "channels": [],
            "web": { "audience": "owner" }
        }))
        .to_string();
        let parsed_empty =
            ScheduleSpec::from_stored_json(&empty_channels).expect("empty channels parses");
        assert!(parsed_empty.validate().is_err());

        let unknown_channel = spec_json(json!({
            "channels": ["sms"],
            "web": { "audience": "owner" }
        }))
        .to_string();
        assert!(ScheduleSpec::from_stored_json(&unknown_channel).is_err());
    }
}
