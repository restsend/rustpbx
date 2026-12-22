# RustPBX 工程规范

对 RustPBX 全部仓库生效：`rustpbx`（core）、`rustpbx-cc`、
`rustpbx-wholesale`、`rustpbx-commerce`。英文版：
[engineering_guidelines.md](engineering_guidelines.md)。
评审时按编号引用（如「违反 §10.2」）。规则优先于个人风格；
与上游依赖/约束冲突时开 issue。

## 1. 协作（先 issue）

- 1.1 重大功能 = 先 issue 后 PR：新协议面（SIP/SIMPLE/媒体）、新配置域、新 addon、库表变更、呼叫/会话控制流变更、wire 或报表口径变更。issue 写清：动机、设计要点、RFC 依据（§10.1）、验收闸门（§12.2）。
- 1.2 设计在 issue 里与维护者对齐后才提 PR；未确认的重大 PR 直接关闭。
- 1.3 不接受大批量 PR。一个 PR 一个主题；特性不得混批量机械改动（重命名、格式化、依赖升级）；批量改动本身也要先开 issue。
- 1.4 PR 描述回链 issue，并列出已跑的闸门。
- 1.5 推送共享分支与发布节奏由维护者决定；禁止对共享分支 force-push。

## 2. 提交

- 2.1 Conventional Commits：`type(scope): summary`。类型：feat、fix、refactor、perf、test、docs、build、revert、chore。scope = 域/模块（`fix(rwi):`）。
- 2.2 只用英文：提交信息、注释、doc 注释、标识符、日志与错误字符串。中文只进 `_zh` 文档（§14.1）。
- 2.3 一个逻辑变更一个提交。不逐文件提交、不提交 `wip`/调试快照——fixup 在合入前 squash。
- 2.4 不出现任务代号、工单号、活动名称、人名。
- 2.5 依赖升级是独立提交，独立跑闸门。

## 3. Rust 代码

- 3.1 禁止企业式分层。不搞 Controller/Service/Repository/DTO 三层、不搞「留给以后」的单实现 trait、不搞 builder 套 builder。模块 = 域；helper 放调用者旁边；出现第二个真实调用者再抽取。
- 3.2 状态注入。应用/业务状态放 `AppState` 或构造参数，禁止全局（§4.1）。配置解析一次成类型化结构体后下发。
- 3.3 安全/认证/持久化边界 fail-closed。解析外部数据绝不静默失败——至少一条 `warn!` 带原始输入。类型化边界用 `thiserror`，边缘用 `anyhow`。
- 3.4 `cargo check --all-targets` 不新增警告；`--no-default-features` 必须编译通过。addon feature 依赖 `console`——保持所有 feature 组合可编译。
- 3.5 不做投机式通用化：无消费者的旋钮不加、无订阅者的事件不发、只有一个调用点的包装不建。
- 3.6 禁止专有字样：代码/协议/配置默认值/夹具不出现公司名、客户名、项目代号、专利标识。夹具用 `alice`/`bob`/`Vendor-*`。

## 4. 全局状态、阻塞、数据丢失

- 4.1 禁止新增 `static` 状态——含 `OnceLock`、`once_cell::Lazy`、`LazyLock`、`lazy_static!`——业务与基础设施都不行。唯一允许：测试内的 `static LOCK: Mutex<()>`。存量清单（附录 A）封闭；触碰所在文件时迁移该条。
- 4.2 禁止新增 `spawn_blocking` / `block_in_place`。阻塞工作归 `tokio::fs`、独立任务 + 有界通道、或媒体运行时。存量三处（附录 B）触碰即迁移。
- 4.3 有界队列绝不静默丢弃。代码里写明溢出策略（丢新保旧 / 丢旧计数 / 拒绝 / 阻塞）并对丢弃做账（计数器，和/或足以事后重建丢失的日志）。生产者节流不得依赖下游背压——按墙钟节流。
- 4.4 任务：经仓库任务记账 spawn（`utils`）、持 `CancellationToken`、保证退出路径。套件断言任务计数漂移回落基线。
- 4.5 改动 `DashMap`/registry 表时新增或更新「清理路径会清空它」的测试。

## 5. 日志

- 5.1 呼叫路径日志带 session/call id——进入 per-session tracing span（`traceid`/`spanid`），不散打 id。
- 5.2 `error` = 运维必须介入；`warn` = 降级（重复要节流）；`debug`/`info` = 取证。下游消费的字段用结构化字段。
- 5.3 没有东西静默消失：文件日志丢弃经 metrics/采样上报；停机要排空并上报被放弃的内容。

## 6. 指标与时间

- 6.1 [`reporting.md`](reporting.md) 是所有用户可见指标的单一事实源（定义、数据源表、时间桶、时区、delta vs 累计、集群 SUM/MAX/AVG）。handler 不得自定公式。
- 6.2 指标改动 = 实现 + `reporting.md` 条目 + 契约测试，同一次提交（锚点扫描测试已有先例——就近跟随）。
- 6.3 区间图表聚合 delta 列。动任何计数路径前先读 `reporting.md`（wait/talk 关系、重复行方向优先级都在里面）。

## 7. 配置与 reload

- 7.1 每个新配置段合入前登记进 [`config-reload-matrix.md`](config-reload-matrix.md)，标注生效类 Hot / NewSession / RestartRequired。
- 7.2 reload 先校验后换装：非法配置 -> 4xx，运行态不动。
- 7.3 热路径不每请求查库。读内存快照（由事件/reload 刷新）；DB 只做持久化 + 跨节点共享事实。
- 7.4 零配置启动是契约（`config.toml.example` 直接起完整 PBX）。改默认值属于行为变更（§1.1）。

## 8. 存储

- 8.1 禁止对既有表做 DDL（不改/删/改名列，不做改变行为的索引重写）。只允许追加：新表，或经迁移新增的可空列（models + migration 同一次提交）。
- 8.2 索引用独立语句创建（SQLite 把内联表约束渲染成非法 SQL——真实事故）。迁移幂等（`has_index` 守卫）；回滚可达。
- 8.3 行归属遵循 §13.3（单写者）。

## 9. 依赖与可移植性

- 9.1 默认纯 Rust。唯一被认可的 C 编译依赖：捆绑 SQLite（经 sqlx 的 `libsqlite3-sys`）。crypto 在 rustls/tokio-rustls/rcgen 全线 pin `ring`——不得切 provider。（lockfile 可能因可选解析路径出现 `aws-lc-sys`——保持不被选中。）
- 9.2 新依赖若构建期调用 `cc`/`cmake`/`pkg-config` 或链接 C 库：PR 里说明必要性、放**非默认 feature**、写明 Linux/macOS/Windows 影响。有性能代价也优先纯 Rust 替代品。
- 9.3 禁止 FFI：不新增 `-sys` crate、不 `dlopen`、不写 C/C++ 垫片。
- 9.4 Linux、macOS、Windows 三平台必须可构建（README 有 `windows-gnu` 交叉编译说明）。平台代码 `cfg` 门控并提供回退。
- 9.5 不引入 RPC 框架、Redis、消息队列。接口层 = HTTP（axum）+ WebSocket + webhook；跨节点协同 = HTTP 端点 + 共享 DB 事实。

## 10. 协议（SIP / SIMPLE / HTTP）

- 10.1 先读 RFC。会议、广播、presence（SIMPLE）、dialog、MWI、REFER、会话定时器相关工作先读治理 RFC，并把选型写进 issue。工作集：3261、3264、3265/6665、3515/3891、3842、4235、3326、4028、7433、8445。偏离须列出查过的 RFC 及不适用原因。
- 10.2 禁用新的 `X-*` 头作为协议机制。承载优先级：标准头 > RFC 7433 UUI 参数 > console WS/HTTP（私有面）> ~~`X-*`~~。唯一豁免：运营可配置的头**名**旋钮（如 `[proxy.jwt_auth].sip_header_name`）。
- 10.3 执行机制：`scripts/check_no_custom_headers.sh` 基线进 CI（兄弟仓库有副本）+ 运行时 wire-lint e2e 断言真实呼叫路径。测试夹具用 `Vendor-*` 命名。

## 11. UI

- 11.1 服务端渲染 minijinja 模板 + Alpine.js + Tailwind（`frontend/console.input.css`）。不用 Vue、不用 React、不用 SPA 框架，交付物里无前端构建产物。
- 11.2 `node` 只用于本地开发检查（`scripts/check_console_js.mjs`）；不是 CI 闸门，绝不是运行时依赖。
- 11.3 文案全走 i18n 键（`locales/{en,zh,de,ar,ja}.toml`）。守卫测试对每种语言独立构造（无默认语言回退）。
- 11.4 新页面合入前做真浏览器冒烟（模板测试抓不住生命周期/交互缺陷）。

## 12. 测试与闸门

- 12.1 代码/测试分离：单元测试可 `#[cfg(test)]` 放 `src`；集成/e2e 放 `tests/` 且必须在 `Cargo.toml` `[[test]]` 注册（未注册文件永不编译——反复踩坑）。CC 域测试归 `rustpbx-cc`，wholesale 归 `rustpbx-wholesale`。
- 12.2 闸门（CI 强制大部分；重大 PR 本地全跑）：

| 闸门 | 命令 |
|---|---|
| 库测试 | `RUST_MIN_STACK=33554432 cargo test --workspace --lib` |
| e2e | `cargo test --test e2e_core`（另有 `step_ivr_trace_e2e`、`rolling_handover`） |
| sleep lint | `bash scripts/check_test_sleeps.sh` |
| header lint | `bash scripts/check_no_custom_headers.sh` |
| 断言 lint | `python3 regression/scripts/check_assertion_quality.py` |
| feature 卫生 | `cargo check --no-default-features` |
| 兄弟仓 | core 接缝改动后在 rustpbx-cc / rustpbx-wholesale 跑 `cargo check --all-targets` |

- 12.3 测试质量规则：
  - 回归测试在没有修复时必须失败（撤销一次验证）。
  - 轮询等待条件，不用固定 sleep（sleep lint 基线门控例外）。
  - 事件累积式消费——「找下一个匹配」会排空丢掉兄弟事件。
  - 解析别人序列化的数据：从真实生产者对象闭环测试，绝不对对手写 wire 串。
  - 配置结构体加必填字段：扫遍所有字面量构造点，含兄弟仓测试（`cargo check --lib` 不编 `cfg(test)`）。

## 13. 架构与多节点

- 13.1 域归属：core 不出现 CC/wholesale 词汇（无 agent/skill/SLA 命名）。跨域走 trait 接缝（`AgentRegistry`、`QueueLocationEnricher`、addon hooks）。addon crate 拥有自己的测试与控制台页面。
- 13.2 每份共享状态写清：归属节点（`instance_id`/home 节点）、如何重建（DB 行/事件重放）、混版滚动窗口行为。
- 13.3 一个逻辑记录一个写者（集群 CDR 单写者先例）。
- 13.4 混版变更三步：停发旧形态 -> 双读一个窗口 -> 删除。不假设集群原子升级。
- 13.5 长连接/常驻任务定义 drain/rolling 行为（SIGTERM 路径、驱逐、in-dialog 中继）。参照 `rolling-handover.md`。

## 14. 文档

- 14.1 特性/配置文档中英成对：`<topic>.md` + `<topic>_zh.md`。既有中文优先文档（如 `reporting.md`）保持形态但与英文版同步。同一次改动里两份一起更新。
- 14.2 行为变更同 PR 更新对应契约文档：`reporting.md`、`config-reload-matrix.md`、`rwi_events_reference*.md`、`session_id_correlation.md`、`docs/config/`。由锚点扫描测试强制。
- 14.3 新增 `.md` 文件需 `git add -f`（仓库 gitignore `*.md`）。

## 附录 A — 存量 `static` 清单（封闭，审计 2026-12-22）

| 位置 | 持有 | 迁移方向 |
|---|---|---|
| `src/call_errors.rs:175` | `REGISTRY: OnceLock<CallErrRegistry>` | 启动时注入 registry handle |
| `src/log_reload.rs:256,258` | `LOG_FILTER_HANDLE`、`LOG_LEVEL_STATE` | 折叠为 `LogReloadHandle` 交给 builder |
| `src/db_report.rs:47` | `THROTTLE` | 节流状态挂 reporter handle |
| `src/call/session_id.rs:475,490` | `SETTINGS`、`SETTINGS_TEST_LOCK` | 服务端 `ArcSwap` 槽（照 `recording_policy_slot`） |
| `src/call/app/ivr/provider.rs:346` | `RESUME_DOWNGRADED_ENDPOINTS` | provider 域 app 状态 |
| `src/untracked_tasks.rs:11` | `UNTRACKED_SPAWN_COUNTS` | 并入 `utils` 任务记账 |
| `src/log_search.rs:38` | `SEARCH_SLOT` | `AppState` |
| `src/license.rs:70,73` | `LICENSE_CACHE`、`STARTUP_LICENSE_RESULTS` | addon/license manager 状态 |
| `src/rwi/mod.rs:28` | `GLOBAL_GATEWAY` | builder 注入 gateway 引用 |
| `src/handler/middleware/clientaddr.rs:20` | `TRUST_FORWARDED_HEADERS` | 经服务端槽读取 |
| `src/metrics.rs:198` | `START_TIME` | 经 registry 构造传递 |
| `src/proxy/call.rs:2722,3121` | `reqwest::Client` 缓存 ×2 | 服务端上下文构建后下发 |
| `src/proxy/routing/matcher.rs:1078` | `REGEX_CACHE` | 路由快照自持缓存 |
| `src/proxy/sip_contact.rs:14` | `LOCAL_INTERFACE_IP` | 构建期计算，存配置 |
| `src/proxy/number_pool.rs:16` | `USAGE` LRU | `AppState` |
| `src/sip_telemetry.rs:45` | `GLOBAL` telemetry sink | builder 注入 |
| `src/addons/observability/mod.rs:42` | `PROMETHEUS_HANDLE` | addon 状态 |
| `src/shutdown.rs:33` | `DRAINING` | shutdown manager handle |
| `src/utils.rs:19` | `INSTANCE_ID` | 启动期钉死；待注入接缝出现后迁移 |
| `src/utils.rs:301,325` | `GLOBAL_TASK_COUNT`、`TASK_LOCATIONS` | 注入式任务记账注册表 |
| `src/utils.rs:451` | `RWI_WEBHOOK_RUNTIME` | 运行时 handle 接缝 |
测试内的 `static LOCK` 串行守卫允许存在，不在清单内。
## 附录 B — 存量 `spawn_blocking`（封闭）

| 位置 | 用途 | 迁移 |
|---|---|---|
| `src/console/handlers/setting.rs:4929` | 配置文件写入 | `tokio::fs` |
| `src/log_viewer.rs:437` | 日志定位读 | 任务 + 有界通道，或 `tokio::fs` |
| `src/log_search.rs:783` | 日志搜索扫描 | 带界输出的任务 |
## 附录 C — 闸门脚本

| 脚本 | 强制内容 | 位置 |
|---|---|---|
| `scripts/check_test_sleeps.sh` | 测试新增固定 sleep（基线门控） | CI |
| `scripts/check_no_custom_headers.sh` | `X-*` 名字/计数基线 | CI + 兄弟仓副本 |
| `regression/scripts/check_assertion_quality.py` | 断言质量 | CI |
| `scripts/check_console_js.mjs` | 控制台内联 JS | 仅本地（node） |
