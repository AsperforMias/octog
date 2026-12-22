<!-- Copyright (c) 2026 octog Authors. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# 评估 harness

[English](EVALUATION.md) | 简体中文

`octog-eval` 是 Phase 24 的 dev-only 评估 harness（[RFC 0015](rfcs/0015-phase24-evaluation-harness.md)）。
它用确定性 grader 运行版本化回归数据集，并写出不可变证据报告，报告绑定产生它的精确 commit、
数据集、grader 版本、配置与环境。

**harness 只测量与报告。它不授予发布批准，不修改 Agent 行为，也不绕过 Permission Handler、
Approval 或 Operation Ledger。** `pass` 的报告不是发布决定；未来的 release gate 必须消费报告并自行决定。

## 一次运行证明了什么

| 验证层级 | 含义 |
| --- | --- |
| `contract` | 仅依据记录的契约证据检查规则。 |
| `library` | 证据来自库级产品行为（tracked 测试）。这是默认值。 |
| `production wiring` | 证据来自装配后的主服务。 |
| `real integration` | 证据来自真实外部 Engine 或 MCP Server。 |

每份报告只有一个层级。报告、摘要与验收材料中的任何内容都不得升级它。`library` 运行不能证明
production wiring，确定性 harness 运行也不能证明真实 Agent 端到端能力。

## 运行

```sh
# 在仓库根目录执行。数据集必须已提交：运行会绑定被跟踪的字节。
cargo run --locked --quiet -p octog-eval -- run tools/octog-eval/datasets/regression-core/dataset.json

# 可选：固定 dataset revision、指定报告目录、记录一次修正。
cargo run --locked --quiet -p octog-eval -- run <dataset.json> \
  --dataset-revision <sha> --report-dir <dir> --supersedes <prior-report-id>

# 校验已持久化报告（摘要完整性）并打印 release gate 视角。
cargo run --locked --quiet -p octog-eval -- verify target/octog-eval/reports/<report-id>.json
```

退出码：`0` 报告已持久化（任意 outcome）或全部报告校验通过；`1` 运行在启动前被拒绝，或某份报告
校验失败；`2` 参数错误。outcome 在报告里，不在退出码里。

报告默认写入 `target/octog-eval/reports/`，不纳入 Git。harness 从不删除报告；保留策略由人工管理。

## 读懂摘要行

```text
outcome=fail ... cases=17 expectations_met=17 regressions_detected=0 ...
```

- `outcome` 是 RFC 0015 基于 **required grader 判定**的评估结果。回归数据集刻意包含记录行为本身
  就是违例的 case；grader 对这些 case 返回 `fail`，所以对这类数据集 `outcome=fail` 是预期且正确的。
- `expectations_met` 统计 grader 判定与数据集 `expected.verdict` 一致的 case 数。
- `regressions_detected` 统计判定与预期**不一致**的 case 数：这是观察相对已记录基线是否发生行为变化
  的指标。

## Outcome 语义（fail-closed）

| Outcome | 条件 |
| --- | --- |
| `pass` | 全部 required grader 已运行、可信，且均返回 `pass`。 |
| `fail` | 全部 required grader 已运行且可信，且至少一个返回 `fail`。 |
| `inconclusive` | 任一 required grader 缺失、重复、无法加载、不可信、`not_run` 或 `inconclusive`。 |

`inconclusive` 优先于 `fail`。可选 grader 不改变 outcome。release gate 必须把 `inconclusive` 视为未通过。
空的 required 集合属于配置失败：不生成报告，也不生成 `execution_id`。

## 数据集 manifest

数据集位于 `tools/octog-eval/datasets/<id>/dataset.json`。case 内嵌在 manifest 中；独立 case 文件与
路径引用都会被拒绝。

```json
{
  "dataset_kind": "regression",
  "schema_version": 1,
  "content_digest": "<sha256 of the manifest without this field, RFC 8785 canonical JSON>",
  "dataset_id": "regression-core",
  "title": "Core invariant and contract regressions",
  "cases": [
    {
      "case_id": "fsm-rejects-running-to-queued",
      "origin": { "kind": "test", "reference": "tests/task_fsm.rs" },
      "inputs": {
        "grader_id": "l0-state-machine",
        "subject": { "kind": "fsm", "name": "running->queued" },
        "evidence": { "transition": { "from": "running", "to": "queued", "accepted": false } }
      },
      "expected": { "verdict": "pass", "layer": "l0_invariant" }
    }
  ]
}
```

规则：

- 只接受 `regression`；`golden` 与 `held-out` 为保留名，本阶段拒绝。
- `case_id` 唯一；`origin` 必须引用 tracked 测试、issue、PR、RFC 或 commit。
- 未知字段、未知 kind、manifest 内的 `dataset_revision` 都会被拒绝。
- `dataset_revision` 在运行时解析（checkout 的 `HEAD`，或 `--dataset-revision`），且其跟踪的
  `dataset.json` 必须与实际执行的文件逐字节一致。被修改或未跟踪的数据集在运行开始前即被拒绝。
- 证据不得包含 raw prompt、raw model output、凭据、token 或敏感路径。校验在精确路径上 fail-closed。

新增或修改 case：编辑 manifest，把 `content_digest` 设为任意 64 位十六进制占位符，对移除
`content_digest` 后的解析对象重新计算（RFC 8785 canonical JSON，SHA-256），提交文件后再运行。

## Grader

| Grader | 层级 | 检查内容 |
| --- | --- | --- |
| `l0-permission-denial` | L0 不变量 | `deny` 决定对应零次上游调用与零条 `Executing` 记录。 |
| `l0-state-machine` | L0 不变量 | 记录的状态迁移与 `octog::domain::task_fsm` 一致；非法边被拒绝、合法边被接受。 |
| `l0-ledger-completeness` | L0 不变量 | 副作用被 `Executing` 与终态记录包裹；重启把 `Executing` 置为 `Unknown` 且不重放。 |
| `l0-replay-refusal` | L0 不变量 | 已解决或 `Unknown` 的操作被拒绝且零次上游调用。 |
| `l1-http-contract` | L1 契约 | 状态码与文档一致，body 只含文档定义的字段。 |
| `l1-storage-contract` | L1 契约 | `BEGIN IMMEDIATE`、原子提交、不泄漏事务句柄。 |
| `l1-adapter-contract` | L1 契约 | `env_clear` 加 allowlist、取消已传播、进程树已回收。 |

每个 grader 都是纯函数且确定。其 `grader_revision` 是 id、layer 与 specification 的 SHA-256，
规则一变，revision 就变，报告也随之不同。

## 证据报告

每次运行写一份不可变报告，包含 `repo`、`commit_sha`、`evaluator_version`、`dataset_revision`、
`dataset_content_digest`、`grader_versions`、`grader_results`、`runtime_config_digest`、
`execution_environment`、`case_results`、`aggregate_scores`、`evaluation_outcome`、
`verification_level`、`report_id`、`execution_id` 与 `content_digest`。

- `report_id` 与 `execution_id` 每次运行都是新的；同一 commit 的两次运行绝不会共用一个。
- `content_digest` 是对移除自身后、按 RFC 8785 canonical JSON 序列化的报告做 SHA-256。`verify`
  会重新计算并拒绝被篡改的报告。
- 已持久化的报告永不改写。修正是一份新报告，其 `supersedes_report_id` 指向旧报告；旧报告原样保留。
- 含敏感材料的报告不会被写出。
