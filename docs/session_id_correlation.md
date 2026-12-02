# session_id 关联模型(call session correlation)

## 概述

rustpbx 使用两级 ID 模型关联一通逻辑呼叫的所有通话腿(legs):

| ID | 定义 | 生命周期 |
|---|---|---|
| `call_id` | 每个 SIP 通话(leg/session)的唯一标识 | 每次新 INVITE(含转接产生)各不相同 |
| `session_id` | 整通逻辑呼叫的根会话 ID | 首 INVITE 的 Call-ID;跨所有子通话腿不变 |

子通话腿包括:IVR/queue 派发的 agent 腿、REFER 盲转/attended 转接产生的新通话、
consult 咨询腿、外转外部网络后回落的通话。

此模型与业界一致(FreeSWITCH `call_uuid`、Asterisk `linkedid`、IMS `ICID`)。

## 定义与产生规则

- **入呼**:`session_id` 解析顺序(见 `src/call/session_id.rs` 与
  `resolve_inbound_session_id`):
  1. 集群 child 腿继承(cluster peer 声明的 UUI `leg=` intent + 根 id)——
     内部信任缝,外部无法伪造;
  2. **自定义关联头(仅 trunk 来源,最优先的显式通道)**:trunk 级
     `session_id_header` > 全局 `[proxy] session_id_default_header`——
     任意安全字符串(非空、≤120 字符、仅限 `A-Za-z0-9._@-`),原样采纳
     不做归一化;**压过标准 `Session-ID` 头与 Call-ID 复用**;不安全值
     warn 后跳过走下一通道;
  3. INVITE 的 `Session-ID` 头(RFC 7989)local 部分 + CC UUI 数据
     (根挂回通道);
  4. id 形态的 SIP Call-ID(32 hex / 配置长度;横线 UUID 归一化)—— 受
     `[proxy] session_id_inherit_callid`(默认 true)控制;
  5. 以上都不满足 → 随机生成(长度 `[proxy] session_id_length`,默认 32)。
  纯内部 P2P 呼叫(session 层未启用)不走上述机器,保持原始 Call-ID。
- **外呼(originate)**:`session_id` = 生成的根 Call-ID(外呼即根);`call.originate`
  / `POST /ami/v1/outbound/dial` 可传显式 `session_id` 覆盖(任意安全字符串,
  非法值直接报错而非静默生成),未传时按 Call-ID 派生
- **显式 `session_id` / 自定义关联头的值**:任意安全字符串即可,无
  hex/UUID 形态要求 —— 非空、≤120 字符、仅限 `A-Za-z0-9._@-`(该字符集在
  Call-ID、录音文件名、DB 列三处都安全);按原样采纳不做归一化。非 hex 形态
  只走内部关联通道(事件 / CDR / CallMeta)与自定义头,**跳过** `Session-ID`
  头 / UUI wire 通道(`build_wire_header` 拒绝非 id 形态值;UUI 声明
  `encoding=hex`,不对非 hex 值撒谎)。
- **出站关联头 stamping(自定义头闭环)**:发往配置了 `session_id_header` 的
  trunk 的 INVITE(routing 路由腿、显式 trunk originate、动态腿/leg_add、
  客户盲转/咨询、入站 REFER 独立执行分支)自动以当前逻辑呼叫的**根 session id**
  stamp 该头 —— trunk 送进来的原始值在出站原样返回;没有路由上下文时按目标
  `host:port` 匹配 trunk 的 `dest` 兜底(仅匹配已配置 trunk 的目标)。内部腿
  (agent 腿 / 注册分机)不 stamp;同名头已存在时以根 session id 覆盖并 warn
  (`header_passthrough` / 路由 rewrite / CTI 显式头不得保留旧值或产生重复);
  `session_id_header` 必须是 `X-*` 自定义头。DB/控制台管理的 trunk 可通过
  `metadata.sbc.session_id_header` 配置(与 `[proxy.trunks.<name>]` 等价)。
- **子通话**:创建时从父通话的 CallMeta 继承 `session_id`(服务端内部继承为权威,
  不依赖信令头)
- **`session_id == call_id`** 表示该通话是根

### 自定义关联头的信任边界(trunk-only)

自定义关联头是 **trunk-only** 通道:仅在 INVITE 来自配置的运营商 trunk / 上游
PBX(ACL 层按来源 IP 解析出 `TrunkContext`)时才读取,trunk 级
`session_id_header` 优先于全局 `session_id_default_header`。注册客户端、匿名
对端种植该头**不生效**(回落 Call-ID 派生)——避免终端伪造头把呼叫合并进已知
session id。该通道**优先于**标准 `Session-ID` 头(trunk 声明了自己的关联头,
就以它为准);标准 `Session-ID` 头本身保持原有全信任语义(现有对端关联不破坏)。
值不安全(空/超长/越界字符集)不生效(warn + 回落),不会导致呼叫失败。

**中继回流与旧桥重叠**(`session_id_live_reentry_adopt`,默认 true):首次入站仍可
使用关联值作为通话 ID。当本地或共享注册表已有该值的归属时,回流腿使用独立的
`call_id`,并通过原 `session_id` 关联:通话控制、录音归属和 CDR 更新使用各腿的
`call_id`(时间上不重叠的回流各得一物理 CDR 行,根行仍以根 id 可达)。首次归属通过
现有注册表主键原子登记。跨节点派发沿用既有 SIP 字段传递派发的控制 ID(CC UUI
数据段),逻辑根作为 CC UUI 上的 `reentry-root=` 参数(RFC 7433)并仅在 From 头带
`rustpbx-reentry-v1` 生成标记时被信任;支持回流扩展的接收节点另存逻辑根并为其本地
通话腿建立独立归属。多跳转接链(G↔R 回环)每次回流必然命中:对端先拨新腿、后挂
旧桥,重叠是结构性的。设为 `false` 时,回流腿仍使用独立 `call_id`,同时按独立通话
处理(warn 记录);顺序复用(旧呼叫已结束)不受影响。

### 集群部署语义(非 hex 自定义值)

集群 child 腿继承链(queue 重拨 / consult / transfer 到 agent-home 节点)在
**peer 信任缝内**接受非 hex 自定义根值:派发节点无法把非 hex 值 stamp 到
标准 `Session-ID` 头(`build_wire_header` 拒绝),**CC UUI 数据是唯一载体**
——agent-home 节点从 UUI(`leg=` intent + 根值)采纳,构造器根挂回同样接受
peer 声明的非 hex 根。非 peer 来源的 UUI 仍只认 hex(不放宽),伪造面不变。
转接 / REFER / consult 全程经 CallMeta 权威继承,单节点与集群的
session id 关联链路一致。

## agent 腿的 SIP Call-ID(queue 派发 / consult)

带 `LegPurpose::Agent` / `LegPurpose::Consult` 的动态腿(queue 派发 agent、
咨询转 C 腿)的外呼 INVITE **直接以根 `session_id` 作为 SIP Call-ID**:

| 腿 | SIP Call-ID |
|---|---|
| 本 session 第 1 条 agent-facing 腿 | `session_id` 本身 |
| 第 n 条(换 agent 重拨 / consult) | `{session_id}-r{n}` |

- 话机 / CTI 看到的 agent 腿 Call-ID == RWI 事件 `call_id` == `session_id`,
  一个 id 关联整通呼叫;cc-phone 合同 §3.3 的 CTI `{call_id}` 即此值
- `-r{n}` 序号保证重拨不复用可能已被话机拒接的 Call-ID(Linphone 会拒绝
  复用 declined Call-ID),同时兜底并行拨号场景的唯一性
- 坐席主动外呼(agent UA 直接 INVITE):caller 腿的 wire Call-ID 由客户端生成,
  服务端不可控;客户端 Call-ID 为 UUID 形态或携带 `Session-ID` 头时天然对齐
  (`resolve_incoming` 解析规则),RWI 事件侧始终以 `session_id` 关联
- 未声明 purpose 的动态腿(外部 leg_add 等)使用纯 UUID Call-ID(无前缀);
  dialplan 直拨 B 腿与 REFER 转接 INVITE 的 Call-ID 生成不变
- RWI 腿级事件(`call_ringing` / `call_hangup` / `call_held` / `call_unheld` /
  `dtmf`)新增 `leg_role` 字段:`agent`(坐席腿)/ `consult`(咨询到非坐席)/
  `caller` / `callee`;`leg_role == "agent"` 即"仅该坐席腿"的事件
- `queue_agent_offered / connected / no_answer / rejected` 新增 `leg_id`,
  可与腿级 `call_*` 事件串联

## User-to-User(RFC 7433)信令载体

CC 场景(IVR / queue / transfer)下,`session_id` 通过 `User-to-User` 头跨网络传递:

```
User-to-User: <session_id>;encoding=hex;purpose=call-center;queue=<queue_id>;qn=<urlencoded_name>;skill=<group>
```

- `purpose=call-center`:RFC 7433 注册的标准用途值;非该 purpose 的 UUI 被忽略
- `queue` / `qn` / `skill`:CC 上下文(队列 canonical key、可读名、技能组)
- 知名头,跨运营商/SBC 存活率远高于未知 `X-` 头
- **普通 p2p 呼叫和 wholesale 呼叫不注入 UUI**

### 注入点

| 场景 | 位置 |
|---|---|
| queue 派发 agent | `CcQueueLocationEnricher`(替代旧 `X-CC-Call-Id` / `X-CC-Queue-*`) |
| 入向 REFER 转接 | `execute_inbound_refer_transfer` 新 INVITE |
| originate | RWI originate INVITE |

### 入呼解析

入呼 INVITE 携带 `purpose=call-center` 的 UUI 时,`session_id` 取自 UUI
(外部网络转回的腿重新挂回根会话);UUI 丢失则该通话成为新根(断链,不降级)。

## 事件契约(e2e 保证)

所有 cc_* / queue_* / skill_group_* / transfer 事件:

- `call_id` = 当前腿(leg)的 call id
- `session_id` = 整通逻辑呼叫的根 session id(由 `EventCallContext.session_id`
  通过 RWI gateway broadcast enrichment 自动附加到每个事件 payload)

内部继承链(CallMeta/meta_store)是权威数据源,UUI 只是网络边界上的载体 ——
UUI 丢失不影响事件链路的 session_id 关联。

## CDR

`rustpbx_call_records` 表有 `session_id` 列(VARCHAR(120),索引
`idx_rustpbx_call_records_session_id`,非唯一;迁移
`call_record_session_id_column`):

- `call_id` 保持唯一索引(每腿一条记录)
- `session_id` 用于按逻辑呼叫聚合查询(`GROUP BY session_id`),替代已退役的
  `root_call_id` 机制;它是唯一事实源——**不再写入 `metadata` JSON**
- **主/子 CDR 派生**:根会话的记录(`session_id` 为 NULL 的旧行,或
  `session_id == call_id`)为 primary;派生腿(queue 派发、转接跳转、
  集群跨节点腿)为 child
- `leg_timeline` 列记录腿生命周期事件(added / bridged / unbridged /
  transferred / removed,上限 128 条),盲转、queue 派发、桥接均会写入
- `metadata.transferred = true` 标记本腿被转接过(CSAT 抑制同样依赖
  `CallMeta.transferred`)
- 录音/sipflow 制品命名优先使用根 `session_id`(全通 `{session_id}.wav`,
  片段 `{session_id}_{timestamp}_{type}_{id}.wav`; 信令旁路
  `{session_id}.jsonl` / `{session_id}_{call_id}.jsonl`),腿级 `call_id`
  仍写入 CDR/`extra` 以防碰撞

### 查询与消费

- Console 呼叫记录列表**默认只显示 primary**(每通一条);"All call legs"
  过滤器(`filters.allLegs`)展开全部腿
- Console 详情页展示同一逻辑呼叫的子腿列表(`child_legs`)
- `GET /call-records/by-session/{session_id}/artifacts` 按 `session_id`
  列(回退 `call_id`)聚合各腿录音片段与 sipflow jsonl,legs 带
  `leg_role`(primary/child)
- CC CDR webhook / OpenAPI 的 `CdrWebhookPayload` 带 `legRole` 字段
- SQL 直查:主 CDR 过滤条件
  `session_id IS NULL OR session_id = call_id`;聚合键
  `COALESCE(session_id, call_id)`

### 自定义表 / 日轮转

raw-SQL saver(自定义表名、SQLite 日轮转)同步写入 `session_id` 列并在建表
DDL 中包含该列;对升级前已存在的表,启动时 `ensure_session_id_column` 会
尽力补列(幂等)。外部自建表需自行保证列存在。CSV 导出会自动多出
`session_id` 列。

## 迁移说明

- 旧 `X-CC-Call-Id` / `X-CC-Queue-Id` / `X-CC-Queue-Name` 头已由 UUI 替代;
  cc-phone 前端保留 X-* 读取作为旧版本 proxy 的兼容回退
- 事件 typed 字段 `CallCreated.root_call_id`（原 `CallIncoming`，事件已更名为
  `call_created`）/ `RecordStopped.root_call_id`
  已删除;跨腿关联一律使用 enrichment 注入的顶层 `session_id`
- 嵌套块 `root`(`RootCallInfo`)仍可携带主被叫等展示信息,其 `call_id`
  表示该腿自身上下文, **不是** 逻辑呼叫关联键;关联键只用 `session_id`
- CC OpenAPI:`CallRecord` / `ActiveCall` / `CdrWebhookPayload` /
  `RwiEventCallContext` 已文档化 `session_id`(见 `cc-agent-cti.yaml`)
