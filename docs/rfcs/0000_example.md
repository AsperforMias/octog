---
title: "RFC 0000: Proposal template"
description: "RFC 模板：提案说明、动机、技术方案、备选方案与未决问题。"
---

简体中文 | [English](0000_example.en.md)

> 每份 RFC 都提交中英文两个文件（`NNNN-name.md` 与 `NNNN-name.en.md`）。新建 RFC 时
> 复制**两份模板**，并保证两种语言的内容一致；详见 [RFC 流程](README.md)。

- Proposal Name: （填写唯一标识，例如 `my_awesome_feature`）
- Start Date: （填写今天的日期，YYYY-MM-DD）
- RFC PR: [octog/octog#0000](https://github.com/octog/octog/pull/0000)

# Summary

用一段话说明提案。

# Motivation

为什么要做？支持什么场景？期望得到什么结果？如果涉及项目设计中的约束（个人终端 / 单组织服务、个人交互 / 无人值守模式），在此说明。

# Guide-level explanation

假设该提案已经合入，向用户或贡献者讲解它：

- 引入新的命名概念；
- 主要通过例子说明功能；
- 说明用户应如何理解与使用；
- 适用时给出迁移指引、告警或错误信息；
- 适用时说明新老用户的差异。

# Reference-level explanation

RFC 的技术部分。写到足够详细，使：

- 与现有特性的交互清晰；
- 实现路径清晰；
- 重要边界情况有例子覆盖；
- 兼容性、持久化与 API 影响明确。

回到 Guide-level 的例子，解释详细设计如何支撑它们。涉及执行边界时，明确写出：运行模式、事实 owner、权限强制点与绕过路径、旧执行 fencing、`unknown` 对账、Workspace 生命周期、凭据来源、事件与观测的实际可见范围。

# Drawbacks

为什么不应该做这件事？

# Rationale and alternatives

- 为什么这是备选方案中的最优选择？
- 还考虑过哪些设计？
- 为什么没有选择那些方案？
- 不做这件事的影响是什么？

# Prior art

讨论项目内、相邻工具或其他社区中的相关工作。没有先例也请如实说明，新设计仍然有价值。

# Unresolved questions

- 合并本 RFC 前需要解决哪些部分？
- 哪些相关问题有意排除在范围外？
- 哪些后续决策可能需要单独的 RFC？

# Future possibilities

描述该提案的自然扩展及其对路线图的潜在影响。本节放有用但不属于本 RFC 验收范围的想法。
