# RWI Events 开发者参考

> 代码来源：`src/rwi/event.rs`（事件结构）与 `src/rwi/proto.rs`（EventCallContext / RecordingMetadata）｜ 协议版本：`1.0`

---

## 1. 概述

RustPBX 通过 RWI（Real-time WebSocket Interface）实时推送呼叫、IVR、录音、队列、坐席、分机等事件。开发者可以通过以下两种方式接收事件：

| 接收方式 | 协议 | 适用场景 |
|----------|------|----------|
| **WebSocket 订阅** | `ws(s)://<host>/rwi/v1` | 实时双向交互（机器人、软电话、监控面板） |
| **Webhook 回调** | HTTP POST | 异步通知（CRM、录音系统、数据分析平台） |

### 事件分发模型

| 分发方式 | 接收者 | 含义 |
|----------|--------|------|
| `call_owner` | 拥有该 call_id 的 WS 会话 | 单呼叫精细控制 |
| `fan_out` | 订阅了对应 context 的所有 WS 会话 | 来电通知、IVR 事件 |
| `broadcast` | 所有在线 WS 会话 | 全局事件（坐席状态、分机注册等） |
| `webhook` | 配置的 HTTP 端点 | 所有事件均转发（可配置过滤） |

---

## 2. 连接与认证

### WebSocket

```
GET /rwi/v1 HTTP/1.1
Upgrade: websocket
Authorization: Bearer <token>
```

或 URL 参数：`GET /rwi/v1?token=<token>`

### Webhook 配置（rustpbx.toml）

```toml
[rwi_webhook]
url = "https://myapp.example.com/rwi-events"
timeout_ms = 5000
headers = { Authorization = "Bearer your-token" }
# 推送失败(传输错误、5xx、429)后的重试次数。其他 4xx 为永久失败,立即返回。
# 退避时间从 200 ms 起指数递增。上限 5 次。
retries = 2
# 可选:在 rwi_event_queue_latency_seconds 直方图中统计事件排队延迟
# (入队 -> 处理器出队)。默认关闭,需显式开启。
track_queue_latency = true
# 空 = 全部事件(推荐)。如需白名单过滤,请使用有效的事件类型。
# 注意:坐席状态是 "agent_state_changed"(旧的 "dn_state_changed" 已废弃移除);
# 录音数据(下载 URL、文件大小)通过 "recording_metadata_available" 投递 ——
# 每个录音产物(分段文件或 SipFlow 整通产物)恰好一条;
# "record_stopped" 为实时事件,不带最终录音 URL("record_end" 已移除)。
# 白名单示例:
# events = ["call_hangup", "record_stopped", "recording_metadata_available", "agent_state_changed"]
events = []
```

| 字段 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| `url` | String | (必填) | 接收 POST 请求的 HTTP 端点 |
| `timeout_ms` | u64 | 5000 | HTTP 请求超时(毫秒,每次尝试) |
| `headers` | HashMap | (可选) | 每个请求携带的自定义 HTTP 头 |
| `events` | Vec\<String\> | [](全部) | 事件类型白名单;为空转发全部事件 |
| `retries` | u32 | 0 | 推送失败后的重试次数(传输错误、5xx、429);硬上限 5;退避从 200 ms 起指数递增 |
| `track_queue_latency` | bool | false | 记录排队等待直方图 `rwi_event_queue_latency_seconds` |

Webhook 处理器运行在专用的 tokio 运行时上,其 HTTP 推送不会与 SIP 运行时
争抢资源。worker 数量与事件队列长度在 `[proxy]` 下配置:

| 键 | 默认值 | 说明 |
|----|--------|------|
| `[proxy] rwi_webhook_worker_threads` | 2 | webhook 推送消费者的专用 tokio worker 数 |
| `[proxy] rwi_webhook_channel_size` | 512 | 事件队列长度(广播通道容量) |

### Webhook 指标

| 指标 | 类型 | 标签 | 说明 |
|------|------|------|------|
| `rwi_event_enqueued_total` | Counter | `event_type` | 网关分发推入队列的事件数 |
| `rwi_events_pushed_total` | Counter | `event_type` | 收到 2xx 响应成功投递的事件数 |
| `rwi_events_push_failed_total` | Counter | `event_type` | 推送出错或返回非 2xx 的事件数 |
| `rwi_events_push_retries_total` | Counter | `event_type` | 推送失败后的重试次数 |
| `rwi_events_dropped_total` | Counter | - | 因队列积压被跳过的事件数 |
| `rwi_event_queue_size` | Gauge | - | 配置的队列容量 |
| `rwi_event_queue_current` | Gauge | - | 当前排队中的事件数(每 5 秒采样) |
| `rwi_event_queue_latency_seconds` | Histogram | `event_type` | 排队等待时长(入队 -> 处理器出队);通过 `track_queue_latency` 开启 |

---

## 3. 信封格式

### WebSocket 事件

事件字段直接扁平化到 JSON 顶层，并携带一个内嵌的 `event_type` 键标识事件类型：

```json
{
  "event_type": "call_ringing",
  "call_id": "call-abc123",
  "caller_name": "330909",
  "callee_name": "9242000001",
  "direction": "inbound"
}
```

> 不存在 `"rwi"` 或事件名包裹对象；客户端按 `event_type` 字段分发。

### Webhook 信封

```json
{
  "rwi": "1.0",
  "timestamp": "2026-09-10T16:54:18.312004+08:00",
  "call_id": "call-abc123",
  "event_type": "call_ringing",
  "event_id": "0b8dfa2e-6f6a-4c72-9d1e-3a4d1f9e7b55",
  "event": {
    /* 与 WS 事件内容一致，但不含 event_type —— 信封顶层 event_type 是唯一来源 */
  }
}
```

| 字段 | 类型 | 说明 |
|------|------|------|
| `rwi` | string | 协议版本 `"1.0"` |
| `timestamp` | string | RFC 3339 时间戳，**服务器本地时区**（如 `+08:00`；宿主未设 `TZ` 时为 `+00:00`）。同一时刻在不同时区节点上偏移可能不同，消费方需 normalize 回 UTC 再比较 |
| `call_id` | string | 呼叫标识（广播事件为空字符串） |
| `event_type` | string | snake_case 事件类型名 |
| `event_id` | string | UUID v4 幂等键：同一次事件的多次投递（重试/重发）该值不变，接收方据此去重 |
| `event` | object | 事件载荷，字段直接扁平化（**不含 `event_type` 键**，以顶层为准） |

---

## 4. 扁平化上下文（EventCallContext）

所有 call-scoped 事件通过 `#[serde(flatten)]` 将以下字段**直接扁平化到事件 JSON 中**（不产生嵌套对象）。`None` 值自动省略不出现在 JSON 里。

| 字段 | 类型 | 说明 |
|------|------|------|
| `caller` | Option\<String\> | 主叫 SIP URI |
| `callee` | Option\<String\> | 被叫 SIP URI |
| `caller_name` | Option\<String\> | 主叫号码（标准化纯号码） |
| `callee_name` | Option\<String\> | 被叫号码 / DNIS |
| `direction` | Option\<String\> | `inbound` / `outbound` / `internal` |
| `trunk` | Option\<String\> | SIP 中继名称 |
| `app_id` | Option\<String\> | IVR 应用 ID |
| `routing_target` | Option\<String\> | 当前路由目标 |
| `agent_id` | Option\<String\> | CC 坐席 ID —— **仅当呼叫实际涉及已注册 CC 坐席时**出现 |
| `agent_name` | Option\<String\> | CC 坐席显示名（与 `agent_id` 同条件） |
| `queue_id` | Option\<String\> | 服务该呼叫的队列（如有） |
| `transfer_source` | Option\<Object\> | **转接流来源标记** —— 仅当该呼叫已进入转接流（盲转/咨询/三方）时出现，见下节 |
| `root` | Option\<Object\> | 根呼叫标识（嵌套对象，见下） |

**`root`（根呼叫）** — 标识当前呼叫的根（跨转接保持不变）：

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 根呼叫 ID |
| `caller` / `callee` | Option\<String\> | 根呼叫的主 / 被叫 |

**说明**：
- `ani` vs `caller`：`ani` 是纯号码（用于业务匹配），`caller` 是完整 SIP URI
- `dnis` vs `callee`：同上
- 上下文由 `CallMetaStore` 在 gateway 分发时自动注入，事件生产者无需手动填充

### leg_role（腿级事件语义标识）

腿级事件（携带 `leg_id` 的 `call_ringing` / `call_hangup` / `call_held` /
`call_unheld` / `dtmf`）额外携带 **`leg_role`** 字段，用于识别"这条事件只属于
哪条腿"，特别是**坐席腿**：

| 值 | 含义 |
|------|------|
| `agent` | **坐席腿** —— queue/技能组派发的 agent 腿、咨询转到已注册坐席的腿、坐席主动外呼的 caller 腿 |
| `consult` | 咨询腿且目标非注册坐席（外部专家 / 外部号码） |
| `caller` | 主叫腿（非坐席发起） |
| `callee` | 其它被叫腿（dialplan 直拨、fork 等） |

> **消费者规则**：`leg_role == "agent"` ⟺ 该事件只描述坐席腿（可再结合
> `agent_id` / `agent_name`）。session 级事件（无 `leg_id`）不带 `leg_role`。
> 配套：queue 派发 / consult 的 agent 腿 INVITE 以根 `session_id` 作为 SIP
> Call-ID（重拨为 `{session_id}-r{n}`），详见 `docs/session_id_correlation.md`。
> `media_play_*` 事件暂不携带 `leg_role`。

### transfer_source（转接流来源标记，全事件注入）

`transfer_source` 是嵌套对象（同 `call_transferred` 的字段，见该节表格）。**从转
接意图发生（stash）那一刻起，该呼叫所有带 `call_id` 的事件都自动携带它**——不只
`call_transferred`：转接目标腿/咨询腿的 `call_ringing` / `call_answered` /
`call_held` / `call_hangup`，三方合并的 `conference_*`，乃至 `queue_*` 都带。
呼叫从未进入转接流时字段**整个缺席**（默认 none，不是 null）。

注入时机与写点：

| 流程 | 首次携带时机 | 内容 |
|------|--------------|------|
| 盲转（设备 REFER / CTI / Replaces 接管） | REFER/命令受理时 | 快照于 session 变更前：IVR 节点 / 服务队列 / 转接坐席 |
| 咨询转（CTI `/consult`） | consult 腿拨出前 | 转接坐席（keep-first，不覆盖更早快照） |
| 咨询转（设备自拨 INVITE，UUI `leg=consult/transfer`） | 咨询腿 session 建立 | `agent` + 拨叫方（From user，即转接坐席）；同节点同时回填根会话 |
| 三方合并（CTI consultmerge / REFER 进会场） | 进入转接流的时刻 | 同咨询转 |

**子腿继承**：child call_id 自身 meta 无来源时，enrichment 回退借用根会话的
`transfer_source`——同一逻辑呼叫的所有腿报告一致的转接来源。事件自身显式携带
的 `transfer_source`（`call_transferred`）优先，不被 enrichment 覆盖。

**消费者区分流程**（restsend-call 单步 / 多步 / 会议）：

- 单步盲转：原 `call_id` 的事件流从受理时刻起带 `transfer_source`；
- 多步/咨询：咨询腿事件带 `transfer_source`（独立 call_id 时靠它关联逻辑呼叫），
  腿级事件另有 `leg_role=consult`；
- 三方/会议：`conference_*` 族事件与相关 `call_*` 均带 `transfer_source`。

集群已知限制：`transfer_source` 不跨节点传播（各节点 CallMetaStore 独立）；
agent 节点的 child 腿事件靠 `leg_role` + 根 `call_id` 关联。

### user_data（会话用户数据自动注入）

除上述字段外，gateway 还会把**会话用户数据**整体注入到**所有 call-scoped 事件**的 `user_data` 键下（嵌套对象，非扁平化）：

| 字段 | 类型 | 说明 |
|------|------|------|
| `user_data` | Option\<Object\> | 会话用户数据，通过 REST `PUT /calls/active/{session_id}/userdata` 或 RWI `call.set_userdata` 全量替换；未设置时不出现 |

业务系统可在通话任意阶段把 CRM 工单号、客户画像等上下文写入 `user_data`，此后每个事件（含 webhook）都自动携带，通话结束后落入 CDR `metadata["user_data"]`。变更时会发出 `call_userdata_updated` 事件（携带全量新值）。

**集群**：`user_data` 会通过集群事件通道（`event_type=user_data`）复制到所有节点；转接/迁移到其它节点的腿所发事件同样携带。REST `PUT/GET /calls/active/{session_id}/userdata` 会先在本节点处理，若本节点不承载该会话则按 session registry 转发到归属节点（含 fan-out 兜底）。转接子会话的事件会回退用根会话（`CallMeta.session_id`）的 `user_data`。

### 来源字段（gateway 自动注入）

集群模式下 gateway 还会给**所有**事件注入以下字段，Webhook 与 WS 消费者都可见：

| 字段 | 类型 | 说明 |
|------|------|------|
| `node_ip` | Option\<String\> | 本节点 cluster 内 IP（来自 `[cluster].peers` 自匹配）。仅在启用 cluster 且匹配到本机 peer 时注入；单机/NAT 不匹配时不出现 |
| `client_ip` | Option\<String\> | 坐席客户端注册 IP（`Location.destination`，WS/WebRTC 即 cc-phone 源 IP）。仅当事件载荷带 `agent_id` 且该坐席已注册时注入 |

两者都遵循“事件自身字段优先”约定——事件自身携带同名非空字段时不会被覆盖。`client_ip` 在坐席注册/注销时从 locator 捕获，分发时 O(1) 查 registry，无发射时查询。

### 字段重复说明

部分事件（如 `RecordStopped`、`IvrNodeEntered`）自身也携带 `ani`/`dnis` 等字段。当事件自身字段值为 `None` 时，`enrich()` 会自动从上下文补充。Webhook 消费者最终收到的是合并后的完整值。

---

## 5. 订阅与断线重连

### 订阅 context

```json
{
  "rwi": "1.0",
  "action_id": "sub-001",
  "action": "session.subscribe",
  "params": { "contexts": ["queue:support", "agent:*"] }
}
```

| Context 格式 | 说明 |
|---------------|------|
| `queue:<queue_id>` | 订阅指定队列事件 |
| `agent:<agent_id>` | 订阅指定坐席事件 |
| `*` | 通配，接收所有广播事件 |

### 断线重连（Session Resume）

```json
{
  "rwi": "1.0",
  "action_id": "resume-001",
  "action": "session.resume",
  "params": {}
}
```

服务端缓存最近 1000 条事件（保留 60 秒），重连后自动回放全部缓存事件（`call.resume` 携带 `call_id` 时只回放该呼叫的事件）。客户端可按 `call_id` + `event_type` 自行幂等去重。

### Webhook 投递语义（2026-10 起无发送侧去重）

Webhook **不做发送侧去重**：网关产出的每一条事件都会被投递，包括同一流程收尾时背靠背发出的同类型多条事件（如 `ivr_step_trace` 的终态条目 + `session_end` 条目）。此前 `(call_id, timestamp, event_type)` 去重会在同微秒 burst 下静默丢弃尾部事件，导致消费方丢失流程的 `end` 标识——已移除。重复投递（集群多 owner 转发、重试重发）由接收方按信封 `event_id` 幂等键自行去重。

---

## 6. 完整事件字典

> 下方各表 `+ctx` 表示该事件携带扁平化上下文字段。
> `?` 表示 `Option<T>` 字段，值为 `null` 时省略。

### 6.1 呼叫生命周期

#### call_created

分发：call_owner

呼叫创建并进入拨号（calling）阶段——入呼 INVITE 与 API 外呼（`call.originate` / outbound dial）都会触发。是任何呼叫流程的第一个事件。

| 字段 | 类型 | 说明 |
|------|------|------|
| `leg_id` | Option\<String\> | 创建的腿：入呼为主叫腿（`caller`）；API 外呼在应答前无腿注册表（省略） |
| `leg_role` | Option\<String\> | 该腿的角色（`caller`） |
| `call_id` | String | 呼叫唯一标识 |
| `context` | String | 拨号计划 context |
| `caller` | String | 主叫 SIP URI |
| `callee` | String | 被叫 SIP URI |
| `trunk` | Option\<String\> | SIP 中继名 |
| `sip_headers` | Map\<String, String\> | 创建呼叫的请求所携带的全部 SIP 头（剔除已有类型化表示的传输/对话头：Via、Call-ID、CSeq、Content-Length/Type、From、To、User-Agent、Allow、Max-Forwards；路由注入头按名字覆盖）。入呼取自初始 INVITE；外呼取自实际发出的 INVITE（含坐席自定义头与 trunk 注入头） |
| `caller_name` | Option\<String\> | 主叫号码 |
| `callee_name` | Option\<String\> | 被叫号码 / DNIS |
| `called_phone` | Option\<String\> | 实际被叫号码（外呼场景） |
| `app_id` | Option\<String\> | IVR 应用 ID |
| `routing_target` | Option\<String\> | 路由目标 |
| `uuid` | Option\<String\> | 全局 UUID（关联录音） |
| `routing_path` | Option\<Vec\<String\>\> | 路由路径 |
| `session_id` | Option\<String\> | enrichment：逻辑呼叫根 session_id |
| `direction` | Option\<String\> | enrichment：`inbound` / `outbound` / `internal` |
| `agent_id` | Option\<String\> | enrichment：发起呼叫的坐席 ID —— **仅当呼叫由已注册 CC 坐席发起时**出现（CTI 点击外呼 / 坐席发起的咨询转 C 腿等；在 `call_created` 发出前即写入，不依赖 ringing 阶段的 hook） |
| `agent_name` | Option\<String\> | enrichment：发起呼叫的坐席显示名（与 `agent_id` 同条件） |

> **注意**：所有 call 事件统一使用上下文注入的 `direction` 字段（由 `CallMetaStore` enrichment 注入）。跨腿关联请用 enrichment 注入的 `session_id`。坐席发起的外呼（invite）从 `call_created` 起即携带发起坐席（`agent_id` / `agent_name`）。

```json
{
  "rwi": "1.0",
  "call_created": {
    "call_id": "call-abc",
    "context": "inbound",
    "caller": "sip:13800138000@pbx.local",
    "callee": "sip:4000@pbx.local",
    "direction": "inbound",
    "trunk": "trunk_sip",
    "sip_headers": { "X-Tenant": "corp_a" },
    "session_id": "call-abc",
    "caller_name": "13800138000",
    "callee_name": "4000",
    "called_phone": null,
    "app_id": "ivr_sales",
    "routing_target": "queue:support",
    "uuid": "uuid-abc-123",
    "routing_path": ["menu:root", "queue:level1"]
  }
}
```

#### call_ringing

分发：call_owner（**每收到一个 provisional 响应发送一条**）

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `early_media` | bool | `true` = 暂态响应携带 SDP（183 Session Progress 或 180 带 SDP，即早期媒体）；`false` = 普通 180 Ringing。原独立的 `call_early_media` 事件已并入本事件，消费方改用此字段区分回铃音与早期媒体 |
| *+ctx* | | 扁平化上下文 |

```json
{
  "rwi": "1.0",
  "call_ringing": {
    "call_id": "call-abc",
    "early_media": false,
    "caller": "sip:13800138000@pbx.local",
    "callee": "sip:4000@pbx.local",
    "caller_name": "13800138000",
    "callee_name": "4000",
    "direction": "inbound",
    "agent_id": "1001",
    "queue_id": "support"
  }
}
```

> 被叫先回 183（带 SDP）再回 180 的呼叫会先后收到两条 `call_ringing`：`early_media` 先 `true` 后 `false`。
>
> **坐席呼叫**：呼叫涉及已注册 CC 坐席时，上下文携带 `agent_id` / `agent_name` / `queue_id` —— 取代了原先独立的 `cc_ringing` / `cc_answered` 事件。

#### call_answered / call_unbridged / call_no_answer / call_busy

分发：call_owner

**`call_answered` 按腿发（per-leg）**：每条腿的应答各发一条，携带该腿的 `leg_id` +
`leg_role`（`caller` = 队列/IVR 内主叫摘机；`agent` = 坐席腿接通；`callee` =
直答被叫；外呼场景出站 INVITE 腿即会话的 `caller` 腿）。Hold → Connected 的恢复
不算应答（由 `call_unheld` 描述）。

同时保留一条 **session 级重复事件**（`leg_id` 省略，坐席接通时最多一条）——
**已废弃**，下个版本移除；下游请迁移到按腿事件（过滤 `leg_id != null`）。
集群子腿 session 不发 session 级重复事件，其腿级事件照发。

| 字段 | 类型 | 说明 |
|------|------|------|
| `leg_id` | Option\<String\> | 应答的腿（session 级重复事件省略） |
| `leg_role` | Option\<String\> | `agent` \| `consult` \| `transfer` \| `caller` \| `callee` |
| `call_id` | String | 呼叫标识 |
| *+ctx* | | 扁平化上下文 |

> 队列/IVR 应用的呼叫时间线：主叫摘机（应用接听）发 `call_answered{leg_role:"caller"}`，
> 坐席腿接通时发 `call_answered{leg_role:"agent"}` + session 级重复事件——即坐席接听时刻。

**`call_no_answer` / `call_busy`**（API 外呼的应答失败结果，408/480/487 / 486/600）：
描述的是外呼出站 INVITE 腿——即会话的 `caller` 腿。

| 字段 | 类型 | 说明 |
|------|------|------|
| `leg_id` | Option\<String\> | 应答前无腿注册表，省略 |
| `leg_role` | Option\<String\> | `caller` |
| `call_id` | String | 呼叫标识 |
| *+ctx* | | 扁平化上下文 |

#### call_held / call_unheld

分发：call_owner

呼叫腿被保持 / 恢复（显式 Hold 命令或入向 re-INVITE 携带 `sendonly`/`inactive`）。取代原先的 `cc_held` / `cc_unheld` 事件；坐席归因经由扁平化上下文注入（涉及坐席时）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `leg_id` | String | 被保持 / 恢复的腿（`caller` / `callee` / ...） |
| *+ctx* | | 扁平化上下文 |

**本地三方合并取回**：话机在恢复被保持的主腿**之前**宣告合并（咨询腿上的 `consult-state=merged;conference-scope=local`）时，这次恢复产生的 `call_unheld` 排在 `call_consultation_released`、`conference_created`、`conference_member_joined` 之后，并额外携带：

| 字段 | 类型 | 说明 |
|------|------|------|
| `unhold_reason` | String | 固定 `conference_merge` |
| `merge_consult_session_id` | String | 宣告合并的咨询连接 |
| `media_resumed_at` | String | 主腿实际恢复时刻（RFC 3339） |
| `conference_mode` | String | `client_local` |

话机先恢复、后宣告时，`call_unheld` 仍立即发出且不带上述字段；宣告之后主通话若再次保持，这次宣告不再对后续取回生效。字段名与混音方无关：服务端混音的合并取回使用同一组字段名。

测试锚点：`merge_first_marker_orders_room_events_before_the_reasoned_unheld`、`legacy_marker_after_resume_never_stamps_a_later_unheld`（`src/proxy/proxy_call/sip_session/tests/local_merge_resume_tests.rs`）。

#### call_userdata_updated

分发：call_owner

会话用户数据被**全量替换**时发出（REST `PUT /calls/active/{session_id}/userdata` 或 RWI `call.set_userdata`）。携带完整新对象，消费方以替换本地副本的方式跟踪变更（无增量合并语义）。新值同时随后续所有 call-scoped 事件（`user_data` 键）分发，并在通话结束后写入 CDR `metadata["user_data"]`。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫会话标识（session_id） |
| `user_data` | Object | 全量新用户数据（≤ 16 KiB 的 JSON 对象） |
| *+ctx* | | 扁平化上下文 |

#### call_bridged

分发：call_owner（两条 leg 均收到）

| 字段 | 类型 | 说明 |
|------|------|------|
| `leg_a` | String | A 腿 call_id |
| `leg_b` | String | B 腿 call_id |

#### call_error

分发：有 owner 时 call_owner；无 session 的早期路由/鉴权失败走 broadcast（webhook / WS 订阅可见）。

所有"会影响通话"的子系统失败的统一事件：路由失败、通话链路上的出站 REST 调用、step IVR 下一步、TTS、队列/CC 排队、鉴权/ACL、locator 等。每个 `call_error` 都同时：
- 按 `severity` 输出对应级别的日志（`info`/`warn`/`error`）；
- 以 `TraceKind::Error` 条目写入 CDR 的 `metadata["trace"]`（带 `code`/`severity`/`detail`）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫/会话标识 |
| `session_id` | Option\<String\> | 根会话 id（无 session 的早期失败省略） |
| `stage` | String | 失败所属阶段：`routing` / `rest_api` / `ivr_step` / `tts` / `queue` / `cc` / `auth` / `acl` / `locator` / `media` / `conference` |
| `app` | String | 标准错误目录所属子系统（`CallErrInfo::app`），如 `queue`、`tts`、`http_router` |
| `code` | String | 稳定层级错误码，如 `tts.synthesis_failed`、`queue.no_agents` |
| `severity` | String | `info` / `warn` / `error`（决定日志级别） |
| `message` | String | 可读错误信息 |
| `sip_status` | Option\<u16\> | 关联的 SIP 响应码（如有） |
| `detail` | Option\<Object\> | 结构化运行时细节（url、target、attempts、agent_id 等） |

```json
{
  "rwi": "1.0",
  "event_type": "call_error",
  "call_id": "a1b2c3d4-...",
  "session_id": "a1b2c3d4-...",
  "stage": "tts",
  "app": "tts",
  "code": "tts.synthesis_failed",
  "severity": "error",
  "message": "TTS synthesis failed",
  "sip_status": null,
  "detail": { "text": "你好", "voice": "zh-CN", "error": "connection refused" }
}
```

> 级别约定：硬失败（路由/REST/step IVR/TTS/队列不可用等）为 `error`；策略性拒绝（ACL/CPS）为 `warn`；`busy`（`acl.busy_action`）与 `spam`（`http_router.spam`）为 `info`。

#### call_hangup

分发：call_owner

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `reason` | Option\<String\> | 挂机原因（见下表） |
| `hangup_by` | Option\<String\> | 归一化发起方：`agent` / `caller` / `callee` / `system` / `transfer` / `unknown`。按**首个挂断 BYE 所在 SIP 对话的远端实际角色**判定：远端是坐席腿（队列派发 / 坐席桥接 / 直拨外呼的坐席 A 腿）→ `agent`；外呼客户先挂 → `callee`；呼入客户先挂 → `caller`；与 SIP 对话位置无关 |
| `sip_status` | Option\<u16\> | SIP 响应码 |
| `duration_secs` | Option\<u64\> | 通话时长（应答 → 挂机，秒）；未应答呼叫省略 |
| *+ctx* | | 扁平化上下文（涉及坐席时含 `agent_id` / `agent_name` / `queue_id`） |

**reason 枚举值**：

| 值 | 说明 |
|----|------|
| `caller` | 主叫挂机 |
| `callee` | 被叫挂机 |
| `refer` | REFER 转接挂机 |
| `system` | 系统挂机 |
| `autohangup` | 自动挂机（超时） |
| `noAnswer` | 无应答（408/480/487） |
| `rejected` | 拒接/忙（486/600/603） |
| `canceled` | 取消（487） |
| `failed` | 通用失败（其他 4xx） |
| `serverUnavailable` | 服务不可用（5xx） |
| `rtpTimeout` | RTP 超时 |

```json
{
  "rwi": "1.0",
  "call_hangup": {
    "call_id": "call-abc",
    "reason": "caller",
    "hangup_by": "caller",
    "sip_status": null,
    "duration_secs": 42,
    "caller": "sip:13800138000@pbx.local",
    "callee": "sip:4000@pbx.local",
    "caller_name": "13800138000",
    "callee_name": "4000",
    "direction": "inbound",
    "agent_id": "1001",
    "queue_id": "support"
  }
}
```

> **坐席呼叫**：呼叫涉及已注册 CC 坐席时，挂机上下文携带 `agent_id` / `agent_name` / `queue_id`（坐席发起的挂机 `hangup_by` 记为 `agent`）。取代原先独立的 `cc_hangup` 事件。
>
> 历史沿革：曾存在独立的 `cc_hangup` 事件（更早名为 `cc_ended`，`reason` 为内部枚举 Debug 形式如 `"ByCallee"`）；先归一化为与 `call_hangup` 一致，随后完全并入 `call_hangup`。

##### 迁移对照表：原 `cc_*` 事件 → 统一 `call_*`

CC addon 的独立呼叫生命周期事件已移除。坐席归因改由核心事件的扁平化上下文富化（`agent_id` / `agent_name` / `queue_id`）承载，**仅当涉及已注册 CC 坐席时出现**：

| 原事件 | 统一后的表达 | 说明 |
|---|---|---|
| `cc_ringing` | `call_ringing`（+ctx） | `early_media` 为核心事件自有字段；每个 provisional 响应一条 |
| `cc_answered` | `call_answered`（+ctx） | 按腿发射：每条腿应答各发一条；原单条 session 级事件（无应用 `accept_call`、外呼 200 OK、队列坐席腿接通）现为已废弃的重复事件 |
| `cc_hangup` | `call_hangup`（+ctx、`duration_secs`） | `reason`/`hangup_by` 词汇表不变；未应答呼叫 `duration_secs` 省略（不再为 0） |
| `cc_held` | `call_held`（+ctx） | `leg_id` 不变 |
| `cc_unheld` | `call_unheld`（+ctx） | `leg_id` 不变 |

分发模式由 broadcast 改为 `call_owner`；webhook / event-tap 投递不受影响（所有分发模式都会转发）。事件同时进入 resume 缓存（重连可回放）。**Webhook 允许列表**（`[rwi_webhook].events`）中引用 `cc_*` 名称必须改为 `call_*` —— 未知名会静默过滤掉所有事件。

### 6.2 转接事件

#### call_transferred / call_transfer_accepted

分发：call_owner

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `transfer_target` | Option\<String\> | 原始转接目标字符串（如 `queue:queue-name?target=skillgroup:tech-support_G`，或路由表兜转的裸号码）。在 SIP REFER Replaces 接管等场景下为 `None`。 |
| `transfer_target_type` | Option\<String\> | 解析后的目标类型：`queue` \| `ivr` \| `route_point` \| `voicemail` \| `conference` \| `bridge` \| `sip`。未知时省略。 |
| `transfer_source` | Option\<Object\> | 转接流来源。`call_transferred` 显式携带（转接完成时刻的来源）；**其余 call_* 事件经扁平化上下文注入**（stash 之后全程携带），字段见 §4 transfer_source 小节。 |
| *+ctx* | | 扁平化上下文 |

`transfer_source` 嵌套字段（均可选）：

| 字段 | 类型 | 说明 |
|------|------|------|
| `source_type` | String | `ivr`（从运行中的 IVR 流程转出）\| `queue`（由排队呼叫的坐席发起）\| `agent`（归因到已知坐席腿的转接）。当前代码仅产生这三个值 |
| `name` | Option\<String\> | 来源 IVR 名称（如 `main-ivr`）或队列名（如 `sales`）；`agent` 分支不使用（看 `agent_name`） |
| `ivr_node_id` | Option\<String\> | 转接发生时呼叫所在的 IVR 节点 |
| `agent_id` | Option\<String\> | 发起转接的坐席（已知时） |
| `agent_name` | Option\<String\> | 发起转接的坐席显示名 —— 仅当 `agent_id` 来自 CC hook 解析（与 `agent_name` 配对发布）时携带；来源腿兜底解析出的 id 不带名字 |

示例 — 从 IVR 节点盲转到队列：

```json
{
  "event_type": "call_transferred",
  "call_id": "a1b2c3",
  "transfer_target": "queue:sales",
  "transfer_target_type": "queue",
  "transfer_source": {
    "source_type": "ivr",
    "name": "main-ivr",
    "ivr_node_id": "menu-2"
  }
}
```

示例 — 坐席直接发起转接（无 IVR/队列上下文）：

```json
{
  "event_type": "call_transferred",
  "call_id": "a1b2c3",
  "transfer_target": "sip:1003@rustpbx.com",
  "transfer_target_type": "sip",
  "transfer_source": {
    "source_type": "agent",
    "agent_id": "1002",
    "agent_name": "Bob"
  }
}
```

说明：

- 盲转到会话内应用目标（`queue:` / `ivr:` / `toivr:` / `voicemail:` /
  `conference:`）在交接完成时发出 `call_transferred`；SIP URI 目标在
  拨叫/REFER 成功时发出。
- 盲转**裸号码**且路由表映射到队列或应用时，会在原会话内启动对应
  流程（`transfer_target_type` 为 `queue` / `ivr`，`transfer_target`
  保留原始号码）。CTI/API 转接与话机 REFER 均受
  `proxy.route_originated_calls` 门控。
- CC 咨询转完成（`/consult/{tid}/complete`）发出的 `call_transferred`
  同样以 `transfer_source.source_type = "agent"` 归因到发起咨询转的坐席。
- 盲转 REFER 产生的新腿（转接目标腿）不发 `call_created`，但会继承
  发起转接坐席的 `agent_id` / `agent_name`，其后续事件
  （`call_answered` / `call_hangup` 等）继续携带坐席上下文。

#### seat_transfer_release（`call_transferred` 与 `call_hangup` 上的可选对象）

**承诺**（每条对应测试，见 `sip_session/tests/seat_transfer_tests.rs`）：

- 坐席归因的转接（`transfer_source` 携带 `agent_id`，转接方腿有坐席归属）
  转到应用目标（满意度 IVR / 其他 IVR / 路由点 / 下一队列）确认成功后，
  `call_transferred` 携带 `seat_transfer_release` 对象
  （测试 `seat_release_rides_the_agent_transfer_callback`）。
- 原坐席腿自身的 leg 级 `call_hangup`（scope=leg）携带**完全相同**的对象，
  `operation_id` / `source_leg_uid` / `committed_at` 与转接回调一致；
  真实挂机原因（`reason` / `hangup_by`）保持原样
  （测试 `transferors_bye_repeats_the_identical_release_exactly_once`、
  `customer_first_hangup_cleanup_carries_the_release`）。
- 整通挂机（scope=call）与其它腿的挂机**不携带**该对象，也不消费它
  （测试 `release_spreads_to_no_session_event_or_other_leg`）。
- 无坐席归因的转出（IVR/队列自身发起）不产生该对象，后续普通挂机同样干净
  （测试 `non_agent_transferor_commits_no_release`）。
- 原腿重新建腿（同一槽位新 `lifecycle_id`）不继承此前实例的对象；新一次
  转出使用新的 `source_leg_uid` 与 `operation_id`
  （测试 `re_dialed_leg_in_the_same_slot_inherits_no_release`）。
- 跨节点 API 转接路径：调度节点把已提交对象随集群 BYE 传给坐席归属节点，
  仅归属节点上报原坐席腿挂机；根不匹配、坐席不匹配或非集群来源的 BYE
  保持普通挂机（测试
  `cluster_bye_carries_the_seat_release_to_the_leg_home_node`）。
- 转接失败 / 取消不产生对象；此后正常挂机不会被识别为转接释放
  （对象仅在既有转接成功回调的同一时刻提交，失败路径无提交点）。
- 回放 / 重发复用原对象（对象在发射时随事件缓存，见 `RwiEvent` 缓存路径）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `operation_id` | UUID | 每次转接操作唯一；重发与回放复用原值，失败后重新发起另取新值 |
| `root_session_id` | String | 逻辑根会话，跨节点 / 子会话 / 后续清理保持一致 |
| `source_leg_uid` | UUID | 原坐席腿实例唯一标识（`Leg::lifecycle_id`）；换槽位保持不变，重新建腿更换 |
| `source_leg_id` | String | 转出前原坐席腿在确认节点上的 `leg_id`（排查用，不单独作为去重依据） |
| `source_agent_id` | String | 转出前实际服务客户的坐席 |
| `target_type` | String | 与该事件 `transfer_target_type` 一致 |
| `target` | String | 与该事件 `transfer_target` 一致 |
| `committed_at` | String | PBX 确认交接成功的时间（RFC 3339 带时区）；后续挂机与重发保留原值 |

#### attended_transfer（`call_transferred` 上的可选对象，外呼咨询转外线）

**签发前提**：配对的唯一依据是“被替换对话所属的咨询会话已记录本主通为其
父会话”（`consult_parent_session_id`）。该记录由咨询 INVITE 建立会话时写入，
条件是：INVITE 携带 `User-to-User: …;purpose=call-center;leg=consult`、来自
已认证坐席、且该坐席在这通主通上处于 Busy；主通不在本节点时，共享会话
注册表须仍列出该通话（测试
`review_marked_consult_of_a_peer_homed_main_records_and_publishes_its_parent`、
`review_marked_consult_without_a_local_main_stays_unmarked_on_a_single_node`）。
不满足的终端（例如不带 `leg=consult` 的第三方话机）拿不到配对对象，转接本身
不受影响。

**确认时机**：REFER 受理时（被替换对话仍存活、归属可证）确认并冻结
`(M, Q, A, 被替换对话)`；最终 NOTIFY 成功时发布。受理时对共享会话注册表至多
做一次主键读（仅当被替换对话不在本节点），不调用其它节点。

**承诺**（每条对应测试）：

- 确认成功（最终 NOTIFY 200）的 `call_transferred` 携带 `attended_transfer`，
  指向主通 M、本轮实际参与的咨询 Q 与转出坐席 A，并与咨询侧
  `call_consultation_origin`（`consultation_stage=released`）的
  `consult_parent_session_id=M`、`consult_session_id=Q`、`agent_id=A` 一致
  （测试 `attended_refer_success_pairs_main_with_the_replaced_consult`；真实
  SIP 交叉核对 `test_attended_refer_publishes_the_mq_a_pairing`）。
- 清理窗口：被替换对话在受理与最终 NOTIFY 之间被拆线并注销，配对不丢
  （主通侧 `review_frozen_pairing_survives_replaced_dialog_teardown`、咨询侧
  `review_consult_side_freeze_names_the_marked_parent_and_itself`；relayed 路径
  `test_relayed_attended_refer_keeps_the_pairing_after_the_replaced_dialog_is_gone`）。
- 配对由真实的受理入口入库（测试
  `review_refer_acceptance_stores_the_pairing`）。
- 角色不随 REFER 发起侧互换（测试 `consult_side_refer_keeps_roles_stable`；
  真实 SIP `test_consult_side_attended_refer_publishes_the_same_pairing`）。
- `main_session_id` 恒为主通的**逻辑根**，与咨询侧记录的父会话同一口径
  （测试 `review_pairing_main_is_the_logical_root_on_both_sides`）。
- 冻结值只属于一次 REFER：多轮咨询只关联 Replaces 实际指向的那一轮，上一轮
  的值不会被后续 REFER 发布（测试
  `attended_pairing_points_at_the_replaced_round_only`、
  `review_stale_confirmation_from_an_earlier_refer_is_never_published`、
  `review_completion_consumes_only_its_own_replaced_dialog`）。
- 归属冲突省略对象：被替换对话的父会话指向另一主通，或咨询侧记录的父会话
  与被替换主通不一致（测试
  `review_main_side_conflicting_parent_freezes_nothing`、
  `review_consult_side_conflicting_parent_keeps_the_plain_callback`）。
- 无父子标记、角色不可证时省略对象，绝不发布互换的 M/Q（测试
  `review_unmarked_consult_side_refer_publishes_no_pairing`、
  `review_unmarked_replaced_dialog_publishes_no_pairing`）。
- 失败 / 取消不发布（测试 `attended_refer_failure_carries_no_pairing`）。
- 跨节点：被替换对话归属在其它节点时，经共享会话注册表的一次主键读确认
  ——咨询会话发布的 dialog 别名行携带其父会话（内存与数据库后端
  `review_cross_node_consult_alias_confirms_the_pairing`、
  `review_cross_node_consult_alias_confirms_the_pairing_on_the_db_registry`、
  `review_cross_node_main_alias_confirms_the_consult_side_pairing`；真实双节点
  `test_cross_node_consult_publishes_its_parent_with_the_dialog_alias`）。
- 省略对象的一切场合——被替换对话哪里都解析不到（含可规范化的 32 位十六进制
  Call-ID，继承开关开/关两态）、共享注册表无行 / 无父会话 / 父会话不匹配 /
  故障 / 超时——都只发普通 `call_transferred`（目标 / 类型 / 来源字段完整，
  恰一次），绝不以对话 Call-ID 派生或生成咨询会话 id（测试
  `review_unregistered_replaces_from_main_does_not_invent_a_consult_id`、
  `review_consult_side_unresolvable_main_keeps_plain_callback`、
  `review_cross_node_lookup_without_a_matching_parent_confirms_nothing`、
  `review_stalled_shared_lookup_gives_up_at_the_budget`）。
- 无 Replaces 的转接不携带对象（测试
  `transfer_without_replaces_keeps_the_plain_callback`）。

**对象的存在即“已确认配对”，缺对象仅表示关联信息不足，绝非转接失败。**
已知限制：主通是未采纳根 id 的子会话且归属在其它节点时（仅出现在混跑旧版本
的集群），咨询侧发起的跨节点配对省略对象。

| 字段 | 类型 | 说明 |
|------|------|------|
| `operation_id` | UUID | 本次确认成功的转接操作；重发与回放复用原值 |
| `main_session_id` | String | 主通 M 的逻辑根，与咨询侧 `consult_parent_session_id` 一致 |
| `consult_session_id` | String | 实际参与转接的咨询 Q，与咨询侧 `consult_session_id` 一致 |
| `source_agent_id` | String | REFER 受理时的转出坐席 A，与咨询侧 released 事件的 `agent_id` 一致 |
| `committed_at` | String | PBX 确认最终成功的时间（RFC 3339 带时区）；重发不改写 |

#### call_transfer_failed

分发：call_owner

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `sip_status` | Option\<u16\> | SIP 状态码 |
| `reason` | Option\<String\> | 失败原因 |
| `transfer_target` | Option\<String\> | 原始转接目标字符串（同上） |
| `transfer_target_type` | Option\<String\> | 解析后的目标类型（同上） |
| *+ctx* | | 扁平化上下文 |

#### consult_switched

分发：broadcast

咨询转接中客户/被咨询方通话对象切换时触发（owner-anchored consult 流程）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `transfer_id` | String | 转接事务 ID |
| `talking_to` | String | 当前通话对象：`customer` \| `consult` |
| *+ctx* | | 扁平化上下文 |

#### conference_auth_result

分发：broadcast

客户对会议授权 IVR 的 DTMF 应答结果（`conference_auth` 流程）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `transfer_id` | String | 转接事务 ID |
| `result` | String | `authorized` \| `denied` \| `timeout` |
| *+ctx* | | 扁平化上下文 |

### 6.3 媒体事件

#### media_hold_started / media_hold_stopped

分发：call_owner

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| *+ctx* | | 扁平化上下文 |

> `media_stream_started` / `media_stream_stopped` 已随 `media.stream_start`
> / `media.inject_start` 命令一并移除。实时双向 PCM 改用
> `call.transfer` → `voip_bridge:` WebSocket 端点（呼入/外呼均支持），
> 不再产生这两个事件。

#### media_ringback_passthrough_started

分发：call_owner

| 字段 | 类型 | 说明 |
|------|------|------|
| `source` | String | 源 leg call_id |
| `target` | String | 目标 leg call_id |

> 只有 `started` 事件；回铃透传结束不发 `stopped` 事件（代码中无该定义）。

#### media_play_started / media_play_finished

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `leg_id` | Option\<String\> | 目标 leg |
| `track_id` | String | 播放 track ID |
| `interrupted` | bool | `media_play_finished` 专用：是否被 DTMF 中断 |
| *+ctx* | | 扁平化上下文 |

#### dtmf

分发：call_owner

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `digit` | String | DTMF 按键（`0`-`9`、`*`、`#`） |
| `leg_id` | Option\<String\> | 产生 DTMF 的 leg |
| `extra` | Option\<Object\> | 附加数据（扩展字段，默认 `null`） |
| *+ctx* | | 扁平化上下文 |

#### dtmf_collected / dtmf_collection_timeout

分发：call_owner

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `leg_id` | String | DTMF 来源 leg |
| `leg_role` | Option\<String\> | 来源腿语义（IVR 交互腿为 `caller`；无法判定时省略） |
| `digits` | String | `dtmf_collected` 专用：收集到的按键串 |
| *+ctx* | | 扁平化上下文 |

---

### 6.4 录音事件

#### record_started / record_paused / record_resumed

分发：call_owner

> 触发方式：通过 `RecordStart` / `RecordPause` / `RecordResume` / `RecordStop` RWI 命令触发，**非自动**。录音不会在通话接通后自动开始。不存在 `record_failed` 事件——启动/停止失败通过命令错误响应返回。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `unique_id` | Option\<String\> | 录音唯一标识（UUID v4，仅 `record_started` 携带；与后续 `record_stopped` / `recording_metadata_available` 一致，可用于对账同一份录音） |
| *+ctx* | | 扁平化上下文 |

#### record_stopped（增强版）

分发：call_owner

> 触发方式：通过 `RecordStop` RWI 命令触发，**非自动**。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `duration_secs` | Option\<u64\> | 录音时长（秒） |
| `filename` | Option\<String\> | 录音文件名 |
| `unique_id` | Option\<String\> | 录音唯一标识（UUID v4，**每段录音独立生成**，非 `call_id`；与 `record_started` / `recording_metadata_available` 携带的一致） |
| `file_size` | Option\<u64\> | 文件大小（字节） |
| `download_url` | Option\<String\> | 下载地址 |
| `caller_name` | Option\<String\> | 主叫号码 |
| `callee_name` | Option\<String\> | 被叫号码 |
| `called_phone` | Option\<String\> | 实际被叫号码 |
| `call_type` | Option\<String\> | `inbound`/`outbound`/`internal`/`consult` |
| `agent_id` | Option\<String\> | 坐席 ID |
| `agent_name` | Option\<String\> | 坐席名称 |
| `call_start_time` | Option\<String\> | 通话开始时间（ISO 8601） |
| `call_end_time` | Option\<String\> | 通话结束时间 |
| `upload_time` | Option\<String\> | 上传完成时间 |
| `switch_flag` | Option\<String\> | 站点标识（如 `ks`、`bj`） |
| `session_id` | Option\<String\> | enrichment：逻辑呼叫根 session_id |

> 注意：`record_stopped` 不携带完整扁平化上下文的 typed 字段，但 `enrich()` 会从 CallMetaStore 补充 `session_id` 等缺失键。旧字段 `root_call_id` 已移除。
>
> **版本兼容**：≤ 0.5.0 的版本中 `unique_id` 误填为 `call_id`；自 0.5.1 起 `unique_id`
> 为**每段录音独立生成的 UUID**（与 `record_started` / `recording_metadata_available`
> 一致，用于对账）。下游若曾按 `unique_id == call_id` 关联，请改用 `call_id` 字段本身。

```json
{
  "rwi": "1.0",
  "record_stopped": {
    "call_id": "call-abc",
    "duration_secs": 51,
    "filename": "uuid_2026-05-14_08-11-49.mp3",
    "unique_id": "0e1c8a52-6f1e-4c8d-9a52-6ff5b0f5f9b1",
    "file_size": 149517,
    "download_url": "https://storage.example.com/rec.mp3",
    "caller_name": "330909",
    "callee_name": "9242000001",
    "called_phone": "018659727661",
    "call_type": "outbound",
    "agent_id": "451447",
    "agent_name": "luoxiaofeng90_v",
    "call_start_time": "2026-05-14T08:11:35Z",
    "call_end_time": "2026-05-14T08:12:26Z",
    "upload_time": "2026-05-14T16:14:46Z",
    "switch_flag": "ks",
    "session_id": "call-root-42"
  }
}
```

#### recording_metadata_available

分发：call_owner

录音文件上传完成后触发，包含完整元数据。

> **分段录音**：通话内每段录音（IVR 段、坐席段等）上传成功后**各自触发一条**本事件——`filename` / `download_url` / `file_size` 为该段独有，`extra` 在呼叫级元数据之外附带 `seq`（本通通话内序号）、`label`（坐席 id 或 IVR 名）、`segment_type`、`segment_id`、`started_at` / `ended_at`。每段独立通知——不存在呼叫级汇总事件(见下"通知契约")。
>
> **`full` 标志**：每条 `recording_metadata_available` 的 `metadata` 均携带布尔字段 `full`——分段文件事件为 `false`；`true` 仅出现在 SipFlow 整通产物（无本地分段文件）的那条事件上。
>
> **通知契约（破坏性变更）**：每通电话只存在「每个录音产物一条」完成通知——多分段呼叫（如 IVR 段 + 坐席段）各自发一条、不再有呼叫级聚合事件；`record_end` 亦已移除。CDR 的 `metadata.recording_segments` 保持原生 JSON 数组，供需要整通汇总的消费方读取。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `metadata` | RecordingMetadata | 录音元数据（见下表） |

**RecordingMetadata 字段**（typed 字段 + `extra` 透传袋）：

| 字段 | 类型 | 说明 |
|------|------|------|
| `unique_id` | Option\<String\> | 录音唯一标识（UUID v4，验收字段 `uniqId`；与同一段录音的 `record_started` / `record_stopped` 一致） |
| `full` | bool | 呼叫级聚合事件（全部分段上传完成）为 `true`；分段事件为 `false`。缺省时按 `false` 容错反序列化 |
| `filename` | String | 录音文件名 |
| `file_size` | u64 | 文件大小（字节） |
| `download_url` | Option\<String\> | 下载地址 |
| `caller_name` / `callee_name` | Option\<String\> | 主 / 被叫号码 |
| `call_type` | String | 呼叫类型 |
| `call_start_time` / `call_end_time` / `upload_time` | Option\<String\> | 通话开始 / 结束 / 上传完成时间 |
| *(其他任意键)* | String | `extra` 透传袋（`#[serde(flatten)]`）：addon 写入的扁平字符串键（如 `agent_id`、`queue_id`、`tenant_id`、`switch_flag`）原样透传，核心不命名 |

> 注意：`unique_id` 为 typed 字段，每段录音上传事件各自携带该段的唯一标识；`agent_id` 等业务字段依赖 addon 是否写入 `extra`。

RWI WebSocket 帧（payload 平铺，`event_type` 由网关注入）：

```json
{
  "event_type": "recording_metadata_available",
  "call_id": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40",
  "metadata": {
    "filename": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40_02_1001.wav",
    "file_size": 153344,
    "unique_id": "0e1c8a52-6f1e-4c8d-9a52-6ff5b0f5f9b1",
    "download_url": "./config/recorders/20260910/0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40_02_1001.wav",
    "caller_name": "330909",
    "callee_name": "1001",
    "call_type": "inbound",
    "call_start_time": "2026-09-10T08:54:01.155781+00:00",
    "call_end_time": "2026-09-10T08:54:48.155781+00:00",
    "upload_time": "2026-09-10T08:54:18.157941+00:00",
    "full": false,
    "segment_id": "9c1f02ab",
    "queue_id": "support",
    "label": "1001",
    "agent_name": "Agent 1001",
    "agent_id": "1001",
    "started_at": "2026-09-10T08:54:18.155781+00:00",
    "segment_type": "agent",
    "seq": "2",
    "ended_at": "2026-09-10T08:54:46.155781+00:00"
  }
}
```

Webhook 投递使用信封（`webhook.rs`：`rwi` / `event_id` 幂等键 / `timestamp` / `event` 内嵌同一 payload，但 `event` 内不含 `event_type`）：

```json
{
  "rwi": "1.0",
  "event_id": "6b1f0a44-2f0e-4a3e-8e5d-9c7b1d2e3f45",
  "timestamp": "2026-09-10T16:54:18.312004+08:00",
  "call_id": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40",
  "event_type": "recording_metadata_available",
  "event": {
    "call_id": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40",
    "metadata": {
      "filename": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40_02_1001.wav",
      "file_size": 153344,
      "unique_id": "0e1c8a52-6f1e-4c8d-9a52-6ff5b0f5f9b1",
      "download_url": "./config/recorders/20260910/0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40_02_1001.wav",
      "caller_name": "330909",
      "callee_name": "1001",
      "call_type": "inbound",
      "call_start_time": "2026-09-10T08:54:01.155781+00:00",
      "call_end_time": "2026-09-10T08:54:48.155781+00:00",
      "upload_time": "2026-09-10T08:54:18.157941+00:00",
      "full": false,
      "segment_id": "9c1f02ab",
      "queue_id": "support",
      "label": "1001",
      "agent_name": "Agent 1001",
      "agent_id": "1001",
      "started_at": "2026-09-10T08:54:18.155781+00:00",
      "segment_type": "agent",
      "seq": "2",
      "ended_at": "2026-09-10T08:54:46.155781+00:00"
    }
  }
}
```

> 上面是坐席段的真实序列化输出（`cargo test segment_metadata_wire_shape -- --nocapture`）：文件名 `filename` 中 seq 为两位零填充（`_02_`）；`extra` 内所有值均为字符串（`seq` 数字同样序列化为 `"2"`）；`extra` 键序不定（HashMap）；typed 字段为 `None` 时整个键不出现（如无主被叫信息时没有 `caller_name`/`callee_name`）。`download_url`：`type=local` 为归档路径（`{path}/{YYYYMMDD}/{filename}`），`type=http`/`s3` 为上传返回/预构造的 URL。addon 透传键（wholesale 的 `switch_flag` 等）原样附加；不存在 `unique_id` typed 字段。无分段录音时（整通文件录制 / SipFlow）事件保持单条形态，`metadata` 不含 `seq` / `label` / `segment_*` 键；SipFlow 整通产物的那条携带 `full: true` 与 `source: "full"`。
>
> **CDR-only 键不进入事件载荷**：`trace`（console 时间线）、`recording_segments`（完整分段数组，见下）、`media_quality`（RTP 质量统计）、`self_ip`（节点 IP，事件层由 gateway 注入 `node_ip`）、`session_id`（与事件层 `session_id` 上下文字段重复）只保留在 CDR `metadata` 中供 console 使用，`metadata` 透传袋会将其剔除。一等字段 `source`（录音来源：`ivr`/`agent`/`consult`/`ringing`/`voicemail`/`full`/`external`）随每条事件携带。

#### record_end（已移除）

> **⚠️ 破坏性变更（录音通知去重）**：`record_end` 事件已不再发送。每通电话的录音完成通知现在只有**每个录音产物一条** `recording_metadata_available`（分段文件各一条、SipFlow 整通产物一条）；此前多分段呼叫收到的呼叫级聚合事件与 `record_end` 汇总均已删除。需要整通汇总的消费方按 `call_id` 聚合分段事件，或读取 CDR 的 `recording_segments`。历史字段文档保留如下以供迁移参考。
>
> | 字段 | 类型 | 说明 |
> |------|------|------|
> | `call_id` | String | 呼叫标识 |
> | `url` | Option\<String\> | 上传 URL（有上传时）或本地文件路径（无上传时），SipFlow 场景为媒体文件 URL |
> | `duration_secs` | u64 | 录音时长（秒） |
> | `file_size` | u64 | 文件大小（字节） |

#### transcript_started / transcript_segment / transcript_error / transcript_ended

分发：call_owner

> 触发方式：懒启动——首个 SSE 订阅者连接 `GET /cc/calls/{call_id}/transcript`（或发送 `StartTranscription` 命令）时自动开始；最后一个订阅者断开或通话挂断时停止。参见 [Live Transcript SSE API](live_transcript_api.md)。

**transcript_started**

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `sides` | Vec\<String\> | 开启 ASR 流的侧（`"caller"` / `"callee"`） |
| `provider` | Option\<String\> | provider 标识（如 `"deepgram"`） |

**transcript_segment**

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `side` | String | `"caller"` / `"callee"` |
| `text` | String | 识别文本 |
| `partial` | bool | `true` = 中间假设（会被同侧后续 segment 替换），`false` = 最终结果 |
| `start_ms` | u64 | 相对转录起点偏移（毫秒） |
| `end_ms` | u64 | 相对转录起点偏移（毫秒） |
| `lang` | Option\<String\> | 语言 |

**transcript_error**

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `side` | Option\<String\> | `null` = 整个 provider 不可用（流终止）；非 null = 单侧失败（流继续） |
| `error` | String | 错误信息 |

**transcript_ended**

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `reason` | String | `"stopped"`（订阅者全部断开）/ `"call_ended"` 等 |

**transcript_final**

> 每一句**最终识别结果**的独立事件：在对应 `transcript_segment`（`partial=false`）之外额外发布，字段一致并增加 `provider`。`[rwi_webhook]` 配置 `events = ["transcript_final"]` 即可只订阅每句终稿、不收中间假设（"说完一句发一个 webhook"）。注意与 `realtime_event`（AI 语音桥）内部的 `transcript_final` kind 无关——那是 realtime 桥的透传负载。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `side` | String | `"caller"` / `"callee"` |
| `text` | String | 最终识别文本 |
| `start_ms` | u64 | 相对转录起点偏移（毫秒） |
| `end_ms` | u64 | 相对转录起点偏移（毫秒） |
| `lang` | Option\<String\> | 语言 |
| `provider` | Option\<String\> | provider 标识（如 `"deepgram"`） |

---

### 6.5 IVR 事件

所有 IVR 事件携带扁平化上下文。

#### ivr_node_entered

分发：fan_out_to_context

呼叫进入 IVR 节点（菜单、播放提示音等）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `node_id` | String | 节点 ID |
| `node_name` | String | 节点名称 |
| `node_type` | String | 节点类型（`menu`、`prompt`、`transfer` 等） |
| `app_id` | String | IVR 应用 ID |
| `entry_time` | String | 进入时间（ISO 8601） |
| `caller_name` | Option\<String\> | 主叫号码 |
| `callee_name` | Option\<String\> | 被叫号码 |
| `routing_target` | Option\<String\> | 路由目标 |
| `previous_node_id` | Option\<String\> | 上一个节点 ID |
| *+ctx* | | 扁平化上下文 |

#### ivr_node_exited

分发：fan_out_to_context

呼叫退出 IVR 节点。

> **会话终止时也会触发**：当 sip_session 在执行中被终止（主叫挂机、系统取消等），内置（tree 模式）IVR 也会 emit 本事件记录主叫当时所在的节点，此时 `hangup_reason` 被填充（取值：`cancelled`、`remote_hangup`、`hangup`、`error` 等），`call_result` 为 `"hangup"`。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `node_id` | String | 节点 ID |
| `node_name` | String | 节点名称 |
| `result_value` | Option\<String\> | 用户按键或分支结果 |
| `duration_ms` | u32 | 节点停留时长（毫秒） |
| `exit_time` | String | 退出时间 |
| `next_node_id` | Option\<String\> | 下一个节点 ID（Menu 跳转时填充；终态节点为空） |
| `hangup_reason` | Option\<String\> | 挂机原因（会话终止时取值：`cancelled`/`remote_hangup`/`hangup` 等） |
| `call_result` | Option\<String\> | 通话结果 |
| `end` | Option\<bool\> | **结束标识**：该节点动作终结了流程（挂机/转接/跳转/退出）或会话在其上被终止时为 `true`；流程继续时省略 |
| *+ctx* | | 扁平化上下文 |


#### ivr_flow_completed

分发：fan_out_to_context

IVR 流程完成（执行了终止动作：转接、排队、留言、挂机）。

> **会话终止时也会触发**：内置（tree 模式）IVR 在 sip_session 执行中被终止（主叫挂机 `remote_hangup`、系统取消 `cancelled` 等）时会以 `final_result` 记录终止原因，并携带 `total_nodes_traversed` 统计信息。`final_result` 取值：`transferred`、`queue`、`voicemail`、`hangup`、`abandoned`、`cancelled`、`remote_hangup`、`error` 等。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `app_id` | String | IVR 应用 ID |
| `total_nodes_traversed` | u32 | 经过的节点总数 |
| `total_duration_ms` | u32 | IVR 总耗时（毫秒） |
| `final_result` | String | 最终结果（`transferred`、`voicemail`、`abandoned`、`cancelled`、`remote_hangup` 等） |
| `completion_time` | String | 完成时间 |
| `final_routing_target` | Option\<String\> | 最终路由目标 |
| `end` | bool | 恒为 `true` —— 本事件即流程结束标识，便于消费方在各 IVR 事件上按 `end` 统一过滤 |
| *+ctx* | | 扁平化上下文 |

```json
{
  "rwi": "1.0",
  "ivr_flow_completed": {
    "call_id": "call-abc",
    "app_id": "ivr-sales",
    "total_nodes_traversed": 3,
    "total_duration_ms": 15200,
    "final_result": "transferred",
    "completion_time": "2026-05-14T17:55:00Z",
    "final_routing_target": "queue:support",
    "caller": "13800138000",
    "direction": "inbound"
  }
}
```

#### ivr_step_trace

分发：fan_out_to_context

Step-Mode IVR 跟踪事件。每一步 provider 往返或动作执行完成时产生。

> **会话终止条目（`session_end`）**：当 IVR 会话结束（含主叫挂机 `RemoteHangup`、系统取消 `Cancelled`）时，会额外 emit 一条 `trigger.type="session_end"` 的跟踪事件，`action_type`/`step_id`/`step_name` 记录最后执行的节点，并填充 `end_reason`/`end_detail` 表示整个会话的结束原因。外部 provider 的 `/end` webhook 在**所有会话终结时都会调用——包括主叫挂机（`user_hangup`）**；仅系统取消（`Cancelled`，进程关停）跳过，避免重启风暴冲击 provider（本地跟踪事件在任何情况下照常发出）。
>
> **next / end 协议（逐节点执行标识）**：每条步骤事件回答"执行了什么节点、接下来去哪 / 流程是否结束"：
> - 存在下一个节点 → 事件携带 `next_node_id`/`next_step_id`（步骤模式下取值相同，均为后继节点 `step_id`；事件在后继节点解析后发出，保证必带）；
> - 无下一个节点（挂机/跳转等终态节点）→ 该步骤事件携带 `end: true`；
> - 主叫挂断等会话终止 → 最后一步的 trigger 改写为 `user_hangup` 且携带 `end: true`，随后的 `session_end` 条目亦携带 `end: true`。
>
> **单条完成事件**：每个步骤（含等待类：播放、收号、转接等待结果）只在完成时发出**一条**跟踪事件。`trigger` 保留触发该步骤的原始来源（如 `phone_collected`、`dtmf`）及 detail，以 `step_end_time` 有值作为完成标记；不发送任何中间态或重复事件。
>
> **生命周期 exactly-once 契约**：一个逻辑 IVR 流程（含 voip_bridge 往返、队列 return、JumpIvr 跳转）中，`trigger.type="session_start"` 与 `trigger.type="session_end"` 各**只出现一次**：
> - `session_start` 仅在流程真正首次进入时的首个节点跟踪事件上出现；
> - bridge / queue / JumpIvr 等可恢复交接**不会**触发 `session_end`（流程并未结束）；
> - 可恢复交接的原因由**交接节点自身的完成条目**携带：其 `end_reason` 填 `transfer` / `transfer_to_queue` / `transfer_to_ivr`，`end_detail` 填交接目标（如 `toivr:39230?...`）。消费方据此可区分"IVR 因跳转而结束"与"IVR 最终挂断"——最终结束原因仍以全流程唯一的 `session_end` 为准；
> - 可恢复交接期间挂机或后继应用启动失败，由 proxy 合成补发唯一的 `session_end`（主叫挂机 `user_hangup`、RTP 超时 `timeout`、系统挂断 `hangup`、启动失败 `error`；节点上下文取自 bridge trace context）；
> - 挂起期间返回的流程，恢复后首个节点的触发类型为 `resume`（无缓冲按键）或 `dtmf`（有缓冲按键），不会再次出现 `session_start`。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `session_id` | String | 会话 ID |
| `caller` | String | 主叫 |
| `callee` | String | 被叫 |
| `step_index` | u32 | 步骤序号：每次 provider `/step` 往返 +1（首个节点为 1）；终止类动作（Transfer/Hangup/Exit）及录制控制步骤在记录前再 +1。bridge 按键等 proxy 派生条目通过 `_rst_step_index` 透传同值，无节点上下文时为 0 |
| `trigger` | Object | 触发该步骤的结构化信息，见下方说明 |
| `action_type` | String | 动作类型（如 `Transfer`、`Prompt`、`DtmfMenu`） |
| `action_json` | Option\<String\> | 动作详情 JSON |
| `duration_ms` | u64 | 步骤执行耗时（毫秒），始终有值 |
| `error` | Option\<String\> | 错误信息 |
| `step_id` | Option\<String\> | 当前节点 ID，由 Provider 通过 ActionNode.step_id 返回 |
| `step_name` | Option\<String\> | 当前节点名称，由 Provider 通过 ActionNode.step_name 返回 |
| `step_start_time` | Option\<String\> | 当前步骤开始时间（ISO UTC），始终有值。常规步骤由执行器在动作下发时打点（通过 bridge URI 的 `_rst_step_start_time` 透传）；bridge 按键、`session_end` 等派生条目在事件发出时以单一时钟采样补齐（同时充当 start 与 end），保证 `step_end_time >= step_start_time` 恒成立 |
| `step_end_time` | Option\<String\> | 当前步骤结束时间（ISO UTC），始终有值 —— 它是该步骤完成（事件已发出）的标记 |
| `extra` | Option\<JSON Object\> | Provider 透传的额外数据。Provider 在每次响应的 ActionNode.extra 中返回完整对象，RustPBX 透传存储并原样输出 |
| `sip_headers` | Option\<Map\<String, String\>\> | 呼叫的白名单 SIP 头 |
| `end_reason` | Option\<String\> | 仅两类条目有值：① `session_end` 条目——整个 IVR 会话的最终结束原因（`normal`、`transfer`、`transfer_to_queue`、`hangup`、`user_hangup`、`timeout`、`error` 等）；② 可恢复交接的终端步骤条目（bridge/queue 带 return_app、JumpIvr）——`transfer` / `transfer_to_queue` / `transfer_to_ivr` + `end_detail` 携带交接目标（该交接不产生 `session_end`，见上方 exactly-once 契约） |
| `end_detail` | Option\<String\> | 与 `end_reason` 配套的详情（如转接目标、错误信息） |
| `next_node_id` | Option\<String\> | 下一个节点的 `step_id`——流程继续时必带（事件在后继节点解析后发出）；终态步骤与 `session_end` 条目省略 |
| `next_step_id` | Option\<String\> | 下一个节点的 `step_id`——步骤模式下与 `next_node_id` 取值相同，两个名称均提供，消费方任选 |
| `end` | Option\<bool\> | **结束标识**：`true` 表示该步骤是流程最后一个可观察节点——终态动作（挂机/转接/跳转/退出）、`session_end` 条目、或被主叫挂断/取消/错误打断的在途步骤。可恢复交接（queue/bridge 带 return_app、JumpIvr 续流）不携带 `end`，流程由后继会话的 `resume` 触发接续 |

> **`trigger` 字段说明**：
>
> 描述触发当前步骤执行的原因，是一个对象：
>
> ```json
> { "type": "dtmf", "detail": { "digit": "2" } }
> ```
>
> | 子字段 | 类型 | 说明 |
> |--------|------|------|
> | `type` | String | 触发源类型：`session_start`、`session_end`、`resume`、`dtmf`、`dtmf_menu`、`dtmf_menu_timeout`、`audio_complete`、`action_execute`、`chained`、`api_response`、`phone_collected`、`recording_complete`、`input_voice`、`error`、`dtmf_menu_invalid`、`unknown`。其中 `resume` 表示流程从 bridge/queue/JumpIvr 挂起中恢复且无缓冲按键 |
> | `detail` | Option\<JSON Object\> | 触发详情对象，无详情时省略。常见取值：DTMF → `{"digit":"2"}`；API 响应 → `{"status":200}`；号码收集 → `{"number":"13800138000"}` |
>
> **时间字段说明**：
> - `step_start_time` — 当前步骤的开始时间（上一步结束或 session 开始）
> - `step_end_time` — 步骤结束时间，每条事件都有（完成标记）
>
> **耗时字段说明**：
> - `duration_ms` — 步骤执行耗时（毫秒），始终有值，包含 provider 往返和动作执行时间

---

### 6.6 队列 / ACD 事件

> **事件来源说明**：队列相关事件分两个家族，由不同子系统产生，可同时出现：
> - **`queue_*`（队列生命周期）**：由 Queue 应用（`src/call/app/queue.rs`，经 `gw.broadcast`）产生，**无论是否启用 CC addon 都会发**。覆盖入队、振铃、接通、放弃、超时、回退等通用生命周期。
> - **`skill_group_*`（技能组调度决策 + 全量分析信号）**：由 CC addon 的 ACD 适配器（`src/addons/cc/agent_registry_adapter.rs`）在队列向 ACD 询问坐席、ACD 产出调度结果时产生，**仅在启用 CC addon 且使用技能路由时发**。
>
> 一通走技能组的呼叫，典型事件序列（含无应答重试轮次）：
> ```
> queue_joined
> → skill_group_call_joined (reason=immediate|waited)   ← 全量入队信号（每轮排队一条）
> → skill_group_candidates_found → skill_group_agent_assigned (attempt=1)
> → queue_agent_offered → queue_agent_no_answer ↔ skill_group_agent_no_answer (attempt=1)
> → skill_group_call_joined (reason=immediate)          ← 重试轮重新入队
> → skill_group_candidates_found → skill_group_agent_assigned (attempt=2)
> → queue_agent_offered → queue_agent_connected ↔ skill_group_agent_connected (attempt=2)
> → queue_left{connected} ↔ skill_group_call_left{connected}
> ```
>
> **出队语义（Option-A 契约）**：`queue_left` 是**终态事件**——只在最终离开队列时发
> （connected / abandoned / timeout / fallback / overflow），分配和振铃阶段**不发**。
> "分配"信号以 `skill_group_agent_assigned`（含 `attempt` 轮次）为准。
>
> **下游数据分析迁移**：`skill_group_*` 家族已完整覆盖 `queue_*` 的分析口径，两族事件
> 由 e2e 契约（`RwiTimeline::assert_skill_group_parity`）保证永不漂移。映射关系：
>
> | queue_* | skill_group_* 替代 | 说明 |
> |---|---|---|
> | queue_joined | skill_group_call_joined | 入队全量计数（每轮排队一条，重试轮重发；立即分配也发；call_queued 只发"真正等待"的，会少计） |
> | queue_position_changed | skill_group_position_changed | 位置变化（前者已无生产者） |
> | queue_agent_offered | skill_group_agent_assigned + attempt | 分配轮次（振铃开始前的调度决定） |
> | queue_agent_no_answer / rejected | skill_group_agent_no_answer / rejected | 同 attempt 同 leg 配对 |
> | queue_agent_connected | skill_group_agent_connected | 含 attempt + wait_secs（SLA 口径） |
> | queue_left{connected} | skill_group_call_left{connected} | 含全技能组历史 + queue_depth |
> | queue_left{abandoned} | skill_group_call_abandoned | 含 waited_secs |
> | queue_left{timeout/fallback} | skill_group_service_unavailable | 含 fallback_action |

所有队列事件携带扁平化上下文。

> **session_id 关联（2026-08 起）**：所有呼叫域事件（`queue_*` / `skill_group_*` /
> `cc_*` / `call_*`）的 payload 通过 CallMetaStore enrichment 自动携带
> `session_id` 字段 —— 整通逻辑呼叫的根会话 ID（首 INVITE 的 Call-ID，跨转接/
> 派发/consult 不变）。`call_id` 是当前腿的标识，转接产生的新腿会变化。
> 详见 [session_id_correlation.md](./session_id_correlation.md)。

#### queue_joined

分发：call_owner / broadcast

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| *+ctx* | | 扁平化上下文 |

#### queue_position_changed

> **已无生产者（由 `skill_group_position_changed` 取代）**：历史上由 CC ACD 桥转发
> （该桥已移除）。排队位置分析请订阅 `skill_group_position_changed`。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| `position` | usize | 当前排队位置 |
| *+ctx* | | 扁平化上下文 |

#### queue_agent_offered / queue_agent_connected

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| `agent_id` | String | 坐席 ID |
| *+ctx* | | 扁平化上下文 |

#### queue_left

> **终态事件（Option-A 契约）**：只在呼叫**最终离开**队列时发（接通 / 放弃 / 超时 /
> 回退 / 溢出换组）。分配坐席和振铃阶段**不会**发 `queue_left`——振铃窗口内出现非
> `overflow` 原因的 `queue_left` 是契约违规（由 e2e `RwiTimeline` 契约锁定）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| `reason` | Option\<String\> | 离开原因，取值见下表 |
| `skill_groups` | Option\<Vec\<String\>\> | 该呼叫排过的**全部**技能组（主组在前，溢出阶段按加入顺序）；非技能组路由时省略该字段（向后兼容） |
| *+ctx* | | 扁平化上下文 |

**`reason` 取值（与代码逐一对应，2026-12-29 修订）**

| `reason` | 含义 | 是否主叫放弃 | 对应的技能组事件 | 钉住它的测试 |
|---|---|---|---|---|
| `connected` | 坐席接通，呼叫离开队列 | 否 | `skill_group_call_left{connected}` | `an_answered_queue_call_reports_no_abandonment`（cc e2e） |
| `abandoned` | 主叫挂断且未接通（含已记录挂断原因的竞态；含无坐席/忙/超时后执行回退前的不可用判定） | **是**（放弃计数 +1） | `skill_group_call_abandoned` | `caller_hangup_before_first_poll_emits_paired_abandoned_terminal`、`caller_hangup_right_after_the_queue_answers_closes_the_entry_exactly_once`（cc e2e）、`test_fallback_transfer_records_the_abandonment_exactly_once` |
| `overflow` | 顺序溢出换组：离开当前阶段并排入下一组，**不是**终态 | 否 | `skill_group_call_queued`（新组） | `test_sequential_overflow_switches_stage` |
| `error` | 队列应用带错退出且**没有**主叫挂断记录（会话命令通道满/关闭、系统故障）；仅配对入队，入口保持未结 | 否 | 无 | `command_channel_full_without_caller_hangup_cleans_up_without_abandoning`、`session_death_without_caller_hangup_cleans_up_without_abandoning` |
| `cancelled` | 系统取消且没有主叫挂断记录（节点关机、会话丢弃、服务端为改派停止应用） | 否 | 无 | `system_cancel_without_caller_hangup_pairs_the_join_without_abandoning` |

> **恰一次合同**：一次入队（一条 `queue_joined`）的每个**终态** `queue_left` 恰好产生一次——队列应用
> 自身的退出与会话侧的补齐（主叫稍后才挂断时）共用一个原子入口标记，任一顺序都不会重复
> （`the_apps_own_exit_does_not_emit_after_the_session_completed_the_entry`、
> `on_exit_twice_emits_the_abandoned_terminal_once`）。因此**同一 `call_id` 可能出现两条
> `queue_left`**：先是 `error`（应用带错退出、配对入队），主叫随后挂断再补一条 `abandoned`
> （`caller_hangup_after_a_bare_error_exit_completes_the_abandoned_pair_once`）。消费方应按
> `reason` 区分或对终态做幂等，并把 `error` / `cancelled` 视为合法取值。
>
> **业务时间**：`abandoned` 的 `queue_left` 与 `skill_group_call_abandoned` 的时间戳是**主叫挂断时刻**
> （会话记录、随退出原因一路传到事件），不再是发射时刻——无论到达顺序都不晚于根 `call_hangup`
> （`abandoned_terminals_carry_the_recorded_hangup_time_not_the_emission_time`；cc e2e 逐轮断言）。

#### queue_overflow_joined

> 溢出/升级到新技能组时补发的"溢出队列排队"事件。累积（cumulative）/替换（replace）模式下呼叫同时停留在主组与新组；顺序（sequential）模式下表示前一个阶段已以 `queue_left{reason:"overflow"}` 离开、重新排入本组。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 原始队列 ID（与 `queue_joined` 同源） |
| `skill_group` | String | 新排入的溢出技能组 ID |
| *+ctx* | | 扁平化上下文 |

#### queue_wait_timeout

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| *+ctx* | | 扁平化上下文 |

> 等待超时后的留言转接不产生独立事件——它以 `queue_fallback_executed`（`action = "voicemail"`）表达。文档早先列出的 `queue_voicemail_redirected` 事件不存在。

#### queue_candidates_found

分发：broadcast

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| `candidates` | Vec\<String\> | 候选坐席列表 |
| *+ctx* | | 扁平化上下文 |

#### queue_agent_offered

分发：broadcast

> 原 ACD 桥以 `queue_agent_ringing` 发射的重名事件已并入 —— 无论驱动方（内置 queue 应用或 ACD 引擎），坐席振铃一律以 `queue_agent_offered` 上报。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| `agent_id` | String | 坐席 ID |
| `leg_id` | Option\<String\> | 指向该坐席的会话腿 ID —— 用于与腿级 `call_ringing` / `call_hangup`（`leg_role: "agent"`）串联；内置 queue 应用路径携带，ACD 桥路径暂缺省 |
| *+ctx* | | 扁平化上下文 |

#### queue_agent_no_answer / queue_agent_rejected

分发：broadcast

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| `agent_id` | String | 坐席 ID |
| `attempt` | u32 | 尝试次数 |
| `leg_id` | Option\<String\> | 失败的会话腿 ID（同上，均由内置 queue 应用携带；ACD 桥路径暂缺省） |
| *+ctx* | | 扁平化上下文 |

#### queue_fallback_executed

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `queue_id` | String | 队列 ID |
| `action` | String | 执行的回退动作 |
| `reason` | String | 原因 |
| *+ctx* | | 扁平化上下文 |

#### queue_alert

分发：broadcast（无 call_id）

| 字段 | 类型 | 说明 |
|------|------|------|
| `queue_id` | String | 队列 ID |
| `alert_type` | String | 告警类型 |
| `message` | String | 告警消息 |

#### skill_group_candidates_found

分发：broadcast

ACD 调度器为技能组找到候选坐席时触发。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | Option\<String\> | 技能组 ID（显式 `skill-group:{id}` 路径为 `Some`；自主技能路由为 `None`） |
| `candidates` | Vec\<String\> | 候选坐席 ID 列表 |

#### skill_group_agent_assigned

分发：broadcast

ACD 调度器决定将某坐席分配给该呼叫时触发（ACD `Assign` 决策或策略选中的首位坐席）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | Option\<String\> | 技能组 ID |
| `agent_id` | String | 被分配的坐席 ID |
| `dispatch_reason` | String | 派发原因：`regular` \| `forced_available`（强制就绪溢出） \| `overflow` |
| `attempt` | u32 | **分配轮次**（1 起）：无应答重试 / 溢出换组后的再分配递增，消费端由此直接判断"第几次分配"，无需数 offered 次数 |

#### skill_group_call_joined

分发：broadcast

**全量入队信号**：呼叫进入技能组队列即发，**每轮排队恰好一次**——首次入队与
无应答重试后的每轮重新排队都各发一条（振铃终态 no-answer / rejected 结束当前轮，
下一轮首个有结果的调度活动再次触发）；同轮内的重复触发（溢出的 NoAgent +
AgentAssigned 对）仍只发一条；立即分配的呼叫也发。
排队量/深度分析必须以此事件计数（`skill_group_call_queued` 只发"真正等待"的呼叫，
立即接通场景会少计）。在其触发事件（本轮首次有结果的调度活动）**之前**发出。
等待保留的轮询属于同一次排队停留，不会重发。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | String | 技能组 ID |
| `position` | Option\<u32\> | 入队时排队位置（真正等待过才有；立即分配省略） |
| `ewt_secs` | Option\<u32\> | 入队时预估等待秒数（同上） |
| `queue_depth` | u32 | 入队时刻该组等待数（本节点视角；集群权威值在共享队列 DB） |
| `reason` | String | `immediate`（同轮即分配） \| `waited`（进入等待保留） |

#### skill_group_position_changed

分发：broadcast

等待保留轮询发现**排队位置实际变化**时发（位置未变的轮询不发，避免事件刷屏）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | String | 技能组 ID |
| `position` | u32 | 新的 1 起排队位置 |
| `queue_depth` | u32 | 当前该组等待数（本节点视角） |

#### skill_group_agent_no_answer / skill_group_agent_rejected

分发：broadcast

分配的坐席腿振铃超时未接（no_answer）或 486 拒接（rejected）。与
`queue_agent_no_answer` / `queue_agent_rejected` **同轮配对**：同 `attempt`、同 `leg_id`。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | String | 技能组 ID |
| `agent_id` | String | 未接 / 拒接的坐席 ID |
| `attempt` | u32 | 对应的分配轮次（与 `skill_group_agent_assigned.attempt` 对齐） |
| `leg_id` | Option\<String\> | 坐席腿 ID（与 queue 侧事件同 leg） |
| `leg_role` | Option\<String\> | `agent` |

> 注意：486 可先于 180 到达——**拒接轮次可能没有** `queue_agent_offered`（电话未响即挂），
> 但 `skill_group_agent_assigned` 已先行（分配先于拨号）。

#### skill_group_agent_connected

分发：broadcast

分配的坐席**接听**——该振铃轮次的成功终态。与 `queue_agent_connected` 配对。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | String | 技能组 ID |
| `agent_id` | String | 接听的坐席 ID |
| `attempt` | u32 | 接通所在的分配轮次（SLA 口径：第几轮接通） |
| `wait_secs` | u64 | 入队到接通的秒数 |
| `leg_id` | Option\<String\> | 坐席腿 ID |
| `leg_role` | Option\<String\> | `agent` |

#### skill_group_call_left

分发：broadcast

**接通路径终态**：接通的呼叫离开队列。与 `queue_left{reason:"connected"}` 配对，
携带完整技能组历史。放弃/超时/回退路径保留各自事件（`skill_group_call_abandoned` /
`skill_group_service_unavailable`）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | String | 技能组 ID |
| `reason` | String | `connected`（当前唯一取值，字段保留扩展） |
| `wait_secs` | u64 | 入队到接通的秒数 |
| `queue_depth` | u32 | 离开时刻该组等待数（本节点视角） |
| `skill_groups` | Option\<Vec\<String\>\> | 排过的全部技能组（主组+溢出阶段，按加入顺序） |

#### skill_group_no_agent

分发：broadcast

ACD 调度器无法为技能组提供坐席时触发。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | Option\<String\> | 技能组 ID |
| `reason` | String | 原因（`no_candidates` 无匹配坐席 / `acd_blocked` 被 ACD 策略拦截 / `no_strategy_match` 策略未选中） |

---

### 6.7 坐席状态事件

#### agent_state_changed

分发：broadcast

坐席状态机转换。

| 字段 | 类型 | 说明 |
|------|------|------|
| `agent_id` | String | 坐席 ID |
| `from_status` | String | 原状态 |
| `to_status` | String | 新状态 |
| `call_id` | Option\<String\> | 关联呼叫 ID |
| `agent_name` | Option\<String\> | 坐席名称 |
| `agent_extension` | Option\<String\> | 坐席分机号 |
| `caller` | Option\<String\> | 主叫 / 分机号 |
| `team_id` | Option\<String\> | 团队 ID |
| `duration_secs` | Option\<u32\> | 上一状态持续时长 |
| `reason_code` | Option\<String\> | 原因码（如 `CALL`、`BREAK`、`TRAINING`） |

**坐席状态枚举**：

| 状态 | 说明 | 可转到 |
|------|------|--------|
| `offline` | 离线 | `idle`、`away`、`dnd` |
| `idle` | 空闲（可接听） | `ringing`、`away`、`dnd`、`offline` |
| `away` | 离开（小休） | `idle`、`dnd`、`offline` |
| `dnd` | 勿扰 | `idle`、`away`、`offline` |
| `ringing` | 振铃中（含 call_id） | `busy`（接听）、`idle`（未接） |
| `busy` | 通话中（含 call_id） | `wrapup` |
| `wrapup` | 话后处理 | `idle`、`away`、`dnd` |
| `custom:<name>` | 自定义状态 | `idle`、`away`、`dnd`、`offline` |

```json
{
  "rwi": "1.0",
  "agent_state_changed": {
    "agent_id": "agent-001",
    "from_status": "idle",
    "to_status": "busy",
    "call_id": "call-abc",
    "agent_name": "Alice",
    "agent_extension": "8001",
    "caller": "8001",
    "team_id": "sales",
    "duration_secs": 300,
    "reason_code": "CALL"
  }
}
```

#### agent_registered / agent_unregistered

分发：broadcast

坐席签入 / 签出时触发（注册表写入或 SIP 注册桥接）。

**agent_registered**：

| 字段 | 类型 | 说明 |
|------|------|------|
| `agent_id` | String | 坐席 ID |
| `agent_name` | Option\<String\> | 坐席名称 |
| `agent_extension` | Option\<String\> | 绑定分机号 |
| `team_id` | Option\<String\> | 团队 ID |

**agent_unregistered**：

| 字段 | 类型 | 说明 |
|------|------|------|
| `agent_id` | String | 坐席 ID |
| `agent_name` | Option\<String\> | 坐席名称 |
| `reason_code` | Option\<String\> | 注销原因码 |

#### presence_state_changed

分发：broadcast

SIP PUBLISH  presence 状态变化（每个本地 PUBLISH 触发）。

| 字段 | 类型 | 说明 |
|------|------|------|
| `identity` | String | presence 身份（分机/AOR） |
| `from_status` | String | 原状态 |
| `to_status` | String | 新状态 |
| `note` | Option\<String\> | 附加说明 |
| `agent_id` | Option\<String\> | 关联坐席 ID（可解析时） |

---

#### 原 cc_ringing / cc_answered / cc_hangup / cc_held / cc_unheld（已并入 call_* 事件）

> **已移除**：这些独立的 CC 坐席呼叫事件已并入统一的 `call_*` 生命周期事件——
> 当呼叫实际涉及已注册 CC 坐席时，`call_ringing` / `call_answered` /
> `call_hangup` / `call_held` / `call_unheld` 经扁平化上下文携带
> `agent_id`（规范坐席 ID，endpoint → primary_endpoint → agent_id 解析）、
> `agent_name` 与 `queue_id`。见 §6.1 呼叫生命周期与 §4 扁平化上下文。
> 未涉及坐席的呼叫不携带坐席相关字段。

#### skill_group_call_queued / skill_group_call_abandoned / skill_group_service_unavailable

分发：broadcast

技能组排队事件（ACD 调度上下文，与通用 `queue_*` 家族区分）。

**skill_group_call_queued** — 呼叫进入技能组排队（无立即可用坐席）：

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | String | 技能组 ID |
| `position` | usize | 排队位置 |
| `ewt_secs` | u32 | 预计等待时长（秒） |
| `reason` | String | `no_agent_available` \| `all_busy` \| `skill_mismatch` \| `capacity_full` |

**skill_group_call_abandoned** — 呼叫者在分配坐席前放弃等待（统计 `calls_abandoned`）：

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | String | 技能组 ID |
| `waited_secs` | u64 | 已等待时长（秒） |
| `position` | usize | 放弃时位置 |
| `skill_groups` | Option\<Vec\<String\>\> | 排过的全部技能组（主组+溢出阶段，按加入顺序）；非技能组路由时省略 |

**skill_group_service_unavailable** — 排队呼叫最终无法服务（触发 no-answer 动作链）：

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `skill_group_id` | String | 技能组 ID |
| `reason` | String | `exhausted_retries` \| `no_matching_skill` \| `overflow_chain_end` \| `schedule_off_hours` \| `timeout` |
| `attempts` | u32 | 派发尝试次数 |
| `waited_secs` | u64 | 已等待时长（秒） |
| `fallback_action` | String | `voicemail` \| `hangup` \| `callback` \| `back_to_ivr` |

> 注意：不存在 `waiting_count` 字段；文档早先版本的该描述有误。


### 6.8 会议事件

#### conference_created / conference_destroyed

分发：broadcast

| 字段 | 类型 | 说明 |
|------|------|------|
| `conf_id` | String | 会议房间 ID |

#### conference_joined / conference_left

分发：call_owner

会议应用（`conference:` 目标）拨入 / 离开会议房间时触发。与
`conference_member_*` 家族不同：后者由会议控制命令（静音、踢出等）产生。

| 字段 | 类型 | 说明 |
|------|------|------|
| `conf_id` | String | 会议 ID |
| `call_id` | String | 成员呼叫 ID |
| `leg_id` | String | 成员 leg |
| `leg_role` | Option\<String\> | 成员腿语义（房间拨入为 `caller`、桥接参与者为 `agent` / `consult`；无法判定时省略） |

> `conference_left` 目前仅有类型定义、**无发射点**（预留）；`conference_joined` 在成员加入会议时实际发射。

#### conference_member_joined / conference_member_left / conference_member_muted / conference_member_unmuted

分发：broadcast

| 字段 | 类型 | 说明 |
|------|------|------|
| `conf_id` | String | 会议 ID |
| `call_id` | String | 成员呼叫 ID |
| *+ctx* | | 扁平化上下文 |

#### conference_ended_by_host

分发：broadcast

| 字段 | 类型 | 说明 |
|------|------|------|
| `conf_id` | String | 会议 ID |
| `host_call_id` | String | 主持人呼叫 ID |
| `removed_call_ids` | Vec\<String\> | 被移除的成员 |
| *+ctx* | | 扁平化上下文 |

> 不存在 `conference_auto_ended` 事件（文档早先版本有误）；会议随主持人结束由本事件表达。

#### conference_error

| 字段 | 类型 | 说明 |
|------|------|------|
| `conf_id` | String | 会议 ID |
| `error` | String | 错误信息 |

> 咨询转接的拨打/接通不产生 `conference_consult_dialing` / `conference_consult_connected` 事件（文档早先版本有误）；实际事件为 §6.2 的 `consult_switched`。

#### conference_merge_requested / conference_merged / conference_merge_failed

分发：broadcast

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫 ID（`merge_requested` 含 `consultation_call_id`） |
| `conf_id` | String | 会议 ID（`merged`/`merge_failed`） |
| `consultation_call_id` | String | `merge_requested` 专用：咨询呼叫 ID |
| `reason` | String | `merge_failed` 专用：失败原因 |
| *+ctx* | | 扁平化上下文 |

#### conference_seat_replace_started / ...succeeded / ...failed

分发：broadcast

| 字段 | 类型 | 说明 |
|------|------|------|
| `conf_id` | String | 会议 ID |
| `old_call_id` | String | 原成员呼叫 ID |
| `new_call_id` | String | 新成员呼叫 ID |
| `reason` | String | `failed` 专用：失败原因 |

**座位替换事件序列（成功路径）**：
1. `conference_seat_replace_started`
2. `conference_member_left`（旧成员离开）
3. `conference_member_joined`（新成员加入）
4. `conference_seat_replace_succeeded`

> 不存在 `conference_seat_replace_rollback_failed` 事件（文档早先版本有误）；家族仅 started/succeeded/failed 三个。

---

### 6.9 管理监控事件

#### supervisor_listen_started / supervisor_whisper_started / supervisor_barge_started / supervisor_takeover_started

| 字段 | 类型 | 说明 |
|------|------|------|
| `supervisor_call_id` | String | 管理员呼叫 ID |
| `target_call_id` | String | 被监控呼叫 ID |

#### supervisor_mode_stopped

| 字段 | 类型 | 说明 |
|------|------|------|
| `supervisor_call_id` | String | 管理员呼叫 ID |
| `target_call_id` | String | 被监控呼叫 ID |

---

### 6.10 SIP 信令事件

#### sip_message_received / sip_notify_received

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `content_type` | String | 内容类型 |
| `body` | String | 消息内容 |
| `event` | String | `sip_notify_received` 专用：SIP Event 头 |
| *+ctx* | | 扁平化上下文 |

---

### 6.11 会话系统事件

> 不存在 `call_ownership_changed` 事件（文档早先版本有误）；呼叫所有权/接管通过 supervisor 命令与其 `supervisor_*_started` 事件表达。

### 6.12 实时语音 AI（realtime）事件

#### realtime_event

分发：broadcast

> 通话中插入 realtime（AI 语音）WebSocket 桥时的透传事件流——核心只做传输，工具执行与业务逻辑由订阅方处理。桥的启动见 `call.app_start`（`app_name = "realtime"`）；`hangup_on_disconnect` 默认为 true，端点断开会挂断通话。

| 字段 | 类型 | 说明 |
|------|------|------|
| `call_id` | String | 呼叫标识 |
| `kind` | String | 事件种类，见下表 |
| `data` | object | 按 kind 变化的负载 |
| *+ctx* | | 扁平化上下文 |

| `kind` | `data` 负载 | 说明 |
|--------|-------------|------|
| `connected` | `{protocol, sample_rate}` | WS 连接建立、握手完成 |
| `session_ready` | `{}` | 端点会话就绪（OpenAI `session.created`） |
| `transcript_delta` | `{text}` | AI 语音转写增量（`response.audio_transcript.delta`） |
| `transcript_final` | `{text}` | 来话人语音转写终稿（`input_audio_transcription.completed`） |
| `function_call` | `{name, arguments, call_id}` | 模型请求工具调用——**透传**，执行与否由业务方决定 |
| `speech_started` / `speech_stopped` | `{}` | 服务端 VAD 检测到来话人说话开始/结束 |
| `barge_in` | `{reason:"speech_started"}` | 打断：播放静音 + 已发送 `response.cancel`，缓冲音频全部丢弃 |
| `error` | `{message}` | 端点报错 |
| `disconnected` | `{reason}` | WS 断开（`WsClosed`/`WsError`/`Cancelled`） |

#### session.resume / call.resume（命令结果，非事件）

| 字段 | 类型 | 说明 |
|------|------|------|
| `replayed_count` | u64 | 回放的缓存事件条数 |
| `events` | array | 回放条目（`timestamp` / `call_id` / `event`） |

---

## 7. 事件类型速查表

| 事件类型 | 分发 | call_id | 上下文 |
|----------|------|---------|--------|
| `call_created` | 入呼 INVITE 按 context fan-out；外呼 originate 发给 owner | ✅ | 自有字段；入呼 context 为 `default`，通过 `session.attach_call` 获取所有权 |
| `call_ringing` | owner | ✅ | +ctx +`early_media`（每条 provisional 一条事件；涉及坐席时 +ctx 含 agent_id） |
| `call_answered` | owner | ✅ | +ctx（涉及坐席时含 agent_id） |
| `call_held` | owner | ✅ | +ctx（涉及坐席时含 agent_id） |
| `call_unheld` | owner | ✅ | +ctx（涉及坐席时含 agent_id） |
| `call_bridged` | owner | leg_a | — |
| `call_unbridged` | owner | ✅ | +ctx |
| `call_transferred` | owner | ✅ | +ctx |
| `call_transfer_accepted` | owner | ✅ | +ctx |
| `call_transfer_failed` | owner | ✅ | +ctx |
| `call_hangup` | owner | ✅ | +ctx（涉及坐席时含 agent_id/queue_id；+`duration_secs`） |
| `call_no_answer` | owner | ✅ | +ctx |
| `call_busy` | owner | ✅ | +ctx |
| `call_error` | owner；早期失败 broadcast | ✅ | 统一子系统错误（stage/app/code/severity/detail），同步写入 CDR trace |
| `media_hold_started` | owner | ✅ | +ctx |
| `media_hold_stopped` | owner | ✅ | +ctx |
| `media_ringback_passthrough_started` | owner | ✅ | — |
| `media_play_started` | owner | ✅ | +ctx |
| `media_play_finished` | owner | ✅ | +ctx |
| `record_started` | owner | ✅ | +ctx |
| `record_paused` | owner | ✅ | +ctx |
| `record_resumed` | owner | ✅ | +ctx |
| `record_stopped` | owner | ✅ | 自有字段+enrich |
| `recording_metadata_available` | owner | ✅ | 自有字段+enrich（分段录音每段一条 + 每呼叫一条聚合，聚合条 extra 含 `recording_segments` JSON 字符串） |
| `transcript_started` | owner | ✅ | 自有字段 |
| `transcript_segment` | owner | ✅ | 自有字段+enrich |
| `transcript_final` | owner | ✅ | 自有字段（每句终稿，webhook 过滤用） |
| `transcript_error` | owner | ✅ | 自有字段+enrich |
| `transcript_ended` | owner | ✅ | 自有字段 |
| `dtmf` | owner | ✅ | +ctx |
| `dtmf_collected` | owner | ✅ | +ctx |
| `dtmf_collection_timeout` | owner | ✅ | +ctx |
| `ivr_node_entered` | fan_out | ✅ | +ctx |
| `ivr_node_exited` | fan_out | ✅ | +ctx |
| `ivr_flow_completed` | fan_out | ✅ | +ctx |
| `ivr_step_trace` | fan_out | ✅ | — |
| `queue_joined` | owner/broadcast | ✅ | +ctx |
| `queue_position_changed` | —（已由 skill_group_position_changed 取代） | ✅ | +ctx |
| `queue_agent_offered` | broadcast | ✅ | +ctx |
| `queue_agent_connected` | broadcast | ✅ | +ctx |
| `queue_left` | broadcast | ✅ | +ctx |
| `queue_wait_timeout` | broadcast | ✅ | +ctx |
| `realtime_event` | broadcast | ✅ | +ctx（kind/data 透传，见 6.12） |
| `queue_candidates_found` | broadcast | ✅ | +ctx |
| `queue_agent_offered` | broadcast | ✅ | +ctx |
| `queue_agent_no_answer` | broadcast | ✅ | +ctx |
| `queue_agent_rejected` | broadcast | ✅ | +ctx |
| `queue_fallback_executed` | broadcast | ✅ | +ctx（留言转接以 `action = "voicemail"` 表达，无独立事件） |
| `queue_alert` | broadcast | — | — |
| `skill_group_candidates_found` | broadcast | ✅ | — |
| `skill_group_agent_assigned` | broadcast | ✅ | — |
| `skill_group_no_agent` | broadcast | ✅ | — |
| `skill_group_call_joined` | broadcast | ✅ | — |
| `skill_group_position_changed` | broadcast | ✅ | — |
| `skill_group_agent_no_answer` | broadcast | ✅ | — |
| `skill_group_agent_rejected` | broadcast | ✅ | — |
| `skill_group_agent_connected` | broadcast | ✅ | — |
| `skill_group_call_left` | broadcast | ✅ | — |
| `skill_group_call_queued` | broadcast | ✅ | — |
| `skill_group_call_abandoned` | broadcast | ✅ | — |
| `skill_group_service_unavailable` | broadcast | ✅ | — |
| `agent_state_changed` | broadcast | 可选 | — |
| `agent_registered` | broadcast | — | — |
| `agent_unregistered` | broadcast | — | — |
| `presence_state_changed` | broadcast | — | — |
| `consult_switched` | broadcast | ✅ | +ctx |
| `conference_auth_result` | broadcast | ✅ | +ctx |
| `conference_created` | broadcast | — | — |
| `conference_joined` | owner | ✅ | +ctx |
| `conference_left` | —（已定义未发射） | ✅ | +ctx |
| `conference_member_joined` | broadcast | ✅ | +ctx |
| `conference_member_left` | broadcast | ✅ | +ctx |
| `conference_member_muted` | broadcast | ✅ | +ctx |
| `conference_member_unmuted` | broadcast | ✅ | +ctx |
| `conference_destroyed` | broadcast | — | — |
| `conference_ended_by_host` | broadcast | — | +ctx |
| `conference_error` | broadcast | — | — |
| `conference_merge_requested` | broadcast | ✅ | +ctx |
| `conference_merged` | broadcast | ✅ | +ctx |
| `conference_merge_failed` | broadcast | ✅ | +ctx |
| `conference_seat_replace_started` | broadcast | ✅ | — |
| `conference_seat_replace_succeeded` | broadcast | ✅ | — |
| `conference_seat_replace_failed` | broadcast | ✅ | — |
| `supervisor_listen_started` | owner | — | — |
| `supervisor_whisper_started` | owner | — | — |
| `supervisor_barge_started` | owner | — | — |
| `supervisor_takeover_started` | owner | — | — |
| `supervisor_mode_stopped` | owner | — | — |
| `sip_message_received` | owner | ✅ | +ctx |
| `sip_notify_received` | owner | ✅ | +ctx |

---

## 8. 开发者示例

### Python Webhook 接收

```python
from http.server import HTTPServer, BaseHTTPRequestHandler
import json

class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = json.loads(self.rfile.read(length))

        event_type = body["event_type"]
        call_id = body["call_id"]

        print(f"[{event_type}] call_id={call_id}")

        if event_type == "recording_metadata_available":
            meta = body["event"]  # 与 WS 事件相同的扁平负载
            print(f"  download: {meta['download_url']}")
            print(f"  file_size: {meta['file_size']}")

        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"status":"ok"}')

HTTPServer(("0.0.0.0", 8080), Handler).serve_forever()
```

### Python WebSocket 实时监听

```python
import asyncio, json
from websockets import connect

async def main():
    async with connect(
        "ws://pbx.example.com/rwi/v1",
        additional_headers={"Authorization": "Bearer your-token"},
        subprotocols=["rwi-v1"],
    ) as ws:
        await ws.send(json.dumps({
            "rwi": "1.0",
            "action_id": "sub-001",
            "action": "session.subscribe",
            "params": {"contexts": ["*"]}
        }))

        async for msg in ws:
            payload = json.loads(msg)
            for key, data in payload.items():
                if key == "rwi":
                    continue
                print(f"[{key}] {json.dumps(data, ensure_ascii=False)}")

asyncio.run(main())
```

---

## 9. 辅助结构体

以下结构体供嵌套引用，不独立作为事件发出。

### IvrNodeInfo

| 字段 | 类型 | 说明 |
|------|------|------|
| `node_id` | String | 节点 ID |
| `node_name` | String | 节点名称 |
| `node_type` | String | 节点类型 |
| `routing_target` | Option\<String\> | 路由目标 |
| `previous_node_id` | Option\<String\> | 上一节点 ID |
| `next_node_id` | Option\<String\> | 下一节点 ID |
| `duration_ms` | Option\<u32\> | 停留时长 |
| `result_value` | Option\<String\> | 按键/结果 |

### IvrFlowContext

| 字段 | 类型 | 说明 |
|------|------|------|
| `app_id` | String | IVR 应用 ID |
| `routing_path` | Vec\<String\> | 路由路径 |
| `service_type` | Option\<String\> | 业务类型 |
| `customer_type` | Option\<String\> | 客户类型 |

---

**文档版本**：v1.0  
**最后更新**：2026-06-23  
**代码来源**：`src/rwi/event.rs`
