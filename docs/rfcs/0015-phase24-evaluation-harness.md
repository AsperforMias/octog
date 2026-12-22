---
title: "RFC 0015：Phase 24——评估 Harness 与验收证据契约"
description: "Phase 24 提案：dev-only 评估 Harness、回归数据集、确定性 L0/L1 grader、绑定精确溯源的不可变证据报告、fail-closed 结果语义，以及评估结论与发布决策的显式分离。"
---

简体中文 | [English](0015-phase24-evaluation-harness.en.md)

- Proposal Name: `phase24_evaluation_harness_and_acceptance_evidence`
- Start Date: 2026-12-22
- RFC PR: [octog/octog#15](https://github.com/octog/octog/pull/15)
- Design Discussion: [octog/octog/discussions/7](https://github.com/octog/octog/discussions/7)

# Summary

本 RFC 定义 **Phase 24**：一个独立的 dev-only 评估 Harness（`tools/octog-eval`），用版本化回归数据集运行确定性
grader，并产出绑定精确溯源的不可变证据报告。Harness 只测量和报告；它不授予发布批准、不修改 Agent 行为、不绕过既有
治理，也不增加生产 Runtime 依赖。未来如果引入质量门禁，必须消费这些报告并独立决策。

本 RFC 在同一 PR 中携带规格修订（规格 §15.2、§16、§17）。合入只表示契约被定义，不表示 Phase 24 已排期、实现或
验收，也不改变当前依赖阶段。

# Motivation

Phase 22 已有强结构门禁和安全门禁，但缺少一层机器可读证据，用来证明 Agent 在真实输入上的行为，并把证据绑定到产生它的
代码、数据集、grader、配置和环境。以下事实在 `main@941f42c` 核实：

| 概念 | 状态 | 证据 |
| --- | --- | --- |
| 权限、审批、副作用账本、fail-closed 恢复 | 已覆盖 | `src/kernel/permission.rs`；规格 §10 / §11.5 |
| Outbox 与安静默认通知 | 已覆盖 | `src/runtime/outbox_publisher.rs`、`src/runtime/notice_worker.rs`；默认值见 `src/runtime/notification_policy.rs:43-45` |
| 结构/安全证明 | 已覆盖 | `tools/archcheck`、CI 门禁、规格 §17、56 个测试文件、14 个 migration |
| 持久化后续定时器 | 未覆盖 | `src/runtime/signal_monitor.rs:25` 使用固定 `300_000` ms 轮询；`migrations/` 无持久化 timer store |
| 运行触发事件 Inbox | 语义不同 | `src/adapters/http/inbox_api.rs:27` 是通知 Inbox，不是运行触发 Inbox |
| 评估数据集、grader、shadow、证据报告 | 缺失 | 仓库没有 golden dataset、grader、shadow-eval、hill-climbing、rubric 或 eval dataset 实现 |

RFC 0006 已定义 Phase 23 契约，但 Phase 23 未实现也未验收；根 `Cargo.toml` 仍是 `phase = 22`。因此本提案目标是
**Phase 24**，且不得在 Phase 23 完成自身门禁前进入交付顺序。

# Goals / Non-goals

## Goals

- 位于 `tools/octog-eval` 的 dev-only Harness，在产品依赖 allowlist 之外。
- 首个切片只包含确定性 **L0 invariant** 与 **L1 contract** grader。
- 用真实历史失败、issue 复现和已修复缺陷构建 **Regression Dataset**。
- 不可变证据报告，包含唯一身份、内容完整性、精确溯源，以及唯一显式验证层级标签。
- fail-closed 结果语义，包括 `inconclusive`。
- 清晰职责边界：评估报告事实；发布与演进门禁做决策。

## Non-goals

- 不新增生产 Runtime 接口、评估状态、生产数据库 migration、HTTP 入口或新运行模式。
- 首个切片没有 Golden Dataset 和 Held-out Dataset；二者是独立的未来产物。
- 首个切片不使用 LLM-as-a-judge，未来也永远不能作为唯一验收权威。
- 不做 hill climbing、自动优化，或任何修改 prompt、skill、tool、core 行为的闭环。
- 首个切片不做 Runtime Shadow Mode；未来 shadow 只能是 harness 侧 dry-run adapter 路径。
- 不做持久化定时器和运行触发事件 Inbox；二者保持独立设计。
- 不声称确定性 harness 结果能证明真实 Agent 端到端生产能力。

# Decisions

- **D1——位置**：`tools/octog-eval` 是 workspace 工具 crate。工具 crate 不是产品 crate，继续处于产品依赖
  allowlist 之外（AGENTS.md，“Boundary rules”）。
- **D2——数据集**：第一类数据集是 **Regression**。`Golden`（代表性质量基线）与 `Held-out`（独立验证）是显式保留
  名称，不属于本 RFC 验收范围。回归 case 必须引用来源（test、issue 或已修复缺陷），否则校验失败。fixture 在纳入前
  脱敏。
- **D3——Grader**：P0 提供两个确定性层级。**L0 invariants** 检查权限拒绝、禁止副作用、状态机合法性、账本完整性、
  重启不确定性和 replay 拒绝。**L1 contracts** 依据公共契约检查 HTTP、FSM、存储和 Adapter 行为。每个 grader 纯函数、
  版本化，并报告自身 revision。
- **D4——结果**：`evaluation_outcome` 是 `pass`、`fail` 或 `inconclusive`，fail-closed。发布批准由消费报告的
  Release Gate 独立决定。
- **D5——证据**：每份报告不可变并携带下述 schema。敏感数据规则对数据集和报告同等适用。
- **D6——阶段路径**：Phase 24 在 Phase 23 之后按正常阶段门禁推进。本 RFC 不实现该阶段、不引入依赖，因此不改依赖
  phase 与 archcheck allowlist；Harness 在自己的工具 manifest 中复用既有依赖。

# Contract

## Dataset schema

数据集位于 `tools/octog-eval/datasets/`，用 Git 版本化。每个数据集是一个名为 `dataset.json` 的不可变 manifest 文件；
case 内嵌在该文件中，不保存为独立 case 文件，也不通过路径引用。这是本阶段唯一支持的布局。manifest 只包含语义内容：

- `dataset_kind`：`regression`（本阶段拒绝 Golden / Held-out）。
- `schema_version`：整数，当前为 `1`；未知字段和未知 kind 一律校验失败。
- `content_digest`：manifest 与 case 列表的 Canonical JSON 序列化的 SHA-256；计算输入排除 `content_digest` 字段本身。
- `cases`：有序内嵌 case 列表，每项包含 `case_id`、`origin`、`inputs`、`expected`。

`dataset_revision` 不是 manifest 字段。manifest 无法在不产生循环依赖的情况下包含容纳自身的 commit SHA。因此，Harness 在
运行时从所在 Git checkout 或显式参数解析 `dataset_revision`，验证解析出的 commit 存在，且其跟踪的 `dataset.json`
与实际执行的 manifest 逐字节一致，并把解析结果记录到 Evidence Report。

`case_id` 在同一 dataset 内唯一。`origin` 必须引用存在的受跟踪 test、issue、PR、RFC 或 commit。inputs 与
expectations 不得包含 raw prompt、raw model output、凭据、token 或敏感路径；无法证明 artifact 安全时，脱敏校验
fail-closed。

因此内容身份与 Git 身份相互独立：`content_digest` 标识语义内容，`dataset_revision` 标识本次运行提供的 Git commit。
摘要不匹配、revision 缺失或歧义、数据集未跟踪或已修改，或解析 commit 所跟踪的 `dataset.json` 与执行 manifest 不一致，
都在评估开始前校验失败。

数据集摘要 payload 是移除 `content_digest` 后完整解析的 `dataset.json` 对象，其中内嵌 `cases` array 保持编码顺序。
case 文件路径、文件系统元数据、源 JSON 格式以及源 object key 顺序都不是摘要输入。不存在独立 case 文件集合需要校验。

## Grader interface

每个 grader 声明：

- `grader_id`：Harness 内稳定标识。
- `grader_revision`：grader 实现及其规范的 content digest。
- `layer`：`l0_invariant` 或 `l1_contract`；本阶段拒绝其他层级。
- `required`：结果是否依赖该 grader。

Grader 接收 case、捕获到的执行结果和只读上下文，返回确定性结论（`pass` / `fail` / `inconclusive`）和结构化脱敏原因。
Grader 不得修改 workspace、调用外部系统、产生副作用或读取凭据。

## Canonical digest convention

数据集与报告的 `content_digest` 使用同一约定。摘要输入是
[RFC 8785（JSON Canonicalization Scheme，JCS）](https://www.rfc-editor.org/rfc/rfc8785) 输出的 UTF-8 字节；在
canonicalization 之前从 payload 中排除 `content_digest`。dataset payload 是完整解析且内嵌 `cases` array 的
`dataset.json` 对象；report payload 是 normalized report 对象。摘要是对这些 canonical 字节计算的 SHA-256。

实现必须遵循 RFC 8785，而不是 provider-specific JSON serializer，包括其递归 object key 排序、string 序列化和 number
序列化。特别是，非整数数字使用 RFC 8785 section 3.2.2.3（基于 IEEE 754 binary64 的 ECMAScript
`Number.prototype.toString` 序列化）：有限数字只有一种最短 round-trip 表示，指数形式遵循规定的阈值，负零序列化为
`0`。超出 RFC 8785 数据模型的值（包括 `NaN` 或 `Infinity` 等非有限数字）必须在摘要计算前拒绝，不能由实现自定义
扩展序列化。

数据集与报告校验必须保留每个字段预期的数值域。生产者不得把数值相等但类型不同的表示替换进来以获得不同的 canonical
形式。实现不得哈希文件系统元数据，或包含正在计算的 digest 的 payload。

## Evidence report schema

每次运行写一份不可变报告，包含：

- `repo`
- `commit_sha`
- `evaluator_version`
- `dataset_revision`
- `dataset_content_digest`
- `grader_versions`
- `grader_results`
- `runtime_config_digest`
- `execution_environment`
- `case_results`
- `aggregate_scores`
- `evaluation_outcome`
- `verification_level`
- `report_id`、`execution_id`、`content_digest`

`dataset_version` 和 `grader_version` 必须能唯一解析到实际执行内容；仅凭可变标签不构成证据。`commit_sha`、dataset 和
grader revision 是溯源字段，永远不是复合主键。

身份规则：

1. `execution_id` 在每次完整运行内唯一；`case_result_id` 在其运行的每个 case 内唯一。
2. `report_id` 在每份不可变报告内唯一；重复运行以及不同环境或配置不会合并为同一身份。
3. `content_digest` 覆盖敏感数据过滤后的完整 normalized report payload，并按 canonical digest convention 排除
   `content_digest` 本身。
4. 报告成功持久化后不可变。重跑生成新身份；修正生成引用旧 `report_id` 的新报告，不修改旧报告。

`grader_results` 记录本次运行考虑的完整配置 grader 清单，包含 `grader_id`、`grader_revision`、`required`，以及
`pass` / `fail` / `inconclusive` / `not_run`。`case_results[]` 是一个列表，每项包含 `case_result_id`、`case_id`、
捕获到的执行结果、各 grader 结果和脱敏证据引用。`case_result_id` 在 `execution_id` 内唯一；`case_id` 在
`case_results[]` 内唯一。

required grader 集合由版本化 evaluator manifest 固定，其 content digest 属于 `evaluator_version`。Harness 必须在每次
运行中完整加载 required 集合且每个 grader 恰好一次。缺失、重复、无法加载或不可信的 required grader 使运行变为
`inconclusive`。Manifest 校验在运行开始前拒绝空 required 集合；该配置失败不生成报告或 `execution_id`。`pass` 要求所有 required grader 已运行且产生可信 `pass`；optional grader 可以
补充发现，但不改变该规则。

required grader 结果混合时，结论优先级是确定性的。只要任一 required grader 缺失、重复、无法加载、不可信、`not_run` 或
`inconclusive`，运行即为 `inconclusive`，即使另一个 required grader 返回 `fail`。否则，若所有 required grader 都可信且
至少一个返回 `fail`，运行即为 `fail`。其余情况下，只有所有 required grader 都返回 `pass`，运行才是 `pass`。
optional grader 结果不改变上述规则。

保留规则：

- 默认存储是调用方指定的报告目录，回退到 `target/octog-eval/reports/`；报告不纳入 Git，也不触碰生产存储。
- 本阶段 Harness 不隐式删除报告；本地保留由人工管理。
- 在保留生命周期内，报告必须能按 `report_id`、`execution_id` 和溯源字段检索。

验证层级规则：

- 每份报告携带唯一 `verification_level`，取值仅为 `contract`、`library`、`production wiring`、
  `real integration`。
- 报告文本、摘要和验收材料不得升级声明的层级。

敏感数据规则：

- 数据集和报告具有同等敏感数据边界。raw prompt、raw model output、凭据、token 和敏感路径必须在持久化前拒绝或移除。
- 实现必须定义 detector scope 和允许持久化的 normalized fields。
- 无法证明 artifact 安全时，持久化 fail-closed。

结果语义：

- `pass`：所有 required grader 满足要求。
- `fail`：至少一个 required grader 确认违反要求。
- `inconclusive`：无法形成可信结论，例如执行中断、必要证据缺失或环境要求未满足。

Release Gate 必须把 `inconclusive` 视为未通过。评估不从缺失或不可信证据推断批准；Phase 24 交付物不实现发布决策。

## Execution boundary

- 运行模式：仅本地开发命令；没有 service、daemon、scheduler 或 HTTP 入口。
- 事实 owner：Harness 只拥有报告文件；产品 Runtime 拥有 Task、账本和审批事实，Harness 不得写入。
- 权限强制点：不变。Harness 复用既有 fail-closed 执行路径，不绕过 Permission Handler、Approval 或 Operation Ledger。
- 副作用：除读取 workspace 和写入自己的报告目录外无副作用。
- 取消是显式 abort，不是评估执行：取消的运行在报告持久化前停止，不生成报告或 `execution_id`。相比之下，已经启动后因
  失败、必要证据缺失或环境不满足而中断的运行是完整执行，按结果规则持久化 `inconclusive`。

# Delivery slices

- **P24-A**：Harness 骨架、dataset manifest 校验、回归 case 加载和 fail-closed 脱敏检查。
- **P24-B**：基于既有确定性路径和 scripted fixture 的 L0 invariant grader。
- **P24-C**：基于公共 HTTP、FSM、存储和 Adapter 契约的 L1 contract grader。
- **P24-D**：证据报告持久化、身份与完整性检查、摘要输出和双语运维文档。

每个切片随下述测试交付。Phase 24 只能在 Phase 23 验收后验收，并在 tracking issue 关闭评论中记录精确 SHA 证据。

# Spec revision

- **§15.2**：新增 Phase 24 行——Evaluation Harness；在 dev-only 工具 crate 中复用既有 Tokio / serde /
  serde_json / sha2 能力；不新增产品依赖。
- **§16**：在 Phase 23 后新增 Phase 24 “Evaluation Harness and Acceptance Evidence”，包含上述交付切片与边界；
  契约由本 RFC 定义。
- **§17**：新增 §17.24，即下方 Phase 24 测试矩阵。

# Test matrix

- **T1**：数据集出现未知 kind、未知字段、重复 `case_id`、缺失 origin 或脱敏失败时，按精确路径拒绝。独立 case 文件和
  case 路径引用被拒绝。canonical digest 向量证明 dataset `content_digest` 排除自身，按编码顺序覆盖内嵌 `cases` array，
  并忽略源 JSON 格式。包含 `dataset_revision` 的 manifest 被拒绝。`dataset_revision` 缺失或歧义、数据集未跟踪或
  已修改，或解析 commit 跟踪的 `dataset.json` 与执行 manifest 不一致时，在运行开始前校验失败。
- **T2**：本阶段拒绝 Golden 与 Held-out dataset kind。
- **T3**：L0 grader 能发现权限拒绝、非法状态转换、缺失账本记录和 replay 尝试；每项违规产生 `fail`。
- **T4**：L1 grader 能发现公共 HTTP、FSM、存储或 Adapter 契约违例并产生 `fail`。
- **T5**：执行中断、必要证据缺失和环境不满足产生 `inconclusive`；把 `inconclusive` 当作通过的 Release Gate 测试必须失败。
- **T5a**：一个 required grader 返回 `fail`，另一个 required grader 缺失、无法加载、不可信、`not_run` 或
  `inconclusive` 时，运行结果为 `inconclusive`；所有 required grader 都可信且其中一个返回 `fail` 时，运行结果为 `fail`。
- **T9**：空 required 集合在 manifest 校验时失败，不生成报告或 `execution_id`；校验通过后 required grader 缺失、重复、
  无法加载或不可信产生 `inconclusive`；每份报告记录完整 grader 清单和 required 状态。
- **T10**：显式取消的运行不持久化报告或 `execution_id`；启动后失败的运行持久化 `inconclusive`。
- **T6**：相同 commit 和 dataset revision 的两次运行产生两份不同报告；报告内容变化时 `content_digest` 变化并能发现篡改。
- **T7**：已持久化报告不会被后续运行修改；修正产生引用旧 `report_id` 的新报告。
- **T8**：包含 raw prompt、raw model output、凭据、token 或敏感路径的报告持久化失败；数据集在校验时执行同一规则。

# Drawbacks

Harness 会增加工具 crate、数据集维护工作，以及一个必须与 CI 和阶段验收区分的“通过”定义。如果没有真实回归 case，它可能
退化成冗余的确定性测试。证据契约也刻意不直接回答发布问题，对简单检查而言可能显得间接。

# Rationale and alternatives

- **现在做成 Runtime 原语**：拒绝。评估需要先稳定证据语义，才有资格引入生产状态；Runtime 路径可能形成第二个副作用入口。
- **扩展 Phase 23**：拒绝。Phase 23 已被独立契约占用且未实现；两者耦合会让评估被编排交付阻塞。
- **只有文件、没有身份规则**：拒绝。可变标签和覆盖语义会破坏可审计性。
- **先做 LLM-as-a-judge**：拒绝。非确定性结论无法支撑 fail-closed 验收，并且需要单独的信任模型。

把评估保留为带确定性 grader 的 dev-only 工具，以最小范围获得可审计证据，同时保留全部既有治理边界。

# Prior art

公开的 Agent 工程实践通常把 golden dataset、加权确定性 grader、held-out 验证和 shadow evaluation 与产品行为分开，并把
发布视为消费证据后的门禁决策。本 RFC 采用可迁移结构——显式数据集、分层确定性 grader、不可变证据、fail-closed 结论——同时
拒绝把 transcript capture、自动优化闭环和 Runtime shadow execution 作为首期能力。Discussion 记录了被评估的选项与拒绝理由。

# Unresolved questions

没有阻塞本 RFC 的未决问题。以下内容有意延期，需要单独 RFC 或后续 PR：Golden 和 Held-out dataset 的晋升标准、
harness-only shadow evaluation、持久化定时器、运行触发事件 Inbox 语义，以及消费这些报告的 Release Gate。

# Future possibilities

- 带独立晋升与验证运行的 Golden 和 Held-out dataset。
- 基于 dry-run adapter 的 harness-only shadow evaluation。
- 在单独 RFC 中定义消费证据报告的 Release Gate 契约。
- 基于不可变身份规则的跨运行比较与趋势报告。
