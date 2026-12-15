# Rust 合同与兼容向量

原 TypeScript 后端（`ts-server/`）与历史提取脚本已归档至 `archive/ts-server-deprecated` 分支。`rust-server/contracts/` 现由 Rust 后端直接维护，按用途分为两类：活跃的 SQLite schema/seed 合同，以及冻结的历史互操作向量与参考清单。

## 活跃的 Rust SQLite 合同

以下 DDL 与种子文件由 `crates/ads-state/src/lib.rs` 在编译期通过 `include_str!` 直接嵌入用于初始化新库，`sqlite/manifest.json` 则由 `crates/ads-state/tests/schema_contract.rs` 嵌入并校验一致性：

- `sqlite/state.sql`：`state.db` 的最终 DDL，顶部 `-- schema_version` 必须与 `STATE_SCHEMA_VERSION` 一致。
- `sqlite/workspace.sql`：`workspaces.db`（及兼容旧路径 `ads.db`）的最终 DDL，顶部 `-- schema_version` 必须与 `WORKSPACE_SCHEMA_VERSION` 一致。
- `sqlite/state-seed.sql` / `sqlite/workspace-seed.sql`：新库初始播种数据；毫秒时间戳已归一化为稳定序号，保留原始排序关系。
- `sqlite/manifest.json`：记录当前 `state` 与 `workspace` 的 schema 版本、SQLite 对象计数（表、索引、触发器、视图）、历史 TS state 迁移基线数（`state_migration_count = 42`）、Rust 新增 state 迁移数（`rust_state_contract_migration_count`）以及当前 workspace 迁移总数（`workspace_migration_count`）。

### SQLite 合同维护流程

演进 `state.db` 或 `workspaces.db` schema 时，在 Rust 中按以下顺序同步更新，不要寻找已归档的 TypeScript 提取脚本：

1. 更新 `crates/ads-state/src/lib.rs` 中的 `STATE_SCHEMA_VERSION` / `WORKSPACE_SCHEMA_VERSION`，并在 `crates/ads-state/src/migrations.rs` 中补充事务内原地迁移。
2. 同步更新 `contracts/sqlite/state.sql`（或 `contracts/sqlite/workspace.sql`）顶部 `-- schema_version` 注释与完整 DDL；若默认播种数据有变更，同步更新对应的 `*-seed.sql`。
3. 同步更新 `contracts/sqlite/manifest.json` 中的 `schema_version`、对象计数与迁移计数（`rust_state_contract_migration_count` 或 `workspace_migration_count`），并按需更新 `crates/ads-state/tests/schema_contract.rs` 中的迁移计数与表结构断言。
4. 同步更新 `rust-server/README.md` 中的 schema 版本说明，并运行校验测试确认一致。

## 冻结的互操作向量与历史参考清单

以下文件保留自 TypeScript 迁移基线（其中 `state/upstream-credential-vector.json`、`http/routes.json` 与 `ws/frames.json` 记录 `source_commit: 21aeeee1091bea3a9c7c491ee54d4b25a84ae491`，`auth/password-vector.json` 来自同一基线且不包含 `source_commit` 元数据字段）：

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
