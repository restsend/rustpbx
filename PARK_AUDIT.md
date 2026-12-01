# 代码审计报告 — `feature/park_app_support`

**范围**：`main...HEAD` 全部改动 + 2 个未提交文件（`src/call/app/park.rs`、`src/proxy/proxy_call/sip_session/session.rs`）。
**重点**：正确性、并发/异步安全、安全、性能/资源泄漏、可维护性。
**结论**：整体设计清晰、测试覆盖良好（X-cid 解析、registry、unpark payload 均有单测）。发现 **3 个中severity 正确性问题** 和若干低severity 问题，均不阻断合并，但建议合并前处理前 3 项。

---

## 中severity（建议合并前处理）

### M1. `park:` 目标的 `record=` 参数被解析但从未使用（配置失效）
- **位置**：`src/call/app/park.rs:438`（解析）、`park.rs:659`（bridge 录音判定）
- **问题**：`ParkAppParams.record` 由 `from_target`/`from_params` 解析、有单测断言（`park.rs:1124,1129`），文档注释也写明"Record the bridged call (default: on)"。但 bridge 阶段的录音判定是：
  ```rust
  if record.or(self.record_override).unwrap_or(true) { ... start_recording ... }
  ```
  其中 `record` 来自 `call.unpark` 命令的 `record` 字段，`self.record_override` 也在 `park.unpark` 处理里被赋值为同一命令的 `record` 字段（`park.rs:844`）。**目标参数 `params.record` 从未进入这条链**。
- **触发场景**：`park:pocket?record=0` 期望不录音，实际仍录音（默认 `true`）。用户配置被静默忽略。
- **建议**：把目标参数作为兜底，例如 `record.or(self.record_override).or(Some(self.params.record)).unwrap_or(true)`，或在 `on_enter` 里用 `params.record` 初始化 `record_override`。

### M2. registry 清理按 key 删除，key 冲突时会误删其他会话的条目
- **位置**：`src/call/app/park.rs:1028-1037`（`on_exit` 用 `remove_by_key`）、`park.rs:192-208`（`register` latest-wins upsert）
- **问题**：registry 以 `ParkKey` 为键。`register` 对同 key 不同 call 采用 latest-wins 覆盖（并打了 warn）。但 `on_exit` 用 `remove_by_key(key)` 清理。
- **触发场景**：
  1. 会话 A 以 key K 入 park → `{K: entryA}`。
  2. 会话 B 以同 key K 入 park（同 X-cid 重拨/重复）→ 覆盖为 `{K: entryB}`，entryA 丢失。
  3. 会话 A 挂断 → `on_exit` → `remove_by_key(K)` → **删掉的是 entryB**。此时 B 仍在 park，但 registry 已空。
  4. daemon 查 `park.list` / `call.park.info` 找不到 B，对账破裂。
- **说明**：`on_exit` 注释承认拿不到 session_id 所以按 key 删。但 `ParkApp` 完全可以在 `on_enter` 里存下 `context.call_info.session_id`，改用 `remove_by_session`（已存在，`park.rs:221`）按会话精确删除，避免误删。
- **建议**：`ParkApp` 增加 `session_id: String` 字段，`on_exit` 改 `remove_by_session`。

### M3. app 循环出错时跳过 `on_exit` → registry 条目泄漏；`start_recording` 用 `?` 放大该风险
- **位置**：`src/call/app/event_loop.rs:88`（`action = self.handle_next_event().await?`）、`park.rs:655-662`（`bridge_stage` 里 `answer()?` / `bridge()?` / `start_recording()?`）、`park.rs:795`（`on_enter` 里 `ring_with_early_media()?`）
- **问题**：`on_exit`（registry 清理）只在 `run()` 的 `match action` 各分支里被调用。若 `on_enter` 或 `on_external_event` 返回 `Err`，`run()` 经 `?` 直接返回 `Err`，**不会调用 `on_exit`**，registry 条目泄漏（且 `ParkExited` 事件可能不发出）。
- **具体触发**：
  - `bridge_stage` 中 `answer()`、`bridge()` 已成功（主叫已接听、媒体已桥接），随后 `start_recording().await?` 失败（磁盘满等）→ 整个 app 循环以 Err 退出，跳过 `on_exit`，registry 泄漏，且一通健康的通话可能被连带拆除。录音本应是 best-effort。
  - `on_enter` 中 `register` 已成功插入后，`ring_with_early_media()?` 失败（如无 caller media）→ 同样泄漏。
- **建议**：
  - `start_recording` 失败应 `warn!` 后继续（录音 best-effort），不要 `?` 中断桥接。
  - registry 清理不要依赖 `on_exit` 一定被执行：可给 `ParkApp` 实现 `Drop` 兜底清理，或由 session 在 app task 结束（含 Err）时按 session_id 清理。

---

## 低severity（L1–L5 已修复，L6–L8 记录在案）

### L1. ✅ 已修复 — `ParkExited` 事件硬编码 `context:"pocket"` 且 `key:""`
- **位置**：`src/proxy/proxy_call/sip_session/session.rs:12840-12845`
- **修复**：park app 在 `on_enter` 通过 `SessionExtensions::set_park_identity(context, key)` 发布真实身份；session 在 `AppExited` 处理里用 `extensions.park_identity()` 读取，缺失时回退 `"pocket"`/空串。`SessionExtensions` 新增 `park_identity()` / `set_park_identity()` 访问器（`src/proxy/proxy_call/session_hooks.rs`）。
- **测试**：`park_identity_roundtrip`。

### L2. ✅ 已修复 — `pending_bridge` 字段在最新改动后变为死状态（只写不读）
- **位置**：`src/call/app/park.rs`
- **修复**：删除 `pending_bridge` 字段及其全部读写；`dial_agent_leg` 去掉只为它服务的 `stage` 参数。端腿 200 一律自动 bridge（2026-11-27 定稿行为不变）。

### L3. ✅ 已修复 — `progress2` 不能是 http URL，与 `progress` 不一致
- **位置**：`src/call/app/park.rs`（`park_agent_ringing` 处理）
- **修复**：新增 `is_usable_ringback_source()`（`tone://` / `http(s)://` / 已存在本地文件），`progress2` 与 `progress` 对齐；配置了不可用值时打 `warn!` 而非静默丢弃。
- **测试**：`usable_ringback_source_kinds`。

### L4. ✅ 已修复 — `max=0` 语义为"全部拒绝"
- **位置**：`src/call/app/park.rs`（`on_enter` 容量门）
- **修复**：`max=0`（target 或 config）视为"不限"，回退到 config/默认 2000，不再恒 486。

### L5. ✅ 已修复 — `ParkLookup::CcCall` 解析时忽略 `called`
- **位置**：`src/call/app/park.rs`（`ParkRegistry::resolve`）
- **修复**：`CcCall` 现在按 `called` 做二次过滤（`called` 为空时宽松）。
- **测试**：`cc_call_lookup_filters_by_called`。

### L6. SSRF 用同步守卫，存在 DNS-rebinding 缺口（与 queue console 一致）
- **位置**：`src/call/app/park_console.rs:109`（`is_url_ssrf_safe`）
- **说明**：代码库已有 `is_url_ssrf_safe_async`（`src/utils.rs:207`）可解析域名并拒绝指向内网的 DNS 应答，`ivr_exec_hook.rs:304` 已用它。park_console 沿用了 queue console（`addons/queue/console/handlers.rs:874`）的同步守卫，属既有模式，非本次新引入。
- **建议**：上传接口可改用 `is_url_ssrf_safe_async` 收紧（低优先，与既有 console 行为保持一致即可）。

### L7. `serve_ringback` / `list_ringbacks` 未加 `AuthRequired` 提取器（与 POST/DELETE 不一致）
- **位置**：`src/call/app/park_console.rs:208,262`
- **说明**：所有 park 路由都经 `api_auth_middleware`（`src/api/mod.rs:61,89-100`，merge 在 `.layer` 之前），所以**已认证**，不是越权漏洞。但 POST/DELETE 额外要求 `AuthRequired`，GET 没有，权限粒度不一致。读取 ringback 文件敏感度低。
- **建议**：为一致性可给两个 GET 也加 `AuthRequired`（低优先）。

### L8. 异步上下文里的同步 `Path::exists()`
- **位置**：`src/call/app/park.rs`（`resolve_ringback` / `is_usable_ringback_source`）
- **说明**：在 async fn 里做同步文件系统 `exists()`。`exists()` 很快，影响可忽略，仅记录。

---

## 已确认安全的点（避免误报）

- **park 控制台路由的认证**：`park_console::api_urls()` 在 `api_routes` 上 merge，而 `api_auth_middleware` 通过 `.layer()` 施加在 merge 之后（`src/api/mod.rs:61,89-100`），因此**所有** park 端点（含无 `AuthRequired` 的 GET）都受认证中间件保护。
- **路径遍历**：`serve_ringback` 有 canonicalize + `starts_with(sounds_root)` 守卫（`park_console.rs:217-224`），且 `ext` 强制纯数字（`valid_ext`），无遍历风险。
- **`emit_park_event` 在 `gw.read()` 下调用 `send_to_owner`**：`dispatch` 为非阻塞（`src/rwi/gateway.rs:1172` 起，仅内存 map 操作 + 发送），无死锁。
- **X-cid 解析**：`split_once`（首个 `-`）正确处理 called 段含 `-` 的情况，且有单测覆盖（`park.rs:1107-1115`），注释还记录了为何不用 `rsplit_once`。
- **未提交的 session.rs 改动**：只是给"无 answer SDP 时 200 不发送"这一静默失败加了 `warn!` 日志，是观测性改进，非缺陷。

## 测试覆盖观察
- 已有：X-cid 解析（含降级）、registry 注册/列表/解析/容量、unpark payload 形状、`resolve_park_session` 优先级、ext 校验。
- 已补（M1/M2/M3 + L1/L3/L5）：`resolve_record_precedence`、`drop_removes_own_registry_entry`、`drop_does_not_remove_other_call_with_same_key`、`drop_is_idempotent_after_on_exit_cleanup`、`usable_ringback_source_kinds`、`cc_call_lookup_filters_by_called`、`park_identity_roundtrip`。共 15 个 park 单测全绿。
- 仍缺：M3 的"app 循环提前 Err 跳过 on_exit"端到端路径（需 mock controller 失败注入）；L1 的 `AppExited` 真实事件断言（需 session 级集成测试）。

---

## 第二轮：ultracode 多维对抗式审查（20 agents，9 确认 / 1 驳回）

对已提交的 park 功能（d10fa2db + 563c9378）跑了 6 维度（正确性/并发/安全/资源/接线/修复验证）
find → 对抗式 verify 工作流。high/critical 发现由 2 个独立验证者反驳，其余 1 个。以下为**已确认**发现
（按修正后严重度排序）。注意：**R2 和 R3 是本轮新发现的高severity 问题，且 R2 说明我上一轮的 L1 修复是死代码**。

### R1. ✅ 已修复 — park 彩铃上传 SSRF：仅同步守卫 + 跟随重定向的 HTTP 客户端
- **位置**：`src/call/app/park_console.rs:109`（`is_url_ssrf_safe`）、`:145-151`（`fetch_audio_bytes` 用 `state.http_client()`）
- **问题**：上传用同步、不解析 DNS 的 `is_url_ssrf_safe`（`utils.rs:174-202`，对 Domain 主机只判非空），随后用 `build_keepalive_client(None,None)` 构建的客户端抓取——reqwest 默认**跟随最多 10 次重定向**。代码库已有 `is_url_ssrf_safe_async`（`utils.rs:207`，解析 DNS 并拒绝内网 IP）并在 `ivr_exec_hook.rs:304` 使用，但 park 上传没用。
- **触发**：已认证控制台用户 POST `/park/agents/1001/ringback`，`url` 指向公网域名但解析到内网 IP（DNS-rebinding），或公网首跳 302 到 `http://169.254.169.254/...`。守卫放行，PBX 向内网/云元数据主机发起出站请求（端口扫描/触发内网端点/读元数据）。`validate_audio_payload` 只决定 body 是否落盘，不影响请求已发出。
- **修复**：(1) 守卫改用 `is_url_ssrf_safe_async(&url).await`（解析 DNS 并拒绝内网 IP）；(2) `ConsoleState` 新增 `http_client_no_redirect`（`build_keepalive_client_without_redirect`，`Policy::none()`）+ `http_client_no_redirect()` getter，上传抓取改用它，302 到内网不再被跟随。参照 `ivr_exec_hook.rs`。

### R2. ✅ 已修复 — `park_exited` 事件从不发出：`in_park_context()` 在 AppExited 处理时恒为 false（L1 修复是死代码）
- **位置**：`src/proxy/proxy_call/sip_session/session.rs:12825`（gate）、`:12847`（唯一发射点）
- **问题**：AppExited 处理用 `self.in_park_context()` 作 gate，但 app-runtime 拆除任务**先**清空 `running` 槽（`default_app_runtime.rs:297` `*guard = None`）**再**发 `CallCommand::AppExited`（`:323`）。`in_park_context()`（`session_app.rs:141`）读 `current_app()`（`default_app_runtime.rs:422`）即该槽，此时已为 None → gate 恒 false → `ParkExited` 在所有退出路径都被跳过。我上一轮的 L1 修复（`SessionExtensions::park_identity()`，在 `on_enter` 设置、独立于 running 槽持久存在）正是为了让 session 能带真实 context/key 发 `park_exited`，但被 `in_park_context()` gate 挡在不可达块里——**修复不完整**。
- **触发**：任何 park 退出（主叫 BYE / daemon cancel / 端腿挂断）。`park_entered` 总发，`park_exited` 从不发，daemon 侧 parked-call 记账永久泄漏（进程内 PARK_REGISTRY 是干净的，`park.list`/`call.park.info` 看起来正常，掩盖了缺口）。
- **修复**：把 gate 从 `in_park_context()` 改为持久的 `park_identity`，并用**消费式** `take_park_identity()`（读+清）保证 `park_exited` 恰好发一次——若 parked 通话随后被转到其他 app，那个 app 的 AppExited 不会重复发 `park_exited`。`SessionExtensions` 新增 `take_park_identity()`。`in_park_context()` 仍用于 4 个信号发射点（unpark 投递、端腿 ringing/connected/failed），那些在 app 运行期间触发，running-slot 检查正确，未改动。
- **测试**：`take_park_identity_is_exactly_once`。

### R3. ✅ 已修复 — always-forwarding 与 transfer 路径以 auto_answer=true 启动 park app，主叫被 200 接听而非 183 保持
- **位置**：`src/proxy/proxy_call/sip_session/transfer.rs:3748`（`start_park_app` 用 `ensure_app_running`，默认 auto_answer=true）、`src/proxy/call.rs:925`（always-forwarding park 臂第三元组为 `true`）
- **问题**：park 契约是主叫**不**被接听、用 183 early-media 保持直到 `call.unpark`。但这两条入口以 auto_answer=true 启动 app，runtime 在 `on_enter` 前发 `CallCommand::Answer{caller}`（`default_app_runtime.rs:243`）→ session 发 200 OK（`session.rs:9110`）。主叫手机显示"已接通"并听到静音（端腿尚未桥接），随后 `on_enter` 的 `ring_with_early_media` 在已确认的 dialog 上发 183（无效 SIP，无法恢复振铃）。HTTP 入口正确用 auto_answer=false（`http.rs:232-234` 有文档），只有这两条非 HTTP 入口坏了。
- **触发**：用户配置 always-forwarding 到 `park:pocket?agent=...`，或盲转呼到 `park:` 目标。
- **修复**：两条非 HTTP 路径改用 auto_answer=false：(1) `start_park_app` 调 `ensure_app_running_with("park", params, false, label, None)`；(2) `call.rs` always-forwarding park 臂第三元组改 `false`。

### R4. medium — RWI park 命令（unpark/park.list/call.park.info）无按命令鉴权
- **位置**：`src/rwi/handler.rs:31-53`（token→scopes 扁平映射）、`src/rwi/processor.rs:531-591`
- **问题**：RWI WebSocket 用扁平 token→`RwiIdentity{token, scopes}` 认证，但 scopes 在命令路径**从未被检查**（`process_command` 甚至没收到 identity）。任何持有任意有效 `[rwi]` token 者都能发 `call.unpark`（拨端腿/桥接/挂断在途通话）、`park.list`（枚举所有 parked 通话含主叫/被叫号码）、`call.park.info`。配置文档（`config.rs:1009`）把 scopes 呈现为 token 限制，但实际被解析后丢弃。
- **说明**：这是 park 命令继承的**既有 RWI 鉴权模型**（适用于所有 RWI 命令），非本次新引入；但 park 命令放大了它（PII 枚举 + 在途通话控制）。
- **修复**：在 processor 按 action 强制 `RwiIdentity.scopes`（call.unpark/park.list/call.park.info 映射到所需 scope，缺失则拒绝），或在 RWI 层统一修；或明确 RWI token 全权并移除误导性的 scopes 字段。

### R5. ✅ 已修复 — M1 的 `record_override` 与 unpark record 冗余，且在自动桥接路径上是陈旧值
- **位置**：`src/call/app/park.rs:895`（`self.record_override = record`，在 stage 匹配前，对**每个** `park.unpark` 都执行）、`:678`（`resolve_record`）
- **问题**：`record_override` 与 unpark `record` 同源（显式桥接路径里 `record == record_override`，`Option::or` 取前者，冗余）。更关键：它在 `stage:"leg"` 拨号时也被设置；端腿 200 自动桥接路径传 `record=None`，于是**来自先前 leg-dial unpark 的陈旧 `record_override`** 决定录音结果。
- **触发**：`park:pocket?record=1`（录音开）。daemon 发 `call.unpark{stage:"leg", record:false}` → `record_override=Some(false)`。端腿接听 → 自动桥接 → `resolve_record(None, Some(false), true)=false` → 跳过录音，尽管 target 说 record=1 且从未发过 bridge unpark。
- **修复**：删除 `record_override` 字段，`resolve_record` 简化为两层 `unpark_record.or(Some(target_record)).unwrap_or(true)`（unpark record → target record= → 默认开）。自动桥接路径（无触发 unpark）用 target 参数兜底，正是想要的。更新 `resolve_record_precedence` 单测为两层签名。

### R6. low — `on_timeout`（振铃超时）不恢复第一段彩铃，主叫停在 progress2
- **位置**：`src/call/app/park.rs:1047-1082`（`on_timeout`）
- **问题**：`on_timeout` 把状态置回 `Parked` 但（不像 `park_agent_failed` 处理 `:1011-1014` 会 `ring_with_early_media(&self.ringback)` 切回第一段）从不重置主叫彩铃。若主叫在 `Dialing` 期间已被切到第二段 `progress2`（`park_agent_ringing` `:933`），振铃超时后主叫无限期听到第二段（"坐席正在振铃"）音，尽管没有坐席在振铃。
- **修复**：`on_timeout` 置 `Parked` 后镜像 `park_agent_failed`：`if let Some(ringback) = self.ringback.clone() { let _ = controller.ring_with_early_media(&ringback); }`。

### R7. low — `ParkRegistry::register` 容量检查是非原子 check-then-act（TOCTOU）
- **位置**：`src/call/app/park.rs:193`（`contains_key`+`len`）、`:206`（`insert`）
- **问题**：容量门用三次独立 DashMap 操作（`contains_key`、`len`、`insert`），各自独立加/放 shard 锁，Full 拒绝与 insert 非原子。并发注册时 `max` 上限不被强制。
- **触发**：registry 有 max-1 条，两个不同 key 的通话同时 `on_enter` → 都看到 `len()==max-1 < max` 通过 → 都 insert → registry 达 max+1，本应 486 拒绝的通话被 admit。窗口小、上限软（默认 2000），影响是有界的过度 admit。
- **修复**：让容量判定与 insert 原子（entry 预留 / 同一锁下复检 `len()<max` / 用 mutex 串行化 len+insert 对）。

### R8. low — 经攻击者可控 X-cid 到 `resolve_ringback` 文件路径的路径遍历
- **位置**：`src/call/app/park.rs:561`（`format!("{}/agents/{}/ringback.wav", sounds_dir, self.called)`）、`:97-102`（`x_cid_called` 无纯数字校验）
- **问题**：`self.called` 依次来自 `agent=` 参数、`X-cid` 右段（`x_cid_called`，**无**纯数字校验）、被叫。`x_cid_called` 返回首个 `-` 后的子串，外部 INVITE 头可控。控制台侧对同一 per-agent 目录强制纯数字（`valid_ext`），但 app 侧解析没有，路径对 `../` 开放。
- **触发**：无 `agent=` 参数、头 `X-cid: kubeMedia_1-../../some/dir` 的 INVITE → `resolve_ringback` 探测 `{sounds_dir}/agents/../../some/dir/ringback.wav`，若该处存在 ringback.wav 则被加载并作为主叫 early-media 彩铃播放。影响有界（路径须以 `/ringback.wav` 结尾且存在，结果是播放音频而非返回文件内容），属替代文件选择/有限文件系统探测，非任意文件读。
- **修复**：在 `on_enter` 解析 `called` 处用与 `valid_ext` 相同的纯数字规则校验（或拒绝含路径分隔符/`..` 的值），使下游（彩铃路径、registry、事件）都安全。

### 驳回（1）
- **correctness 维度**：`bridge_stage` 把桥接转换上报为 `state:"leg_ready"` 而非 `"bridged"` —— 验证者判定事实观察准确（`park.rs:702` 在 `state=Bridged` 后发 `leg_ready`），但声称的失败场景（daemon 因此误判）不成立，`ParkAgentLeg.state` 词表本就是 `dialing|leg_ready|failed|ring_timeout`，桥接完成由 `park_exited{reason:"bridged"}` 表达。已驳回。

### 本轮建议处理顺序
1. ~~**R2**（修 L1 死代码，恢复 `park_exited`）~~ ✅ 已修复。
2. ~~**R3**（auto_answer=false）~~ ✅ 已修复。
3. ~~**R1**（SSRF async + 无重定向）~~ ✅ 已修复。
4. ~~**R5**（record_override 冗余/陈旧）~~ ✅ 已修复。
5. R4（RWI 鉴权，既有模型，可在 RWI 层统一处理）、R6/R7/R8（low）待修。
