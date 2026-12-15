# Rust 合同与兼容向量

原 TypeScript 后端（`ts-server/`）与历史提取脚本已归档至 `archive/ts-server-deprecated` 分支。`rust-server/contracts/` 现由 Rust 后端直接维护，按用途分为两类：活跃的 SQLite schema/seed 合同，以及冻结的历史互操作向量与参考清单。

## 活跃的 Rust SQLite 合同

以下文件由 `ads-state` 在编译期通过 `include_str!` 直接嵌入，并在 `crates/ads-state/tests/schema_contract.rs` 中校验一致性：

- `sqlite/state.sql`：`state.db` 的最终 DDL（当前 `STATE_SCHEMA_VERSION = 56`，34 张表、27 个索引），用于初始化全新 `state.db`。
- `sqlite/workspace.sql`：`workspaces.db`（及兼容旧路径 `ads.db`）的最终 DDL（当前 `WORKSPACE_SCHEMA_VERSION = 29`，21 张表、42 个索引、46 个触发器），用于初始化全新工作区库。
- `sqlite/state-seed.sql` / `sqlite/workspace-seed.sql`：新库初始播种数据；毫秒时间戳已归一化为稳定序号，保留原始排序关系。
- `sqlite/manifest.json`：记录当前 schema 版本、历史 TS 迁移基线计数（`state_migration_count = 42`、`workspace_migration_count = 29`）、Rust 新增 state 迁移计数（`rust_state_contract_migration_count = 14`）以及 SQLite 对象计数。

### SQLite 合同维护流程

演进 `state.db` 或 `workspaces.db` schema 时，在 Rust 中按以下顺序同步更新，不要寻找已归档的 TypeScript 提取脚本：

1. 更新 `crates/ads-state/src/lib.rs` 中的 `STATE_SCHEMA_VERSION` / `WORKSPACE_SCHEMA_VERSION`，并在 `crates/ads-state/src/migrations.rs` 中补充事务内原地迁移。
2. 同步更新 `contracts/sqlite/state.sql`（或 `contracts/sqlite/workspace.sql`）顶部 `-- schema_version` 注释与完整 DDL；若默认播种数据有变更，同步更新对应的 `*-seed.sql`。
3. 同步更新 `contracts/sqlite/manifest.json` 中的 `schema_version`、`rust_state_contract_migration_count`（或 `workspace_migration_count`）以及表、索引、触发器、视图计数。
4. 同步更新 `rust-server/README.md` 中的 schema 版本说明，并运行校验测试确认一致。

## 冻结的互操作向量与历史参考清单

以下文件保留自迁移基线（`source_commit: 773bc0044496632c3db85fd14077b26cef0fe43f`）：

- `auth/password-vector.json`：确定性 Node 兼容 scrypt 密码哈希向量，供 `crates/ads-auth/tests/password_compatibility.rs` 回归验证历史密码哈希兼容性；除非明确调整向后兼容边界，不要修改既有向量。
- `state/upstream-credential-vector.json`：历史 TypeScript AES-256-GCM v1 上游凭据密文向量，供 `crates/ads-state/tests/upstream_credentials.rs` 验证旧密文解密与密钥轮换；除非明确调整兼容边界，不要修改既有向量。
- `http/routes.json` 与 `ws/frames.json`：迁移期冻结的静态路由与帧清单，仅作历史参考（详见 `http/README.md` 与 `ws/README.md`）。当前活跃的 HTTP 路由与 WebSocket 协议以 `ads-http`、`ads-contract` 及其 Rust 集成测试为准。

## 校验命令

```bash
cd rust-server
cargo test --locked -p ads-state --test schema_contract
cargo test --locked -p ads-auth --test password_compatibility
cargo test --locked -p ads-state --test upstream_credentials
```
