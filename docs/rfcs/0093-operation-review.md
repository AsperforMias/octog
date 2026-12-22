---
title: "RFC 0093：Operations Ledger 人工核验与 fail-closed 收口"
description: "RFC 定义 Phase 8 的人工核验记录、不确定副作用的收口护栏，以及资源释放的事务语义。"
---

简体中文 | [English](0093-operation-review.en.md)

- Proposal Name: `operation_ledger_human_review`
- Start Date: 2026-12-16
- RFC PR: [octog/octog#93](https://github.com/octog/octog/pull/93)

# 摘要

Phase 8 补齐 Operations Ledger 契约缺失的最后一段：为 `Unknown` 外部副作用建立可审计的人工决定。
本提案新增 Operation 核验记录、Task 收口护栏，以及 `NeedsHumanCheck` Task 持有资源的原子释放语义。
它只改变持久化与恢复语义，不新增外部副作用、Agent Engine、权限模型、HTTP API 或部署能力。

# 动机

当前账本可以持久化 `Succeeded`、`Failed` 与 `Unknown`。启动对账能正确地把不确定副作用的 Task
迁移到 `NeedsHumanCheck`，并禁止自动重放。但契约没有定义人工如何把证据变成最终结果，也没有定义
资源锁、票据和 Approval 何时可以释放。因此出现一个不可避免缺口：Phase 7 能暴露挂起状态，却无法
安全收口 Operation，也无法审计其证据。

Phase 8 因此补齐 Phase 4 Operations Ledger 边界，而不是打开新的产品面。本提案把 `Unknown` 当作
尚未证明的事实，不允许审查者直接改写成另一个状态。
# 用户级说明

审查者检查证据后，必须选择且只选择一个结果，并把决定与 Operation 一起持久化。证据必须使用规格
§11.4 已定义的三种类型之一：只读外部查询、幂等结果查询或人工凭证。允许的结果是：

- `ConfirmedSuccess`：证据证明成功；Task 只有在 Scheduler 正常重新校验后才回到队列。
- `ConfirmedFailure`：证据证明失败；Task 以 `Failed` 收口。
- `ManuallyClosed`：人工决定不再追认不确定结果；Operation 保持 `Unknown`，Task 以 `Cancelled` 收口。

没有允许路径能在 Operation 保持 `Unknown` 时把它设成 `Succeeded` 或 `Failed`；没有路径能把已核验
的 `Unknown` 改回 `Executing`；也没有路径能在 Task 状态与审计事件提交前删除核验记录。

只有持久化核验、Operation 收口、Task 迁移和审计事件的同一事务提交后，才能释放 Task 持有的资源。
提交失败时，Task 保持挂起，资源保持原状。后续对账仍然幂等。
# 技术级说明

## 数据模型

迁移先给 `operations` 增加核验状态，再新增规格 §11.4 已起草的不可变核验记录表：

```sql
ALTER TABLE operations
  ADD COLUMN review_status TEXT NOT NULL DEFAULT 'Unreviewed'
  CHECK (review_status IN ('Unreviewed','ConfirmedSuccess','ConfirmedFailure','ManuallyClosed'));

CREATE TABLE operation_reviews (
    review_id       TEXT PRIMARY KEY,
    operation_id    TEXT NOT NULL REFERENCES operations(id),
    reviewer        TEXT NOT NULL,
    reviewed_at     INTEGER NOT NULL,
    review_outcome  TEXT NOT NULL CHECK (review_outcome IN
                      ('ConfirmedSuccess','ConfirmedFailure','ManuallyClosed')),
    evidence_type   TEXT NOT NULL CHECK (evidence_type IN
                      ('ReadOnlyExternalQuery','IdempotentResultQuery','HumanVoucher')),
    evidence_ref    TEXT NOT NULL
);

CREATE INDEX idx_operation_reviews_operation
  ON operation_reviews(operation_id);
```

`evidence_ref` 是持久化的证据摘要或受控引用，绝不是完整 Prompt、模型输出、凭据、Token 或不受限制
的敏感路径。`reviewer` 是可信宿主边界提供的操作者身份；Phase 8 不新增公开端点。核验表只允许追加。
Operation 进入非 `Unreviewed` 状态后，再次核验必须拒绝。

SQLite 仍是唯一存储驱动，并继续被限制在 `adapters/storage/`。Phase 8 依赖允许清单是 Phase 7 的
累积集合，没有新增项。
## Repository 契约

一个存储边界方法拥有完整事务迁移。入参包含 Operation 与 Task id、核验结果、证据类型和引用、脱敏
的审查者身份、epoch 毫秒核验时间、显式 Task Event，以及可选 Outbox Event。事务句柄或基础设施类型
不得跨越 Port。

融合的 `BEGIN IMMEDIATE` 事务按以下顺序执行：

1. 加载 Operation 与 Task；仅当 Operation 是 `Unknown`、`review_status` 是 `Unreviewed`，且 Task 是
   `NeedsHumanCheck` 时才接受请求。
2. 插入一条包含证据类型和引用的核验记录。
3. 条件更新 `operations.review_status`；`ManuallyClosed` 保持 Operation 状态 `Unknown`，确认结果则
   设置 `Succeeded` 或 `Failed` 以及 `completed_at`。
4. 通过既有 FSM 规则迁移 Task：`ConfirmedSuccess` -> `Queued`；`ConfirmedFailure` 或
   `ManuallyClosed` -> `Cancelled`。
5. 在同一事务写入 Task 审计事件和可选 Outbox Event。
6. 释放该 Task 的资源锁、未消费票据和打开的 Approval，并把清理结果写入脱敏事件载荷。
7. 原子提交或整体回滚上述内容。

条件更新没有影响预期行数时，返回前置条件失败并回滚事务。Task 迁移必须复用 `TaskStateMachine`；
调用方不得直接写 Task 状态。事件和日志不得携带原始证据内容、Prompt、模型输出、凭据、Token 或
敏感路径。

## 账本护栏

Task 离开 `NeedsHumanCheck` 或进入终态前，其每个 Operation 必须已核验或已有已证明结果。持久化护栏
在与状态迁移相同的事务中判断：

- 任何 `Executing` Operation 阻止终态收口。
- 任何没有非 `Unreviewed` 核验状态的 `Unknown` Operation 阻止终态收口，并且只允许成功核验后的
  `NeedsHumanCheck -> Queued` 边。
- `NeedsHumanCheck -> Queued` 前必须存在确认核验；人工关闭使用 `NeedsHumanCheck -> Cancelled` 边，
  并保持 Operation 状态 `Unknown`。
- 既有 FSM 非法迁移仍然非法，包括从 `NeedsHumanCheck` 直接到 `Running`。

护栏是额外的 fail-closed 检查，不替代 FSM，也不替代在其他强制点已有的审批与票据校验。
## 安全与失败语义

可信边界必须在调用 Port 前认证审查者；Phase 8 既不新增公开 HTTP 路由，也不接受匿名核验身份。
证据负责证明外部事实，但完整证据内容不是日志事件。确认成功不会抹除不确定性历史：原始 `Unknown`
生命周期、核验记录、审查者决定和清理事件都必须仍可查询。

事务任何一步失败时，Operation 保持未核验、Task 保持 `NeedsHumanCheck`，资源保持不变。提交前进程
崩溃由既有启动恢复规则处理，不可能留下半个核验。前置条件失败后能否重试，取决于失败事务没有留下
持久化行；Operation 状态和条件更新共同保证这一点。

## 可观测性

Task Event 记录稳定类别：核验结果、证据类型、Operation id、Task id、审查者角色或脱敏身份、资源
清理结果，以及摘要/引用标识。事件不得包含证据正文或供应商输出。现有指标应能区分核验成功、核验
失败、人工关闭和被拒绝的核验尝试，同时不扩大载荷采集范围。

## 迁移

迁移是增量式的，必须能在既有 Phase 7 数据库上执行。既有 Operation 回填为默认值 `Unreviewed`。
启动对账继续把 `Executing` Operation 标成 `Unknown` 并挂起所属 Task。迁移后，这些 Task 保持挂起，
直到提供有效核验。不确定 Operation 没有自动迁入终态的路径，也没有重放路径。
# 缺点

这使恢复收口成为显式的人工流程，而不是允许操作者通过数据库编辑清理挂起 Task。短期成本是新增
一次迁移、一个 Port 方法和一组测试。收益是每个不确定副作用的终局答案都有持久化证据和可审计
行为者；这正是现有账本无法提供的能力。

# 理由与备选方案

- 继续留给 Future RFC：否决。挂起状态已经交付；没有证据的终态收口违背账本的 fail-closed 目标。
- 允许直接数据库管理：否决。它会绕过 FSM、事务护栏、审计和资源清理顺序。
- Phase 8 增加公开核验 API：否决。宿主集成可以在认证操作者后调用该契约；过早增加 API 会扩大
  信任面。
- 把证据保存进账本：否决。保存外部工件会放大保留、隐私和容量风险；有界引用或摘要足以审计决定。

# 先例

本提案沿用仓库 Operations Ledger 的恢复模型：不确定外部调用标记为未知并挂起等待人工检查，而不是
自动重试。它也沿用审批模式：把决定绑定到已验证证据，并原子记录状态迁移。

# 未决问题

无。审查者身份的具体表示和事件字段名属于实现细节，必须受本契约和既有脱敏规则约束。

# 未来可能性

在账本语义交付后，后续契约可以通过既有服务边界暴露认证后的核验工作流。任何此类 API 都必须复用
本 Port、相同的证据约束和相同的 fail-closed 事务护栏；不得在 Handler 内执行状态迁移。
