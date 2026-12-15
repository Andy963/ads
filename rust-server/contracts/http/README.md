# HTTP 历史静态路由清单

> **归档说明**：`routes.json` 是在 TypeScript 到 Rust 迁移期从旧版 `ts-server/` 提取的冻结静态清单，已不再重新生成，也不代表当前完整路由集合。

当前活跃的 HTTP 路由、鉴权边界、状态码与响应结构以 `crates/ads-http/src/routes/`、`crates/ads-contract/` 及 `crates/ads-http/tests/` 中的 Rust 集成测试为唯一事实来源。
