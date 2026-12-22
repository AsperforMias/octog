# octog 故障排查

简体中文 | [English](TROUBLESHOOTING.md)

本文把当前已实现的失败信号整理成运维可执行的判断路径。它不引入新的恢复动作；副作用账本中的
`Executing` 一律转 `Unknown`，禁止自动重放。任何失败都不要删除 `OCTOG_DATA_DIR` 来“修复”状态。

## 主服务启动失败

主服务按退出码报告确定性失败，不要解析 stderr 来做控制流。

| 退出码 | 含义 | 检查与处理 |
| --- | --- | --- |
| `0` | 正常退出或优雅停机 | — |
| `1` | 未分类错误或环境失败 | 查看 stderr 的 `Error:` 行；确认文件系统、权限和运行环境 |
| `2` | 配置加载或校验失败 | 对照 [CONFIGURATION.zh-CN.md](CONFIGURATION.zh-CN.md)；错误只命名变量、字段或键 |
| `3` | `<data_dir>/octog.lock` 指向的 pid 仍存活 | 停止另一个 octog 实例。确认不是 octog 后才可删除 lease 文件 |
| `4` | 监听地址被占用 | 释放 `OCTOG_SERVICE_BIND` 上的端口，或换一个 loopback 地址 |

lease 接管依赖硬链接。FAT/exFAT 不支持硬链接，启动会以退出码 `1` 拒绝；请使用支持硬链接的文件系统。
强杀后残留的 lease 会被保守接管；pid 复用时宁可拒绝启动，也不要误接管。

## 健康检查与模型 Engine

- `/healthz` 返回 JSON，不要继续匹配纯文本 `ok`。`commit` 是 `unknown` 通常说明二进制编译时没有
  注入有效 `OCTOG_COMMIT`。
- `/readyz` 返回 503 表示存储不可用，不要转发流量；检查数据目录所在磁盘、权限和 SQLite 文件。
- 服务启动但模型不可用时，先确认 `OCTOG_LLM_BASE_URL` / `OCTOG_LLM_MODEL` 成对出现，再确认
  `OCTOG_LLM_API_KEY_ENV` 命名的变量存在。Supervisor 模式下还必须确认这些变量都在 `child_env` 里。
- 主服务没有认证和 TLS。如果需要外部访问，必须在交付真实认证边界之前停止部署，而不是绕过
  trusted-host 的 401。

## Supervisor 失败

`octog-supervisor` 是一次有界运行。子进程退出码 2/3/4 会映射到 Supervisor 的 13/12/11；
探活超时、重定向、spawn 失败和取消分别对应 17/16/14/10。

| 退出码 | 含义 | 处理 |
| --- | --- | --- |
| `2` | Supervisor 自身配置或预检失败 | 检查 `managed_root`、`checkout`、`bind`、`child_env` 和路径格式 |
| `10` | 操作者取消 | 等待有界终止完成；确认没有残留 `octog` 或 `cargo` 进程后再重试 |
| `11` / `12` / `13` | 端口、数据目录 lease 或子进程配置冲突 | 按主服务退出码 4/3/2 对应处理 |
| `14` / `15` | 子进程无法启动，或以其他代码退出 | 检查 `child_command` 和子进程 stderr；不要把任意退出码解释成健康 |
| `16` / `17` | 探活收到重定向，或预算内没有健康身份 | 检查代理、反向代理和 `/healthz` 探针；Supervisor 禁止重定向 |
| `20` | E0–E6 拒绝回退 | 看 diagnostics 中的规则名；先人工修复工作区、锚点或提交拓扑 |
| `21` | 子进程树未确认终止，或 reset/re-check 失败 | 不要执行 reset。先确认进程消失，再人工检查受管检出 |
| `22` / `23` | 唯一重建失败，或重建后仍不健康 | 保留 diagnostics 和数据目录；人工决定下一步，不自动重试 |
| `24` / `25` | `HEAD` 身份不可证明，或阶段协议违规 | 检查 Git 仓库和构建注入；不要手工伪造锚点 |

### 写锚点失败

`anchor` 退出码 30–34 分别表示：服务身份无效、`HEAD` 已是稳定提交、`HEAD^` 不是运行中提交、
Git 失败、锚点写入失败。锚点只应在候选已检出且稳定版仍在运行时写入；`HEAD` 漂移时不要覆盖
`<data_dir>/supervisor/stable.json`。

### Windows 特别事项

- 正在运行的 exe 会锁住文件。重建必须使用独立 `--target-dir`，并让 `child_command` 指向该目录里的
  二进制。
- `taskkill /T /F` 是尽力而为。若 diagnostics 是 `ChildNotStopped`，不要 reset；先确认进程树已消失。
- `.cmd` / `.bat` 包装器不会被解析。需要时写完整可执行文件路径。
- 子进程 stdout/stderr 只有在 Supervisor 自己连接终端时才继承；重定向时会被丢弃。

## 数据与回滚

- SQLite 使用 WAL。备份和迁移数据目录时不要只复制 `octog.db`；应停机后保留数据库及其 companion
  files 的一致副本。
- 回滚旧二进制时，如果数据目录包含更高版本迁移，旧版本会因 `VersionMissing` 拒绝启动；迁移内容被
  改写会因 `VersionMismatch` 拒绝启动。回滚前先核对迁移清单。
- 优雅停机最长约为 `OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS` 的 3 倍；脚本等待上限应按此设置。
- SSE 慢消费者会跳过错过的事件，不重排、不回放。需要精确状态时调用 Task API 重新同步。
- Evolution Core 的 Worktree 含未提交内容、`target/` 之外被忽略文件，或请求最终为
  `NeedsHumanCheck` 时，不会被自动清理。必须人工检查后再 `git worktree remove`。

## 架构门禁失败

`cargo run --locked --quiet -p octog-archcheck` 返回非零时，输出按 `文件:行:原因` 定位。先按规格的
依赖方向、Ports 纯度和当前 Phase 依赖清单修复代码；不要用注释、宏绕过或放宽 CI 来消除失败。
测试夹具期望必须由真实二进制生成。

