---
title: "RFC 246: Phase 20 — Quiet Proactivity and Crash-Safe Notice Delivery"
description: "Phase 20 提案：定义确定性显著度门控、Inbox/deferred 事实与崩溃安全的 Notice 投递账本契约。"
---

简体中文 | [English](246-phase20-notice-delivery-policy.en.md)

- Proposal Name: `phase20_quiet_proactivity_notice_delivery`
- Start Date: 2026-12-18
- RFC PR: [octog/octog#246](https://github.com/octog/octog/pull/246)
- Tracking Issue: [octog/octog#220](https://github.com/octog/octog/issues/220)

# Summary

Phase 20 在 Phase 19 的持久化信号之上定义一条**确定性、默认静默**的链路：
`Signal Ledger -> Notification Policy -> Inbox / Notice Intent -> Notice Ledger -> (无默认通道)`。
Notification Policy 只做本地整数计算，不调用模型；每条新信号恰好产生一个可审计结果：
严格去重后丢弃、写入 Inbox 事实，或生成一个 Notice Intent。被静默时段或日配额
阻塞的 Intent 进入 deferred 状态并带有 `deliver_after`，不丢、不重算、不调用任何
投递适配器。

外部投递是副作用：每次调用前必须先把 Notice 账本中的记录从 `Pending` 条件更新为
`Executing` 并提交；启动对账把遗留的 `Executing` 转 `Unknown`，禁止自动判定成功或自动
重发。默认不配置任何通道；每个具体通道需要单独 RFC。

本 RFC 不引入新依赖，不改根 `Cargo.toml` 的 `phase`，不实现 Phase 21～22。

# Motivation

Phase 19 只回答“哪条内容变了”。规格 §1 要求主动触达默认安静：没有确定性门控，
任何轮询到的变化都可能变成对人的打扰；没有崩溃安全账本，一次重启就可能重复发送。
本 RFC 把规格 §16 Phase 20 与 §17.20 的每个边界固定为可测试的契约，使实现 PR 只需
对照本文，而不是各自解释“显著度”“静默”“配额”。

# Guide-level explanation

1. `SignalMonitor` 每次轮询提交新信号后，`NotificationPolicy` 按**主题（topic）**评估这些信号。
   主题由源与条目路径确定性地导出，不读取正文。
2. 每个主题维护整数显著度 `priority_score` 与忽略计数 `dismiss_count`。新信号的**有效增量**
   = `max(delta - 15 × dismiss_count, 5)`，其中 `delta` 为普通 35 或紧急 100。
3. 评估顺序固定：**严格去重 → 冷却 → 阈值 → 静默时段 → 日配额**。任一门控未通过时
   只写事实（Inbox 或 deferred Intent），不调用投递 Port。
4. 通过全部门控的 Intent 进入 Notice 账本；有通道时由 dispatcher 投递，无通道时停在
   Inbox（`Inbox` 状态），用户可读、可人工关闭。
5. 所有默认值可配置；任何非法配置在启动时 `InvalidConfig`，不进入服务循环。

# Reference-level explanation

## 1. 主题与显著度

```rust
pub struct TopicId(String);        // "{source_id}/{topic_path}"
pub enum Urgency { Normal, Urgent }

pub struct TopicState {
    pub priority_score: u32,             // 不得超过 priority_cap（默认 1_000_000）；超过时累计失败
    pub dismiss_count: u32,
    pub last_notice_at_millis: Option<i64>,
}

pub fn effective_delta(delta: u32, dismiss_count: u32, floor: u32) -> Option<u32>
pub fn accumulate(state: &TopicState, delta: u32, cfg: &NotificationPolicyConfig) -> Result<TopicState, NoticeError>
```

- `topic_path`：目录源取 `ExternalSignal.key` 的父目录（根目录为空串，分隔符固定 `/`）；
  Feed 源固定为空串（整个 Feed 是一个主题）。`TopicId` 只用 `source_id` 与 `topic_path`，
  不含文件名，保证“同一目录连续出现新文件”累积到同一主题。
- `Urgency` 来自 `[[signal_sources]]` 新增的可选字段 `urgency`（`"normal"` | `"urgent"`，
  缺省 `"normal"`）；不由文件名、内容或模型推断。
- 有效增量下限 `floor` 默认 5；`effective_delta` 在 `delta` 或惩罚计算溢出 `u32` 时返回
  `None`，`accumulate` 在累计结果溢出 `u32` 或超过 `cap` 时返回 `TooLarge`。调用方记录
  `Inbox{TooLarge}` 事实，**不**回绕、不静默饱和；该主题的显著度按“已消费”处理
  （归零并刷新 `last_notice_at`），后续信号从 0 重新累计，不会永久停在溢出状态。
- `dismiss_count` 由用户在 Inbox 上执行“忽略”产生（§7），每个 Intent 至多 `+1`，`u32` 溢出时拒绝操作。
- 所有身份哈希（`dedupe_key`、`idempotency_key`）与 `args_hash` 同口径：统一调用既有的 `kernel::json_digest::canonical_sha256`（规格 §10 的 Canonical JSON + SHA-256 实现），禁止直接拼接字符串，避免 (`ab`, `c`) 与 (`a`, `bc`) 同哈希。

## 2. 门控顺序与决策

```rust
pub enum GateDecision {
    Duplicate,                                      // 已处理过同一信号
    Inbox { reason: InboxReason },                  // 冷却 / 阈值 / 无通道
    Deferred { reason: DeferReason, deliver_after_millis: i64 }, // 静默 / 配额
    Notice,                                         // 允许投递
}
```

| 顺序 | 门控 | 规则 | 未通过时 |
| --- | --- | --- | --- |
| 1 | 严格去重 | 以 Phase 19 的 `(source_id, key, content_digest)` 在 `signal_ledger` 中存在即重复 | `Duplicate`，不写事实 |
| 2 | 冷却（仅非紧急） | 同主题 `now - last_notice_at < cooldown`（默认 12h） | `Inbox{Cooldown}` |
| 3 | 阈值 | `priority_score < threshold`（默认 75，`>=` 通过） | `Inbox{BelowThreshold}` |
| 4 | 静默时段（仅非紧急） | `local_time ∈ [start, end)`，默认 22:30～07:30 | `Deferred{QuietHours, deliver_after = 区间结束}` |
| 5 | 日配额（仅非紧急） | 本地当日已 `dispatch` 的非紧急 Notice `>= daily_quota`（默认 5） | `Deferred{DailyQuota, deliver_after = 下一本地日 00:00 且不在静默时段}` |
| 6 | 通道 | 未配置任何 notice_channels（Phase 20 默认） | Inbox{NoChannel}，Intent 留在 Inbox 供人工阅读 |

- 紧急信号跳过冷却、阈值、静默与配额（`delta = 100` 已超过阈值），但**永远**受严格去重约束。
- 以下决策都“消费”显著度：`Deferred`、`Notice`、`Inbox{NoChannel}` 与 `Inbox{TooLarge}`。
  写入该事实时主题 `priority_score` 归零、`last_notice_at = now`，无论 Intent 最终是投递还是
  deferred；deferred 的 Intent 不再重新累计或重新评估门控。`Cooldown` 与 `BelowThreshold`
  不消费显著度。
- 显著度边界：74 → `BelowThreshold`；75 → 通过；76 → 通过。冷却边界 `11:59:59.999` 未过、
  `12:00:00.000` 通过。

## 3. 本地时间、静默时段与日切

```toml
[notification_policy]
normal_delta = 35
urgent_delta = 100
dismiss_penalty = 15
min_delta = 5
threshold = 75
cooldown_secs = 43200
daily_quota = 5

[notification_policy.quiet_hours]
start = "22:30"
end = "07:30"
utc_offset = "+08:00"
```

- Phase 20 **不引入时区数据库**。本地时间 = `epoch_millis + utc_offset`，`utc_offset`
  为固定偏移，范围 `-14:00..=+14:00`、分钟为 00/15/30/45 之外也允许但必须是 `HH:MM`；
  IANA 名称（如 `Asia/Shanghai`）与带 DST 的语义被显式拒绝（`InvalidConfig`），
  不做隐式近似。支持 DST 的时区是 Future possibility，需要新依赖与单独 RFC。
- `start == end` 表示无静默时段；`start < end` 为同日区间；`start > end` 为跨午夜区间
  （22:30～07:30），两者都只按本地钟点判断，日切固定在本地 00:00。
- 启动时 fail-closed 的校验：`min_delta <= normal_delta`、`min_delta <= urgent_delta`、
  `threshold >= 1`、`cooldown_secs >= 1`、`daily_quota >= 1`（0 或负数拒绝）、
  `dismiss_penalty >= 1`、`quiet_hours` 时间格式、`utc_offset` 范围与格式、
  `priority_cap >= urgent_delta`。任何一项失败都不启动 SignalMonitor。
- 日配额计数 = `notice_operations` 经 `intent_id` 关联 `notice_intents.urgency = normal`、且
  `dispatched_at_millis` 落在当前本地日的记录数，不区分最终状态（`Succeeded` / `Failed` /
  `Unknown` 都已占用一次配额），由 SQLite 查询得出，因此重启后一致；不依赖内存计数器。

## 4. 持久化模型

全部写事务 `BEGIN IMMEDIATE`（规格 §11.1）。

```sql
CREATE TABLE notice_topics (
    topic_id            TEXT PRIMARY KEY,
    source_id           TEXT NOT NULL,
    urgency             TEXT NOT NULL CHECK (urgency IN ('normal','urgent')),
    priority_score            INTEGER NOT NULL,
    dismiss_count        INTEGER NOT NULL,
    last_notice_at_millis INTEGER,
    updated_at_millis   INTEGER NOT NULL
);

CREATE TABLE notice_intents (
    intent_id           TEXT PRIMARY KEY,
    topic_id            TEXT NOT NULL REFERENCES notice_topics(topic_id),
    urgency             TEXT NOT NULL CHECK (urgency IN ('normal','urgent')),
    dedupe_key          TEXT NOT NULL UNIQUE,   -- 触发信号身份：SHA-256(Canonical JSON {source_id, key, content_digest})
    headline            TEXT NOT NULL,          -- 已过 DLP（§6）
    state               TEXT NOT NULL CHECK (state IN ('inbox','deferred','queued','closed')),
    reason              TEXT NOT NULL,          -- quiet_hours / daily_quota / no_channel
    deliver_after_millis INTEGER,
    created_at_millis   INTEGER NOT NULL,
    updated_at_millis   INTEGER NOT NULL
);

CREATE TABLE notice_operations (
    operation_id        TEXT PRIMARY KEY,
    intent_id           TEXT NOT NULL REFERENCES notice_intents(intent_id),
    channel             TEXT NOT NULL,          -- Phase 20 恒为 ""（无通道）
    attempt             INTEGER NOT NULL,
    idempotency_key     TEXT NOT NULL UNIQUE,
    status              TEXT NOT NULL CHECK (status IN ('Pending','Executing','Succeeded','Failed','Unknown')),
    review_status       TEXT NOT NULL CHECK (review_status IN ('Unreviewed','ConfirmedSuccess','ConfirmedFailure','ManuallyClosed')),
    created_at_millis   INTEGER NOT NULL,
    started_at_millis   INTEGER,
    dispatched_at_millis INTEGER,
    finished_at_millis  INTEGER,
    result_summary      TEXT NOT NULL DEFAULT ''
);
CREATE UNIQUE INDEX idx_notice_ops_pending ON notice_operations(intent_id) WHERE status IN ('Pending','Executing');
```

- `inbox`：用户可见的事实，不投递；`deferred`：等待 `deliver_after`；`queued`：已交给
  dispatcher；`closed`：用户人工关闭。
- 同一 Intent 同时最多一个 `Pending`/`Executing` Operation（部分唯一索引），从存储层阻止并发重发。

## 5. Notice 账本与 Operations Ledger 的关系

规格 §12 的 `operations.task_id` 为 `NOT NULL REFERENCES tasks(id)`，而 Notice 投递没有 Task。
本 RFC 的决定：**复用 Operations Ledger 的状态机、`Executing -> Unknown` 恢复语义、
人工核验词汇与审计要求，但使用独立的 `notice_operations` 表**，不放宽 `operations.task_id`，
也不创建合成 Task。规格 §12 与 §16 Phase 20 同步增加这一说明（本 PR 内修订）。

投递流程（有通道时；Phase 20 自身无通道，`channel = ""` 且不创建 Operation）：

1. dispatcher 取 `queued` Intent，在同一 `BEGIN IMMEDIATE` 事务内插入 `Pending` Operation
   并条件更新为 `Executing`（`WHERE status = 'Pending'`），提交后才调用 `NoticeTransportPort`。
2. 返回后记录 `Succeeded` / `Failed`；结果无法确认（超时、连接中断、进程被杀）记 `Unknown`。
3. 启动对账：所有 `Executing` → `Unknown`、`review_status = Unreviewed`，写恢复事件；
   **禁止** `Executing -> Pending`、`Unknown -> Succeeded` 的自动转换。
4. 人工处置复用 Phase 8 的核验结论：`ConfirmedSuccess` / `ConfirmedFailure` / `ManuallyClosed`，
   落独立审计表 `notice_operation_reviews`（字段与 `operation_reviews` 相同）。
   只有 `ConfirmedFailure` 之后才允许为同一 Intent 创建**新的** attempt；`ManuallyClosed`
   表示人工关闭该 Intent，之后不得再创建 attempt；`Unreviewed` 或 `ConfirmedSuccess` 的
   Intent 同样不得再创建 attempt。

## 6. DLP

- 通知、事件、日志与审计只携带 `intent_id`、`topic_id`、`urgency`、状态与长度；`headline`
  经过 Phase 19 的 `sanitise_headline` 后再经 Notice 专属规则：剥离路径（含 Windows 盘符与
  UNC）、剥离 `token=`/`Bearer `/`AKIA`/`-----BEGIN` 等凭据模式、把剩余超过 512 字节的内容
  截断为 `[redacted]`。
- 日志（`tracing`）**永不**输出 `headline`，即使已清洗；事件只输出 `intent_id`。
- `key=value` 与 `Key: value` 两种分隔形式同等处理：`token`、`password`、`secret`、
  `api_key`/`apikey`/`api-key`、`private_key`、`authorization` 的赋值形式都替换为 `[credential]`；
  `authorization` 的值包含 `<scheme> <token>` 两个 token 时整体替换。
- 测试以含凭据、绝对路径和超长行的输入证明三处输出都不含原文。

## 7. Inbox 接口与人工操作

- 在主服务 Task HTTP API（Phase 13 的 Axum router）上新增只读 `GET /api/inbox`（分页、按 `created_at_millis` 倒序），
  以及 `POST /api/inbox/{intent_id}/close` 与 `POST /api/inbox/{intent_id}/ignore`；
  `ignore` 使主题 `dismiss_count` 对每个 Intent 至多 `+1` 并把 Intent 置 `closed`，不创建 Operation。
  `close` 与 `ignore` 均可重复调用；先 `close` 后 `ignore` 仍只补记一次忽略，重复 `ignore` 不再增加计数。
- Phase 20 不新增 Notice 核验端点；`notice_operation_reviews` 的写入复用现有核验 API 形态，
  在第一个通道 RFC 中随通道一起交付。

## 8. 装配与可观测性

- `runtime/notification_policy.rs`：纯函数评估，无 I/O；`runtime/notice_worker.rs`：只做账本
  状态迁移，Phase 20 无适配器可调用；`contracts/notices.rs`：`NoticeTransportPort` 与领域错误；
  `adapters/storage/sqlite/notices.rs`：§4 的表与查询；装配只在 `composition_root.rs`。
- Notification Policy 在每次 SignalMonitor 轮询提交后、同一任务内以独立事务运行；取消沿
  `CancellationToken` 传播，退出时不留 `Executing`。
- 指标：`notification_policy_decisions_total{decision}`、`notice_operations_unknown_total`。

## 9. 测试映射（规格 §17.20）

| §17.20 条目 | 测试 |
| --- | --- |
| 显著度 74/75/76 | `threshold_74_is_below_75_passes_76_passes` |
| 忽略 0/1/多次、下限 5 | `dismiss_penalty_0_1_many_min_delta_5`、`effective_delta_overflow_is_rejected` |
| 22:29/22:30/07:29/07:30、跨午夜、显式时区 | `quiet_hours_boundaries`、`quiet_hours_cross_midnight`、`quiet_hours_fixed_offset_day_rollover`、`rejects_malformed_values_and_startup_boundaries` |
| 配额 5/6、紧急事件、冷却边界、重启一致 | `daily_quota_5_6_normal_and_quota_survives_restart`、`urgent_bypasses_quota_and_quiet_hours`、`cooldown_boundary_12h` |
| 未过门控只写 Inbox/deferred | `failed_gates_never_call_delivery_port`（探针 Port 断言调用次数为 0） |
| `Executing` 恢复为 `Unknown`、不重发、人工处置后新 attempt | `executing_becomes_unknown_on_restart_unknown_is_not_replayed_and_manual_resolution_allows_new_attempt` |
| 显著度达到 `priority_cap` 后恢复 | `topic_that_hits_priority_cap_recovers_on_the_next_signal` |
| DLP | `dlp_strips_credentials_paths_and_long_lines`、`logs_never_contain_headline` |
| 配置 fail-closed | `rejects_malformed_values_and_startup_boundaries`、`config_startup_calls_the_validator`（表驱动：时区、区间、0/负配额、溢出） |

# Drawbacks

- 固定 UTC 偏移不能表达 DST；用户在夏令时切换时需手动改配置。
- 显著度归零的“消费”语义意味着冷却期内的持续变化会重新累计，可能在冷却结束后再触发一次；
  这是刻意选择：冷却抑制频率，不抑制事实。
- 显著度溢出（`Inbox{TooLarge}`）同样按消费处理，因此也会启动冷却：溢出后的 12 小时内
  该主题的普通信号进入 `Cooldown`，紧急信号不受影响。

# Rationale and alternatives

- **独立 `notice_operations` 表 vs 放宽 `operations.task_id`**：放宽会触碰 Phase 8 的 Task 收口
  护栏与所有 `idx_operations_task` 查询，影响面远大于 Phase 20；独立表复用语义而不改不变量。
- **固定偏移 vs IANA 时区**：后者需要新依赖与允许清单变更，#220 明确不允许；固定偏移可确定
  测试且 fail-closed，DST 留作后续 RFC。
- **门控顺序固定 vs 可配置顺序**：顺序影响可观察行为与测试，固定顺序更简单、更可审计。

# Prior art

- 规格 §12 Operations Ledger 与 RFC 0093 的人工核验模型；RFC 0229 的信号键与 DLP 清洗。

# Unresolved questions

- 第一个真实通道（认证、限流、幂等键映射）由该通道的 RFC 决定，本文只固定账本侧契约。

# Future possibilities

- 基于 IANA 时区数据库的 DST 支持（新依赖，需 RFC + 允许清单）。
- 主题级自动聚类（仍是确定性规则，不调用模型）。

# Amendments

- v1（2026-12-18）：初始提案。
- v2（2026-12-19）：§5(4) 明确 `ManuallyClosed` 关闭 Intent、不允许新 attempt，与规格 §12 的
  `Unknown` 不得自动重放语义一致。
- v3（2026-12-19）：§7 明确三条 Inbox 路由位于主服务 Task API 前缀下
  （`/api/inbox`、`/api/inbox/{intent_id}/close`、`/api/inbox/{intent_id}/ignore`）；主服务没有
  鉴权器，英文版曾误写为 trusted-host API，现与中文版一致。`close` / `ignore` 幂等：同一个 Intent
  至多计一次 `dismiss_count`，`ignore` 作用在已 `close` 的 Inbox Intent 上仍计一次；不是 Inbox 事实的
  Intent（含被人工核验关闭的）返回 `404 inbox_not_found`。
- v4（2026-12-19，#258）：§1 与 §2 明确 `Inbox{TooLarge}` 也消费显著度并刷新 `last_notice_at`，
  溢出的主题从 0 重新累计而不是永久停在溢出状态。
- v5（2026-12-19，#259）：§6 明确 `api-key=`、`private_key=`、`authorization=` 与其 `:` 形式
  同等处理，`authorization=<scheme> <token>` 整体替换。
