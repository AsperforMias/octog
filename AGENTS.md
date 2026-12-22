# Repository Guidelines

本文件是 **octog 仓库**（GitHub `octog/octog`）的协作与执行规则，适用于所有 AI 宿主与人类贡献者。`CLAUDE.md` 只导入本文件；要改规则请改这里。

规格（spec）是唯一需求事实源：[docs/PROJECT_SPEC.md](docs/PROJECT_SPEC.md)。本文件与规格冲突时，以规格为准，并开 PR 修正本文件。

## 命名约定

- **octog** 是仓库名，也是产品名与代码标识符：根包 / 库 / 二进制 `octog`、crate `octog-supervisor`、门禁二进制 `octog-archcheck`、环境变量前缀 `OCTOG_*`。代码、文档、commit message、PR、Issue 与 AI 宿主的回复中一律写 octog，不出现仓库或产品的其他名称。
- 引用 Issue / PR / RFC 的链接一律用 `https://github.com/octog/octog/...`（或 `octog/octog#编号`）。

## 当前状态

- **Phase 0～19 已完成；Phase 20 已实施并验收，验收以 #249 关闭评论为准；Phase 21 已实施并验收（Skill #273、Tool #274、Core #266），验收以 #221 与 #266 的关闭评论为准；Phase 22 已实施并验收（契约 RFC 0269，父需求 #222，P22-A #277、P22-B #278、P22-C #279、P22-D #280），验收以 #222 关闭评论为准**。仓库不保留阶段报告文件，
  验收证据（精确 SHA、PASS / FAIL / BLOCKED / NOT_RUN）记录在对应 Issue 的关闭评论，
  阶段目标与顺序以 `docs/PROJECT_SPEC.md` §16～§17 为准。
- Phase 19 的契约、SQLite cursor、Feed Adapter、Unix/Windows 目录 Adapter 已交付；#234 已交付
  SignalMonitor、严格 `[[signal_sources]]` 配置与服务装配。Windows 目录 Adapter 由 #239
  收口；按 RFC 0229 A11 分别核实 Linux CI、Windows 本机和 macOS 手动工作流证据。
- “契约存在”“库级实现”“生产装配”“真实外部验证”必须分开描述。当前主服务没有装配所有
  已存在模块；Phase 18 专门收口 Outbox、审批恢复、票据绑定、SSE/监控与 trusted-host Router。
- 不要声称未装配模块已从主服务可达，也不要把 mock、专项测试或历史报告写成当前生产验证。
- `docs/PROJECT_SPEC.md` §18 是 Phase 0 的历史执行记录，不是当前阶段指令。
- 按 §16 顺序实施：**前一阶段验收未通过，不得进入下一阶段**。

## 目录结构

规格 §3.1 定义了目标结构，尚未进入的阶段不要求提前创建文件：

- 根目录是**产品包 `octog`**（`Cargo.toml` 同时声明 `[package]` 与 `[workspace]`，`src/`、`tests/`、`migrations/`、`build.rs` 在根目录，RFC 0291），另保留**项目级元数据**（`README.md`、`README.zh-CN.md`、`LICENSE`、`AGENTS.md`、`CLAUDE.md`、`REVIEW.md`、`SECURITY.md`、`CONTRIBUTING.md`、`CHANGELOG.md`、`CODE_OF_CONDUCT.md`、`rust-toolchain.toml`、`.gitignore`、`.gitattributes`）；本文件与 `docs/PROJECT_SPEC.md` 构成「改代码前必读」的一层，不再维护独立的架构与实施计划文档。
- `docs/`：项目文档的默认存放位置。`docs/PROJECT_SPEC.md` 是规格（唯一需求事实源）；`docs/DEPLOYMENT.md` 是部署与回滚说明；`docs/rfcs/` 存放重大设计提案。
- `src/`（根包 `octog`，库名同为 `octog`，二进制 `octog`）：内部按 `contracts/`、`kernel/`、`domain/`、`runtime/`、`adapters/`、`bootstrap/` 分层。Phase 0 落地 `contracts/`、`domain/`、`kernel/`、`bootstrap/`；Phase 1 已落地 `adapters/engines/{registry,router}.rs`、`adapters/engines/{acp,llm}/` 与 `bootstrap/composition_root.rs`；`runtime/` 随 Phase 3 出现。
- `crates/octog-supervisor/`：独立产品 crate（RFC 0269），与业务 Runtime 隔离；`crates/` 只放这类需要隔离的产品 crate。
- `tools/archcheck/`：架构门禁 crate（二进制 `octog-archcheck`），Phase 0 交付，强制 §3.2 的依赖方向与 §4.6 的 Ports 纯度；扫描范围是根包（根 `Cargo.toml` 声明了 `[package]`）加 `crates/` 下每个产品 crate（按目录发现，新增 crate 自动纳入）；录制语料与负控在 `tools/archcheck/tests/`，来源见 `tools/archcheck/FIXTURES.md`。工具 crate 不属于产品，禁止被 `crates/` 引用。
- `tests/`：跨组件验收测试。运行期数据目录由应用启动时创建，不入库。

## 架构不变量

这些来自规格 §3.2、§4.6、§8、§9、§10、§11，实现时必须可被检查，而不是靠自觉：

1. **依赖方向**：`contracts/` 不依赖任何基础设施 crate；`kernel/`、`domain/` 不依赖 `runtime/`、`adapters/`；`runtime/` 只依赖 `contracts/`、`kernel/`、`domain/`；`adapters/` 实现 `contracts/` 的 Ports。
2. **查询边界**：SQLite 访问只出现在 `adapters/storage/`；装配只发生在 `bootstrap/composition_root.rs`；`main.rs` 只做配置加载与启动。
3. **Ports 纯度**：trait 签名只用领域类型、基础类型与领域错误。禁止 `sqlx::Pool`、`sqlx::Transaction`、`sqlx::Row`、`rusqlite::Connection`、`reqwest::*`、`rmcp::*`、`agent_client_protocol::*`。事务句柄不得外泄，需要同事务语义时由 Adapter 提供语义明确的高层方法。
4. **状态机**：Task 状态迁移只能在 `domain/task_fsm.rs` 定义的合法边内发生；非法迁移返回领域错误，不得静默忽略或强行置位。
5. **原子性**：Task 状态、`task_events`、`outbox` 必须在同一个 `BEGIN IMMEDIATE` 事务内提交；写事务一律 `pool.begin_with("BEGIN IMMEDIATE")`，不用 `pool.begin()`（DEFERRED 会在并发下直接 `SQLITE_BUSY`）。
6. **副作用账本**：可能产生外部副作用的调用必须先提交 `operations` 的 `Executing` 记录，才能发起调用；重启对账发现 `Executing` 必置 `Unknown`，**禁止自动重放**，对应 Task 转 `NeedsHumanCheck`。
7. **审批与锁**：进入 `WaitingApproval` 必须释放资源锁；批准后重新抢锁 + 校验 Worktree `HEAD` + 原子消费 45 秒一次性票据；`HEAD` 漂移或出现未预期变更时不允许放行，转 `NeedsHumanCheck`。
8. **引擎边界**：ACP/MCP 只用官方 Rust SDK，不自实现协议。子进程一律 `env_clear()` + 显式白名单环境变量（Windows 还需 `USERPROFILE` / `APPDATA` / `LOCALAPPDATA` / `TEMP` / `TMP`，只设 `HOME` 不构成隔离）；可执行文件必须按平台解析（Windows 上 npm 装的是 `npx.cmd`，需按 `PATHEXT` 试扩展名）；关闭 Session 必须回收整棵进程树，不能只 kill 直接子进程（Windows 使用 `taskkill /T /F`：Job Object 的 API 全是 `unsafe`，本仓库禁止 unsafe）。
9. **权限强制点**：任何高风险工具调用都必须经过 Permission Handler；不得有绕过路径。Prompt、manifest、单独进程都不是安全边界。
10. **取消传播**：从 Phase 1 起统一使用 `CancellationToken`，传播到所有长生命周期异步流程（ACP 子进程、ModelProvider 请求与流式响应、Tool Loop、Session 生命周期），并定义取消时的资源清理顺序。Phase 0 不要求实现该机制。

## 阶段边界（Phase 21、Phase 22 已验收）

阶段目标与交付物以规格 §16 为准，依赖允许清单以根 `Cargo.toml` 的
`[workspace.metadata.octog] phase` 为准；本文件不另维护一份清单，避免两处打架。

- Phase 20 已按 #247 → #248 → #249 交付 Notification Policy、Notice 账本/Dispatcher、Inbox API 与通知 DLP；
  默认不配置外部通知通道。Phase 21 的契约由 RFC 0268 固定（#221 → PR #268，#262 跟踪）：Skill Tier 写入、
  Tool Docker 验证与 Core 核心变更三条管道都只在 `[evolution]` 已配置时于 `build_persistent` 装配
  （`evolution_skill()` / `evolution_tool()` / `evolution_core()`，计数器 `evolution_metrics()`），没有 HTTP 入口；
  Tool 验证是 Docker Sandbox Adapter 唯一允许的生产装配，Core Worktree 与 cargo 门禁 Adapter 只在同一处装配
  （RFC 0268，规格 §14.1 / §17.6）；Core 没有自动合并路径。Phase 21 验收以 Issue 关闭评论为准。
- Phase 22（已实施并验收，父需求 #222，`main@24c5f9a`）的契约由 RFC 0269 固定（P22-A #277）：独立产品 crate
  `crates/octog-supervisor`、每次启动的 boot identity 与 `/healthz` JSON 身份、有界启动探活、
  禁止重定向、退出分类、显式稳定锚点、至多一次受控回退（reset → 一次重建 → 一次重启）、
  脱敏诊断，以及 Supervisor 与 TaskWatchdog 的分离。
  P22-B（#278）交付 `crates/octog-supervisor` 骨架、archcheck 隔离规则 R1–R4、octog 的 boot identity、
  `/healthz` JSON、退出码 2/3/4 与数据目录 lease；P22-C（#279）交付纯决策核心 `src/domain/decision.rs`
  （探活预算、分类、E0–E6、单次计数、脱敏）；P22-D（#280）交付 Port（`src/contracts`）、真实 Adapter
  （`src/adapters/{process,probe,git,anchor,clock}.rs`）、执行器 `src/bootstrap/run.rs`、二进制
  `octog-supervisor run | anchor --config <file>`、D-01…D-11 集成测试（脚本化假子进程 + 临时 Git 仓库）
  与 `#[ignore]` 的 E-01，并在 `docs/DEPLOYMENT.md` 固定运行方式、锚点写入、退出码与 Windows 重建输出目录。
  RFC 0269 的实施期修订：Windows 默认 `child_env` 补 `SystemRoot`（Winsock 初始化需要）；§7 第 1 步
  子进程树未确认终止（`ChildNotStopped`，退出码 21）不得执行 reset。验收以 #222 关闭评论为准；
  `web-ai-review`、E-01 真实端到端与 Windows 真实子树终止为 NOT_RUN，详见该评论。
- 当前依赖门禁范围为 Phase 22：根 `Cargo.toml` 的 `phase = 22`、`PHASE_SCOPES` 的 Phase 22 行
  （累计清单与 Phase 21 相同——Phase 22 不新增依赖）、`PHASE_TARGET_SCOPES` 的 Windows-only 约束、
  Supervisor 隔离规则（RFC 0269 §11 R1–R4，按 crate 名匹配：`crates/octog-supervisor` 的依赖只能是
  tokio / tokio-util / serde / serde_json / thiserror / anyhow / tracing / reqwest / getrandom（dev 另加
  tempfile），不得依赖 octog / sqlx / rmcp / agent-client-protocol / axum；其他任何产品 crate 不得
  依赖 `octog-supervisor`；`package =` 重命名按真实包名判定）与语料 `v57_phase22_allowlist` /
  `v58_supervisor_depends_on_core_denied` / `v59_core_depends_on_supervisor_denied` /
  `v60_supervisor_storage_dep_denied` 已随 P22-B（#278）交付。此前的 Phase 21 范围：根 `Cargo.toml` 的 `phase = 21`、`PHASE_SCOPES` 的 Phase 21 行
  已知边界：规则按 `package.name` 与依赖键匹配，不解析 `[workspace.dependencies]` 别名或 `path` crate，
  重命名 Supervisor crate 本身不在覆盖范围内（RFC 0269 §11）。
  （累计清单与 Phase 19 相同——Phase 21 不新增依赖；Phase 19 行在 Phase 18 之上增加 RFC 0229 A3
  唯一允许的 Windows-only `cap-primitives`）、`PHASE_TARGET_SCOPES` 的 Windows-only 约束、
  `v51_phase19_allowlist` / `v52_phase19_denied` / `v53_phase19_windows_only_denied` /
  `v54_phase19_cap_std_denied` / `v55_phase21_allowlist` / `v56_phase21_denied`
  语料与规格 §15.2/§16 已对齐。后续阶段引入新依赖时同理按规扩展。
- `uuid` 仅当领域 ID 类型、接口签名或测试确实需要生成/表示 UUID 时引入，不得为预占位而添加；各阶段的完整允许清单在 `tools/archcheck` 的 `PHASE_SCOPES` 表，与规格 §15.2、§16 一一对应。
- 不为了实现方便修改规格里的状态机、锁、审批、账本不变量。
- 前一阶段验收未通过，不得进入下一阶段；验收证据以对应 Issue 的关闭评论为准。

## 架构门禁（固定门禁）

`tools/archcheck`（二进制 `octog-archcheck`）是 Phase 0 交付的强制门禁，**后续每个阶段都必须保持绿色**；它不是可选的辅助脚本，也不允许用 `if:`、`continue-on-error` 或注释放宽。

**运行方式**

- 根目录：`cargo run --locked --quiet -p octog-archcheck`
- 任意目录或子树：`octog-archcheck [--root <dir> | --root=<dir>]`；不带 `--root` 时从当前目录向上找到 workspace 根。
- 退出码：`0` 无违规；`1` 有违规（逐条输出 `文件:行:原因`）；`2` 参数错误。判定只看 exit code，输出用于定位。
- 只读：不写任何文件，可安全地在只读工作区、CI 与一次性副本中运行。

**边界规则（扫描范围）**

- 扫描根包（根 `Cargo.toml` 声明了 `[package]` 时）与 `crates/` 下每个声明了 `Cargo.toml` 的产品 crate，按目录发现，不硬编码 crate 名；新增产品 crate 自动纳入。
- 不扫描 `tools/`、`reference/`、`target/`：`tools/` 是工具 crate，`reference/` 是只读快照。
- 产品 crate（含根包）缺 `src/` 直接失败，不会退化成「扫描 0 个文件」；既没有根包、`crates/` 下也没有任何产品 crate 时同样失败。

**判定内容**

1. 依赖方向（规格 §3.2），包含 `main.rs` 作为根层的限制（只允许 `contracts`、`bootstrap`）。
2. `contracts/` 的 Ports 纯度与外部 crate 白名单（规格 §4.6）；注释与字面量里的同名词不算，代码中以任何路径形式出现的都算。
3. 存储驱动只出现在 `adapters/storage/`（规格 §11.1）。
4. `bootstrap/` 中只有 `composition_root.rs` 可以引用 `adapters/`。
5. 每个产品 crate 的直接依赖落在**当前阶段**的允许清单内（规格 §15.2、§16）。清单判定覆盖 `[dependencies]`、`[dev-dependencies]`、`[build-dependencies]` 以及它们各自的 `[target.<spec>…]` 形式；`[workspace.dependencies]` 不计入，因为根上声明版本不构成产品 crate 的依赖，真正使用它的 crate 必须在自己的表里列名。`tools/` 下的工具 crate 不受该清单限制，但不得被 `crates/` 引用。
6. Supervisor 隔离（RFC 0269 §11，R1–R4）：`crates/octog-supervisor` 只能依赖自己的允许清单，不得依赖 octog、存储驱动或协议 SDK；其他产品 crate 不得依赖它。违规输出带规则编号（`violates R1/R2/R3/R4 (RFC 0269 §11)`）。
7. Spec §3.1 一致性：解析 `docs/PROJECT_SPEC.md` §3.1 的架构树，校验每条路径是否存在且类型（文件/目录）一致；注释带 `[planned]` 的条目跳过并在通过输出中计数。真实生产根还执行反向覆盖：`src/adapters/` 下的实际目录必须出现在 §3.1 或反向 allowlist 中。违规输出 `docs/PROJECT_SPEC.md:<行号>` 与实际路径。

**扩展契约（改门禁时必须同时做到）**

- 每条新规则或行为变化都要有对应语料：新增或修改 `tools/archcheck/tests/fixtures/vNN_*/{tree,expected}`，同步 `FIXTURES.md` 的用例行与「把这项检查改坏时哪个用例会失败」的负控行，并让 `EXPECTED_CASES` 等于实际用例目录数。
- 语料经公开入口 `run()` 逐字节比较 exit code / stdout / stderr，不测内部 helper；期望输出必须由真实二进制生成，不得手写猜测。
- 进入新阶段、引入该阶段依赖时，必须在**同一个 PR** 内把允许清单相位化，并同步规格 §15.2/§16；否则 architecture job 会直接失败。

**依赖允许清单的相位机制（不要另造一套）**

- 唯一阶段事实来源是根 `Cargo.toml` 的 `[workspace.metadata.octog] phase`；`tools/archcheck` 的 `PHASE_SCOPES` 表按阶段给出**累积**的依赖与 dev-dependency 清单。
- 缺键 = Phase 0（最严的那一行）：漏写或写回退只会让门禁更严，不会放行后续阶段的依赖。
- 当前门禁实现的取值范围只到 Phase 22；Supervisor 的依赖另受 R1–R4 逐 crate 约束（见「阶段边界」），它的 manifest 只按 R1 判定、不再重复按阶段行判定。后续阶段引入该阶段依赖时，必须在同一前置 PR 中扩展
  允许范围和累计清单。非整数或超出已实现范围都以 `exit 1` 失败，并打印允许集合。
- 引入新依赖的动作固定为三处同 PR：根 `Cargo.toml` 的 `phase`、`PHASE_SCOPES` 的对应行、规格 §15.2「引入阶段」列/§16 交付物。
- 现有语料 `v28_phase1_allowlist`、`v29_phase1_denied`、`v30_phase_undefined`、`v31_phase_not_integer` 分别钉住「放行」「拒绝」「越界阶段」「非整数阶段」四种行为；`v32_target_dep_denied`、`v33_target_dev_dep_denied`、`v34_build_dep_denied` 钉住三类非顶层依赖表的拒绝，`v35_phase_undeclared` 钉住「未声明阶段回退到 Phase 0」。

## 技术约束

- **工具链**：`rust-toolchain.toml` 固定 `1.95.0`，含 `rustfmt`、`clippy`。缺组件先 `rustup component add`，不得跳过检查。
- **存储**（Phase 4 起）：`sqlx 0.9`，`default-features = false` + `runtime-tokio`、`sqlite-bundled`、`macros`、`migrate`。不要用 `sqlite` feature（会连带开启 `sqlite-load-extension`，0.9 起是 `unsafe` API）。连接配置、`synchronous`、迁移与 `SQLX_OFFLINE` 要求见规格 §11.1。
- **时间与摘要**：时间统一存整数 epoch 毫秒；`args_hash` 必须基于 Canonical JSON 的 SHA-256，不得直接对任意序列化结果哈希。
- **SDK 版本**：不要凭印象写 SDK API、crate 版本或 feature。落地前查官方文档与 release，并记录核实日期；未确认的 API 先做最小 Spike。

## 验收命令

每个阶段验收（根目录执行，全部必须真实通过；Phase 0 的同一组命令见规格 §18.3）：

```
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked --quiet -p octog-archcheck
```

测试隔离检查（规格 §3.3 的 TI-1 / TI-2 规则，由 CI 的 `test-isolation` job 运行）：

```
cargo run --locked --quiet -p octog-archcheck --bin octog-test-isolation
```

新增命令先确认在本地可复现，再写入本文件与 CI。

CI 另有一条 fail-closed 的 `Verify sqlx offline metadata` 检查：当根包或 `crates/` 下的 manifest 出现 `sqlx` 依赖时要求提交与 `SQLX_OFFLINE=true` 一致的 `.sqlx/`；当前 Phase 4 已引入 `sqlx`，必须实际通过该检查，不能走 not-applicable 分支。它是 CI 附加门禁，不属于本地验收命令。

## 语言规则

仓库里同时存在中文与英文文本。对外默认使用英文，中文翻译并存，按位置区分，不要混用：

| 位置 | 语言 | 同步要求 |
| --- | --- | --- |
| 代码（`src/**`、`tests/**`、`crates/**`、`tools/**`、`.github/**` 的脚本、配置与模板） | **英文** | — |
| `README.md` / `README.zh-CN.md` | 英文 / 中文 | 两份内容同步 |
| 运维与索引文档（`docs/README.md`、`docs/API.md`、`docs/CONFIGURATION.md`、`docs/DATA_LAYOUT.md`、`docs/DEPLOYMENT.md`、`docs/TROUBLESHOOTING.md`）与对应 `*.zh-CN.md` | 英文 / 中文 | 两份内容同步 |
| `docs/rfcs/NNNN-*.md` / `NNNN-*.en.md` | 中文 / 英文 | 两份内容同步 |
| `docs/PROJECT_SPEC.md` | 中文（英文翻译另行提交） | 与实现及规格修订保持一致 |
| Issue 标题与正文、PR 标题与正文、Discussion 主帖与评论、commit message | **英文** | 可附中文翻译，但不替代英文正文 |
| 协作文档（根 `AGENTS.md`、`.github/workflows/AGENTS.md`、`CONTRIBUTING.md` 等） | 中文（现状） | 面向外部读者的结论需可被英文读者理解 |

1. **代码一律英文**：标识符、行注释、文档注释（`//!`、`///`）、日志与错误文案、测试断言消息都用英文。源码里不写中文注释；需要中文解释时写到 `docs/` 或 PR 说明里。自查（POSIX / macOS / Git Bash 均可，不依赖 GNU `grep -P`，输出为空即通过）：
   `find crates tools .github -type f \( -name '*.rs' -o -name '*.toml' -o -name '*.yml' \) -exec perl -CSD -ne 'print "$ARGV:$.:$_" if /\p{Han}/; close ARGV if eof' {} +`
   （`close ARGV if eof` 不能省：`$.` 在 `@ARGV` 各文件之间不自动归零，去掉后第二个文件起报的是累积行号。）
2. **README 英文默认、中英各一份**：`README.md` 为英文主版本，`README.zh-CN.md` 为中文版本。改一份必须在同一 PR 内改另一份，两份顶部都保留语言切换链接。
3. **RFC 中英各一份**：每份 RFC 提交 `docs/rfcs/NNNN-name.md`（中文）与 `NNNN-name.en.md`（英文），编号相同、内容语义一致，见 [docs/rfcs/README.md](docs/rfcs/README.md)「语言要求」。只有一份的 RFC 不进入评审。
4. **Issue、PR 标题与正文、Discussion 一律英文**：标题沿用约定式提交格式（`feat:`、`fix:`…），正文按 `.github/pull_request_template.md` 用英文填写，检查项也用英文勾选。Issue 与 Discussion 用英文书写，可附中文翻译但不能替代英文正文。
5. **commit message 一律英文**：与 PR 语言保持一致，避免仓库历史里中英混排。本规则自写入起生效，历史提交不追溯改写。
6. **文档英文优先**：运维与索引文档以英文为默认主版本，并在同名 `*.zh-CN.md` 保留中文翻译；新增或修改文档必须同步两份。`docs/PROJECT_SPEC.md` 目前仍为中文，英文翻译另行提交；在英文版落地前，规格修订保留中文并可在 PR 中附英文摘要。

## 代码风格

- `cargo fmt --all -- --check` 无差异；`cargo clippy --locked --workspace --all-targets -- -D warnings` 无告警。
- 新增文件头两行：`// Copyright (c) 2026 octog Authors.` 与
  `// SPDX-License-Identifier: Apache-2.0`（完整许可证正文见根 `LICENSE`，不要求逐文件复制）；
- 公共 API 必须有文档注释；涉及审批、权限、凭据、恢复的分支要注明强制点与失败语义。
- 错误分类明确：领域错误用 `thiserror` 枚举，边界层再用 `anyhow` 补充上下文；不用字符串匹配传递控制流。
- 注释只写非显而易见的意图（为什么这样强制、失败会怎样），不复述代码；注释、文档注释、日志与断言消息一律英文。

## 测试规则

- 测试保护可观察行为与安全不变量；不为提高覆盖率堆无断言测试。
- 必须覆盖失败路径：取消、超时、部分失败、重试、幂等、崩溃恢复、权限拒绝。规格 §17 列出了各阶段的最低测试矩阵。
- 时间、并发、文件系统相关的测试要避免脆弱断言；必要时注入可控时钟或临时目录。
- mock 与脚本夹具只证明本地处理，不代表真实 Engine、真实 MCP Server 或真实宿主已验证；PR 中如实说明验证边界。
- 修复可复现缺陷时先加回归测试。

## 公开文档内容

本仓库是公开仓库，合并内容即永久公开记录：

- 不写客户、合作方或内部项目名称，改用中性表述。
- 不链需企业 SSO 的内网文档、内部聊天或工单；引用只用公开 issue / PR / RFC / 上游文档。
- 文档中的代码示例必须与规格一致；规格改了要同步相关文档。

## 安全与日志

- 日志、事件、Trace 不得包含凭据、Token、完整 Prompt、模型输出或敏感路径。
- 子进程只获得完成任务所需的访问能力；Scoped Token 必须绑定 task_id / session_id 且有 TTL。
- 安全漏洞按 [SECURITY.md](SECURITY.md) 私下报告，不开公开 issue。

## 提交与 PR

- 提交标题用约定式提交：`feat:`、`fix:`、`docs:`、`chore:`、`refactor:`、`test:`；**标题与正文用英文**（见「语言规则」）。
- PR 标题与正文一律英文，说明动机、行为/接口/文档/测试变化、破坏性变更、实际执行的验证命令与结果，并填写 `.github/pull_request_template.md`。
- 报告验证时写明被测 commit 与具体检查；更早的绿色运行不代表当前改动通过。
- 不要伪造 `cargo` / 测试 / 架构检查结果；未运行的检查要明说。

## CI

改动 CI 前先读 [.github/workflows/AGENTS.md](.github/workflows/AGENTS.md)。CI 只自动化本文件记录的命令，且为 fail-closed：workspace、架构门禁或 sqlx 离线元数据缺失时直接失败，不使用 `if:` 跳过或 `continue-on-error` 兜底。
