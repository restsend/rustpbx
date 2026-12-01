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

## 低severity

### L1. `ParkExited` 事件硬编码 `context:"pocket"` 且 `key:""`
- **位置**：`src/proxy/proxy_call/sip_session/session.rs:12840-12845`
- **问题**：`ParkEntered` 携带真实 `context` 和 `key`，但 `ParkExited` 把 `context` 写死为 `"pocket"`、`key` 写死为空串。非 pocket 上下文（`park:other`）的退出事件会标错上下文；空 key 使 daemon 无法按 key 对账（只能靠 call_id）。
- **建议**：session 层拿不到 app 的 context/key，可考虑由 app 在 `on_exit` 里发出 `ParkExited`（app 有 key，但缺 context 里的 session_id——与 M2 同源，存下 session_id 即可一并解决）。

### L2. `pending_bridge` 字段在最新改动后变为死状态（只写不读）
- **位置**：`src/call/app/park.rs:474,490,596,933,952,1002`
- **问题**：未提交改动把 `park_agent_connected` 里唯一的读（`if self.pending_bridge`）删掉，改为端腿 200 一律自动 bridge。现在 `pending_bridge` 只被写、从未被读。
- **说明**：行为本身是 2026-11-27 定稿的有意改动（pocket 不再上报 answer，等 daemon bridge 会死锁），注释已说明。但遗留的死字段应清理，且 `stage:"leg"` 与 `stage:"bridge"` 在自动 bridge 上已无差异——建议确认这是否符合预期，并删除 `pending_bridge`。

### L3. `progress2` 不能是 http URL，与 `progress` 不一致
- **位置**：`src/call/app/park.rs:879`（`filter(|p| p.starts_with("tone://") || Path::new(p).exists())`）
- **问题**：`progress` 支持文件路径 / `tone://` / http(s) URL（controller 文档说明），但 `progress2` 的过滤只放行 `tone://` 和已存在的本地文件，http URL 会被静默丢弃（无日志）。
- **建议**：与 `progress` 对齐，或至少对被过滤掉的情况打日志。

### L4. `max=0` 语义为"全部拒绝"
- **位置**：`src/call/app/park.rs:439`（`out.max = v.parse::<usize>().ok()`）、`park.rs:758-762`
- **问题**：`park:pocket?max=0` → `max=Some(0)` → `register` 里 `len() >= 0` 恒真 → 恒 `Full` → 恒 486 拒绝。`max=0` 通常应表示"不限"或被忽略。
- **建议**：`max=0` 视为未设置（回退 config/默认 2000）。

### L5. `ParkLookup::CcCall` 解析时忽略 `called`
- **位置**：`src/call/app/park.rs:249-252`
- **问题**：文档说该 lookup 是"cc_call_id + agent extension"，但 `resolve` 只按 `cc_call_id` 匹配，`called` 被忽略。同 cc_call_id 不同 called 时返回首个。
- **建议**：要么按 `called` 二次过滤，要么修正文档。

### L6. SSRF 用同步守卫，存在 DNS-rebinding 缺口（与 queue console 一致）
- **位置**：`src/call/app/park_console.rs:109`（`is_url_ssrf_safe`）
- **说明**：代码库已有 `is_url_ssrf_safe_async`（`src/utils.rs:207`）可解析域名并拒绝指向内网的 DNS 应答，`ivr_exec_hook.rs:304` 已用它。park_console 沿用了 queue console（`addons/queue/console/handlers.rs:874`）的同步守卫，属既有模式，非本次新引入。
- **建议**：上传接口可改用 `is_url_ssrf_safe_async` 收紧（低优先，与既有 console 行为保持一致即可）。

### L7. `serve_ringback` / `list_ringbacks` 未加 `AuthRequired` 提取器（与 POST/DELETE 不一致）
- **位置**：`src/call/app/park_console.rs:208,262`
- **说明**：所有 park 路由都经 `api_auth_middleware`（`src/api/mod.rs:61,89-100`，merge 在 `.layer` 之前），所以**已认证**，不是越权漏洞。但 POST/DELETE 额外要求 `AuthRequired`，GET 没有，权限粒度不一致。读取 ringback 文件敏感度低。
- **建议**：为一致性可给两个 GET 也加 `AuthRequired`（低优先）。

### L8. 异步上下文里的同步 `Path::exists()`
- **位置**：`src/call/app/park.rs:544,879`
- **说明**：`resolve_ringback` / `progress2` 过滤在 async fn 里做同步文件系统 `exists()`。`exists()` 很快，影响可忽略，仅记录。

---

## 已确认安全的点（避免误报）

- **park 控制台路由的认证**：`park_console::api_urls()` 在 `api_routes` 上 merge，而 `api_auth_middleware` 通过 `.layer()` 施加在 merge 之后（`src/api/mod.rs:61,89-100`），因此**所有** park 端点（含无 `AuthRequired` 的 GET）都受认证中间件保护。
- **路径遍历**：`serve_ringback` 有 canonicalize + `starts_with(sounds_root)` 守卫（`park_console.rs:217-224`），且 `ext` 强制纯数字（`valid_ext`），无遍历风险。
- **`emit_park_event` 在 `gw.read()` 下调用 `send_to_owner`**：`dispatch` 为非阻塞（`src/rwi/gateway.rs:1172` 起，仅内存 map 操作 + 发送），无死锁。
- **X-cid 解析**：`split_once`（首个 `-`）正确处理 called 段含 `-` 的情况，且有单测覆盖（`park.rs:1107-1115`），注释还记录了为何不用 `rsplit_once`。
- **未提交的 session.rs 改动**：只是给"无 answer SDP 时 200 不发送"这一静默失败加了 `warn!` 日志，是观测性改进，非缺陷。

## 测试覆盖观察
- 已有：X-cid 解析（含降级）、registry 注册/列表/解析/容量、unpark payload 形状、`resolve_park_session` 优先级、ext 校验。
- 缺口：M1（record 参数）、M2（key 冲突清理）、M3（出错路径 registry 清理）均无测试覆盖；建议补。
