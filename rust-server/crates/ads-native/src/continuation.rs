use std::collections::HashSet;

use ads_contract::native_transcript::{NativeTranscriptTurnRecord, NativeTranscriptTurnStatus};
use ads_state::NativeBackgroundCompaction;
use serde_json::json;

use crate::NativeChatMessage;
use crate::compact::build_compaction_summary_messages;
use crate::context::estimate_request_tokens;
use crate::tools::native_tool_definitions;

#[derive(Debug, Clone)]
pub struct NativeContinuationTurn {
    pub status: NativeTranscriptTurnStatus,
    pub messages: Vec<NativeChatMessage>,
}

#[derive(Debug, Clone)]
pub struct NativeIndexedContinuationTurn {
    pub turn_id: String,
    pub status: NativeTranscriptTurnStatus,
    pub messages: Vec<NativeChatMessage>,
}

impl NativeIndexedContinuationTurn {
    pub fn as_continuation_turn(&self) -> NativeContinuationTurn {
        NativeContinuationTurn {
            status: self.status,
            messages: self.messages.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedBackgroundCompaction {
    pub covered_through_turn_id: String,
    pub covered_turn_count: usize,
    pub source_estimated_tokens: u64,
    pub summary_estimated_tokens: u64,
}

#[derive(Debug, Clone, Default)]
pub struct NativeContinuationContext {
    pub messages: Vec<NativeChatMessage>,
    pub pending_turns: usize,
    pub total_turns: usize,
    pub applied_compaction: Option<AppliedBackgroundCompaction>,
}

pub fn compaction_matches_turns(
    turns: &[NativeIndexedContinuationTurn],
    compaction: &NativeBackgroundCompaction,
) -> bool {
    if compaction.covered_turn_count == 0
        || compaction.covered_turn_count > turns.len()
        || compaction.summary.trim().is_empty()
        || compaction.covered_through_turn_id.trim().is_empty()
    {
        return false;
    }
    let boundary = &turns[compaction.covered_turn_count - 1];
    if boundary.turn_id != compaction.covered_through_turn_id
        || boundary.status != NativeTranscriptTurnStatus::Completed
    {
        return false;
    }
    turns[..compaction.covered_turn_count]
        .iter()
        .all(|turn| turn.status != NativeTranscriptTurnStatus::Running)
}

pub fn project_native_continuation_turn(turn: &NativeContinuationTurn) -> Vec<NativeChatMessage> {
    if turn.status == NativeTranscriptTurnStatus::Running || turn.messages.is_empty() {
        return Vec::new();
    }
    let mut messages = turn.messages.clone();
    if turn.status == NativeTranscriptTurnStatus::Completed {
        return messages;
    }

    let mut pending = HashSet::new();
    for message in &messages {
        if let Some(calls) = message.tool_calls.as_ref() {
            for call in calls {
                pending.insert(call.id.clone());
            }
        }
        if message.role == "tool"
            && let Some(call_id) = message.tool_call_id.as_deref()
        {
            pending.remove(call_id);
        }
    }
    let mut pending = pending.into_iter().collect::<Vec<_>>();
    pending.sort();
    for call_id in pending {
        messages.push(NativeChatMessage::tool_unknown(
            call_id,
            json!({
                "status": "unknown",
                "turn_status": turn.status.as_str(),
                "message": "No completion result was recorded. The tool may not have run or may have produced side effects. Inspect current state before retrying; do not assume success."
            })
            .to_string(),
        ));
    }
    messages.push(NativeChatMessage::text(
        "assistant",
        format!(
            "[Native runtime: this turn was {}, not completed. The original user request and recorded tool results above remain context. No tools have been replayed. Follow the next user instruction and verify any unknown tool outcome before repeating an operation.]",
            turn.status.as_str()
        ),
    ));
    messages
}

pub fn project_native_continuation(turns: &[NativeContinuationTurn]) -> NativeContinuationContext {
    let mut context = NativeContinuationContext {
        total_turns: turns.len(),
        ..NativeContinuationContext::default()
    };
    for turn in turns {
        let messages = project_native_continuation_turn(turn);
        if messages.is_empty() {
            continue;
        }
        context.messages.extend(messages);
        context.pending_turns = if turn.status == NativeTranscriptTurnStatus::Completed {
            0
        } else {
            context.pending_turns + 1
        };
    }
    context
}

pub fn project_native_continuation_with_compaction(
    turns: &[NativeIndexedContinuationTurn],
    compaction: Option<&NativeBackgroundCompaction>,
) -> NativeContinuationContext {
    let mut context = NativeContinuationContext {
        total_turns: turns.len(),
        ..NativeContinuationContext::default()
    };
    let start_index = if let Some(compaction) =
        compaction.filter(|candidate| compaction_matches_turns(turns, candidate))
    {
        context
            .messages
            .extend(build_compaction_summary_messages(&compaction.summary));
        context.applied_compaction = Some(AppliedBackgroundCompaction {
            covered_through_turn_id: compaction.covered_through_turn_id.clone(),
            covered_turn_count: compaction.covered_turn_count,
            source_estimated_tokens: compaction.source_estimated_tokens,
            summary_estimated_tokens: compaction.summary_estimated_tokens,
        });
        compaction.covered_turn_count
    } else {
        0
    };
    for turn in &turns[start_index..] {
        let messages = project_native_continuation_turn(&turn.as_continuation_turn());
        if messages.is_empty() {
            continue;
        }
        context.messages.extend(messages);
        context.pending_turns = if turn.status == NativeTranscriptTurnStatus::Completed {
            0
        } else {
            context.pending_turns + 1
        };
    }
    context
}

/// Estimates the prompt token occupancy of persisted Native transcript turns using the same
/// continuation projection and tool definitions as `NativePromptRunner`.
pub fn estimate_native_continuation_tokens(turns: &[NativeTranscriptTurnRecord]) -> Option<u64> {
    estimate_native_continuation_tokens_with_compaction(turns, None)
}

/// Estimates the prompt token occupancy of persisted Native transcript turns, accounting for an
/// optional persisted background compaction summary when its covered prefix still matches.
pub fn estimate_native_continuation_tokens_with_compaction(
    turns: &[NativeTranscriptTurnRecord],
    compaction: Option<&NativeBackgroundCompaction>,
) -> Option<u64> {
    let mut continuation_turns = Vec::with_capacity(turns.len());
    for turn in turns {
        let Ok(messages) = serde_json::from_value::<Vec<NativeChatMessage>>(turn.messages.clone())
        else {
            continue;
        };
        continuation_turns.push(NativeIndexedContinuationTurn {
            turn_id: turn.turn_id.clone(),
            status: turn.status,
            messages,
        });
    }
    let projected = project_native_continuation_with_compaction(&continuation_turns, compaction);
    if projected.messages.is_empty() {
        return None;
    }
    let tools = native_tool_definitions();
    let estimated = estimate_request_tokens(&projected.messages, &tools);
    (estimated > 0).then_some(estimated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NativeToolCall;

    #[test]
    fn preserves_completed_turns_without_rewriting_them() {
        let messages = vec![
            NativeChatMessage::text("user", "do it"),
            NativeChatMessage::assistant("done", Vec::new()),
        ];
        let projected = project_native_continuation(&[NativeContinuationTurn {
            status: NativeTranscriptTurnStatus::Completed,
            messages: messages.clone(),
        }]);
        assert_eq!(projected.messages, messages);
        assert_eq!(projected.pending_turns, 0);
    }

    #[test]
    fn closes_unknown_tool_calls_and_counts_pending_turns() {
        let messages = vec![
            NativeChatMessage::text("user", "edit it"),
            NativeChatMessage::assistant(
                "",
                vec![NativeToolCall::new("call-1", "apply_patch", "{}")],
            ),
        ];
        let projected = project_native_continuation(&[NativeContinuationTurn {
            status: NativeTranscriptTurnStatus::Interrupted,
            messages,
        }]);
        assert_eq!(projected.pending_turns, 1);
        let tool = projected
            .messages
            .iter()
            .find(|message| message.role == "tool")
            .expect("synthetic tool result");
        assert_eq!(tool.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(tool.native_tool_outcome.as_deref(), Some("unknown"));
        assert!(
            tool.text_content()
                .contains("\"turn_status\":\"interrupted\"")
        );
        assert!(
            projected
                .messages
                .last()
                .is_some_and(|message| message.text_content().contains("not completed"))
        );
    }

    #[test]
    fn projects_valid_background_compaction_and_preserves_pending_tail() {
        let turns = vec![
            NativeIndexedContinuationTurn {
                turn_id: "turn-1".to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: vec![
                    NativeChatMessage::text("user", "old requirement 1"),
                    NativeChatMessage::assistant("old reply 1", Vec::new()),
                ],
            },
            NativeIndexedContinuationTurn {
                turn_id: "turn-2".to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: vec![
                    NativeChatMessage::text("user", "old requirement 2"),
                    NativeChatMessage::assistant("old reply 2", Vec::new()),
                ],
            },
            NativeIndexedContinuationTurn {
                turn_id: "turn-3".to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: vec![
                    NativeChatMessage::text("user", "recent requirement 3"),
                    NativeChatMessage::assistant("recent reply 3", Vec::new()),
                ],
            },
            NativeIndexedContinuationTurn {
                turn_id: "turn-4".to_string(),
                status: NativeTranscriptTurnStatus::Interrupted,
                messages: vec![
                    NativeChatMessage::text("user", "interrupted task 4"),
                    NativeChatMessage::assistant(
                        "",
                        vec![NativeToolCall::new("call-4", "apply_patch", "{}")],
                    ),
                ],
            },
        ];
        let compaction = NativeBackgroundCompaction {
            transcript_id: "tid-1".to_string(),
            covered_through_turn_id: "turn-2".to_string(),
            covered_turn_count: 2,
            summary: "Completed requirements 1 and 2.".to_string(),
            source_estimated_tokens: 4_000,
            summary_estimated_tokens: 120,
            model: Some("fake-model".to_string()),
            created_at: 1_700_000_000,
        };

        let projected = project_native_continuation_with_compaction(&turns, Some(&compaction));
        assert_eq!(projected.total_turns, 4);
        assert_eq!(projected.pending_turns, 1);
        let applied = projected
            .applied_compaction
            .expect("compaction should apply");
        assert_eq!(applied.covered_turn_count, 2);
        assert_eq!(applied.covered_through_turn_id, "turn-2");
        assert_eq!(projected.messages[0].role, "user");
        assert_eq!(projected.messages[1].role, "assistant");
        assert!(
            projected.messages[1]
                .text_content()
                .contains("Completed requirements 1 and 2.")
        );
        assert!(
            !projected
                .messages
                .iter()
                .any(|message| message.text_content().contains("old requirement 1"))
        );
        assert!(
            projected
                .messages
                .iter()
                .any(|message| message.text_content().contains("recent requirement 3"))
        );
        assert!(
            projected
                .messages
                .iter()
                .any(|message| message.text_content().contains("interrupted task 4"))
        );
    }

    #[test]
    fn falls_back_to_full_projection_when_compaction_prefix_is_stale() {
        let turns = vec![
            NativeIndexedContinuationTurn {
                turn_id: "turn-1".to_string(),
                status: NativeTranscriptTurnStatus::Interrupted,
                messages: vec![NativeChatMessage::text("user", "task 1")],
            },
            NativeIndexedContinuationTurn {
                turn_id: "turn-2".to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: vec![
                    NativeChatMessage::text("user", "task 2"),
                    NativeChatMessage::assistant("reply 2", Vec::new()),
                ],
            },
        ];

        // Mismatched turn_id falls back cleanly.
        let wrong_id = NativeBackgroundCompaction {
            transcript_id: "tid-1".to_string(),
            covered_through_turn_id: "turn-wrong".to_string(),
            covered_turn_count: 2,
            summary: "stale".to_string(),
            source_estimated_tokens: 1_000,
            summary_estimated_tokens: 50,
            model: None,
            created_at: 1,
        };
        let projected = project_native_continuation_with_compaction(&turns, Some(&wrong_id));
        assert!(projected.applied_compaction.is_none());
        assert!(
            projected
                .messages
                .iter()
                .any(|message| message.text_content().contains("task 1"))
        );

        // Interrupted boundary is rejected to uphold ADR 0036.
        let interrupted_boundary = NativeBackgroundCompaction {
            covered_through_turn_id: "turn-1".to_string(),
            covered_turn_count: 1,
            ..wrong_id
        };
        let projected =
            project_native_continuation_with_compaction(&turns, Some(&interrupted_boundary));
        assert!(projected.applied_compaction.is_none());
    }

    #[test]
    fn estimate_native_continuation_tokens_respects_valid_compaction() {
        let records = vec![
            NativeTranscriptTurnRecord {
                turn_id: "turn-1".to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: json!([
                    {"role": "user", "content": "x".repeat(8_000)},
                    {"role": "assistant", "content": "y".repeat(8_000)}
                ]),
                entries: json!([]),
                usage: None,
                provider: None,
                error_message: None,
                created_at: 1,
                updated_at: 1,
            },
            NativeTranscriptTurnRecord {
                turn_id: "turn-2".to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: json!([
                    {"role": "user", "content": "short follow up"},
                    {"role": "assistant", "content": "short reply"}
                ]),
                entries: json!([]),
                usage: None,
                provider: None,
                error_message: None,
                created_at: 2,
                updated_at: 2,
            },
        ];
        let uncompacted = estimate_native_continuation_tokens(&records).expect("uncompacted");
        let compaction = NativeBackgroundCompaction {
            transcript_id: "tid".to_string(),
            covered_through_turn_id: "turn-1".to_string(),
            covered_turn_count: 1,
            summary: "Short summary of turn 1.".to_string(),
            source_estimated_tokens: 4_000,
            summary_estimated_tokens: 100,
            model: Some("fake".to_string()),
            created_at: 3,
        };
        let compacted =
            estimate_native_continuation_tokens_with_compaction(&records, Some(&compaction))
                .expect("compacted");
        assert!(
            compacted + 2_000 < uncompacted,
            "compacted estimate ({compacted}) should be much smaller than uncompacted ({uncompacted})"
        );
    }
}
