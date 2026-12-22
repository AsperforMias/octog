---
title: "RFC 0293: Product Rename — One Name, octog"
description: "产品更名提案：仓库、产品、crate、二进制、环境变量、Token 与指标统一为 octog，不再保留任何旧名或兼容别名。"
---

简体中文 | [English](0293-product-rename-octog.en.md)

- Proposal Name: `product_rename_octog`
- Start Date: 2026-12-20
- RFC PR: [octog/octog#293](https://github.com/octog/octog/pull/293)

# Summary

仓库已转移到 `octog/octog`，但产品本身仍沿用旧名：根包与二进制、`*-supervisor`、`*-archcheck`、
环境变量前缀、默认数据目录、Scoped Token 前缀、Prometheus 指标名、`[workspace.metadata.*]`、
版权头与全部文档。本 RFC 把这些名字一次性统一为 **octog**，并且不提供旧名兼容别名。

# Motivation

- 一个仓库只对应一个名字。代码、文档、Issue、PR、日志与监控里出现两个名字时，读者需要先弄清
  「哪个指仓库、哪个指产品」，AI 宿主与新贡献者尤其容易写错。
- 旧名已不再对应任何现存的组织或仓库，继续保留只会制造指向不存在地址的链接。
- 兼容别名会让两套名字长期并存，与上一条目标直接冲突；本项目尚无需要迁移的外部部署。

# Proposal

| 对象 | 旧名 | 新名 |
| --- | --- | --- |
| 根包 / 库 / 二进制 | `nature` | `octog` |
| 隔离 crate 与二进制 | `nature-supervisor` / `nature_supervisor` | `octog-supervisor` / `octog_supervisor` |
| 架构门禁二进制 | `nature-archcheck` | `octog-archcheck` |
| 环境变量前缀 | `NATURE_` | `OCTOG_` |
| 默认数据目录 | `~/.nature/workspace` | `~/.octog/workspace` |
| 示例配置 | `config/nature.example.env` | `config/octog.example.env` |
| Scoped Token 前缀 | `nature_scoped_` | `octog_scoped_` |
| Prometheus 指标名前缀 | `nature_` | `octog_` |
| workspace 元数据表 | `[workspace.metadata.nature]` | `[workspace.metadata.octog]` |
| 版权头与 NOTICE | `nature Authors` | `octog Authors` |
| MCP `_meta` 鉴权键与服务器实现名 | `io.nature/authToken`、`nature-mcp` | `io.octog/authToken`、`octog-mcp` |
| 发给 ACP Agent 的客户端名 | `nature` | `octog` |
| 数据库文件与数据目录 lease 文件 | `nature.db`、`nature.lock` | `octog.db`、`octog.lock` |
| 留存审计游标的签名域 | `nature:retention-audit-cursor:` | `octog:retention-audit-cursor:` |
| Skill 审计提交的作者与受管仓库内的配置目录 | `nature <nature@localhost>`、`.nature/` | `octog <octog@localhost>`、`.octog/` |
| Supervisor 默认重建命令 | `-p nature` | `-p octog` |
| archcheck 语料中的 crate 目录 | `crates/nature-core`、`crates/nature-supervisor` | `crates/octog-core`、`crates/octog-supervisor` |
| Supervisor 隔离规则中的业务 crate 名（R2） | `nature-core` | `octog-core` |

规则：

1. 只改名，不改行为：模块结构、API、状态机、门禁规则与测试语义保持不变。
2. 不提供旧名兼容：不读旧环境变量、不接受旧 Token 前缀、不迁移旧数据目录。
3. archcheck 语料与期望输出随改名同步，仍由真实二进制逐字节比较；不手写期望输出。
4. 历史 RFC、CHANGELOG 与语料中的名称一并改为当前名称；它们描述的是同一对象，不保留旧名。

# Breaking Changes

- 已有部署必须同时修改环境变量、二进制路径、数据目录路径与监控查询；旧前缀的 Scoped Token 全部失效。
- `cargo run -p nature`、`cargo run -p nature-archcheck` 等命令改为新的 crate 名。
- MCP 客户端必须改发 `io.octog/authToken`；数据目录内需把 `nature.db` / `nature.lock` 改名为 `octog.db` /
  `octog.lock`（或迁移数据目录）；进行中的留存审计游标失效并重新开始；Supervisor 配置里显式写死的
  `-p nature` 需改为 `-p octog`。

# Alternatives

- **只改文档，代码保留旧名**：#292 已验证这样做之后仓库里仍然两个名字并存，没有解决问题。
- **保留 `NATURE_*` 兼容别名一个版本**：需要额外的配置合并逻辑与删除计划，而当前没有外部部署需要迁移，
  收益为零、成本为一段必须以后再删的代码。

# Verification

- 改名后 `rg -i 'nature|dubbogo'` 在受跟踪文件中为 0 命中。
- fmt、clippy、workspace 测试、archcheck 与其语料测试全部通过；CI 为准。

# Future Evolution

- 若将来出现外部部署，更名类变更必须在 RFC 中写明迁移步骤。
