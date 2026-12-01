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
