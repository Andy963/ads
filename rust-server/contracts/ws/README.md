# WebSocket 历史静态帧清单

> **归档说明**：`frames.json` 是在 TypeScript 到 Rust 迁移期从旧版 `ts-server/` 提取的冻结静态字面量清单，已不再重新生成，也不构成当前完整协议 schema。

当前活跃的 `/ws` 握手子协议、重连参数（`afterSeq` / `laneGeneration`）、durable replay、reset barrier、单车道 `Acopilot` `prompt_queue`、command、Native/ACP 流式事件与通用 Subagent 协议，均以 `crates/ads-http/src/ws.rs`、`crates/ads-contract/` 及 `crates/ads-http/tests/ws_routes.rs` 为唯一事实来源。
