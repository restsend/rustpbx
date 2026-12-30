# RustPBX 数据报表口径与架构

> 统一报表层（`crate::report` + `cc::report_service`）的指标定义、数据源与 API 参考。
> 所有报表端点共享本文件定义的口径，禁止在 handler 内私自重复定义。

## 0. 定时预聚合调度与开关

定时写报表预聚合的任务只有两个：

- core 每日 CDR rollup（`rustpbx_cdr_daily`，每 5 分钟重算昨/今两日）
- CC 每小时技能组统计校准（`cc_skill_group_hourly_stats`，每小时重算最近 2 小时）

行为约定：

- 节点级开关 `[reporting] enabled`（缺省 `false`）。只有该节点 `enabled = true`
  时才执行上述任务；集群共用数据库时只在**一个节点**开启，其余节点保持
  `false`，不选主、不自动故障切换。
- 开启方式：在选定节点的 `config.toml` 写 `[reporting] enabled = true`，或用
  Console → Reports → **Scheduled reports** 开关（`PATCH /reports/scheduler`，需
  `system:write` 权限，只改当前节点 config.toml，不做集群广播）。升级后默认为
  关闭，需要预聚合的部署要按上述方式显式开启一个节点。
- 开关热生效：调度循环每 30s 读一次 `config.toml` 的 `[reporting].enabled`，
  改文件后下一轮询生效，无需重启；解析失败或文件缺失保留上一次的值。
- 两个任务仍各带单次 advisory lock（MySQL `GET_LOCK` / PG advisory lock）兜底，
  防止配置误开多节点时并发重写；锁名按当前 database/schema 隔离，同机多库互不
  阻塞。只有调度任务使用的专用锁连接（`after_release` 执行
  `RELEASE_ALL_LOCKS` / `pg_advisory_unlock_all`）保证事务取消/连接归还时释放锁；
  直接用普通池连接调用 `rollup_cdr_daily` / `calibrate_hourly_stats` 的外部代码
  不享有该保证。
- `cc_skill_group_hourly_stats` 是全局聚合表：校准按 `(queue_id, hour)` upsert
  （不再按本机 `instance_id` 匹配），写入/更新时 `instance_id = NULL`；换启用
  节点不会产生重复行，历史重复行在下次校准时合并。
- 优雅关闭（token cancel）会立即停止调度循环并取消在途刷新，不等待下一个 tick；
  core rollup 与 CC 校准任务句柄均在 shutdown 收尾阶段有界等待。

## 1. 数据源

| 表 | 角色 | 说明 |
|---|---|---|
| `rustpbx_call_records` | PBX core CDR 事实表 | 主 CDR = `session_id IS NULL OR session_id = call_id`；`hangup_reason`/`sip_status_code` 为提升后的报表列 |
| `rustpbx_cdr_daily` | core 每日预聚合 | (day, direction, department, trunk) 维度，每 5 分钟重算昨日+今日，幂等 |
| `cc_calls` | CC per-call 事实表（唯一） | 含 direction/hangup_by/answered_at/ended_at/disposition + `(created_at)`、`(queue_id, created_at)`、`(agent_id, created_at)` 索引 |
| `cc_skill_group_hourly_stats` | CC 小时预聚合（全局单行/queue/hour） | 每小时从 `cc_calls` 校准（自愈）；`instance_id = NULL` 表示调度校准写入 |
| `cc_queue_snapshots` | 30s 实时快照 | 累计列 + `delta_*` 区间增量列；区间图表必须用 delta |
| `cc_agent_status_history` | 坐席状态流水 | 迁移即一行（离开 from_status 时写入）；`SUM(duration_secs) GROUP BY from_status` = 分状态时长 |
| `cc_alert_history` | 告警历史（含 ack） | `dispatch_alert` 落库 |
| `cc_csat_surveys` | per-survey 满意度 | call_id 唯一 upsert |

## 2. 指标口径

| 指标 | 定义 | 数据源 |
|---|---|---|
| ASR（接通率） | answered / offered × 100 | cc_calls |
| 放弃率 | abandoned / offered × 100 | cc_calls |
| SLA | answered AND wait_time_secs ≤ target / answered × 100 | cc_calls + `cc_skill_groups.sla_target_secs` |
| AWT（平均等待） | SUM(wait_time_secs WHERE answered) / answered | cc_calls |
| AHT（平均处理时长） | SUM(talk_time_secs WHERE answered) / answered | cc_calls |
| 占用率（Occupancy） | (busy + ringing + wrapup) / (busy+ringing+wrapup+idle+away+dnd) × 100 | cc_agent_status_history |
| 小休时长 | SUM(duration_secs) WHERE from_status = 'away'（reason_code = 小休原因） | cc_agent_status_history |
| CSAT | AVG(score)，来自 cc_csat_surveys（明细）/ cc_calls.csat_score（冗余） | cc_csat_surveys |

### SLA 目标解析
- 单队列报表：读 `cc_skill_groups.sla_target_secs`（默认 20s）→ **精确**。
- 跨队列汇总报表：固定 20s 阈值（`AGGREGATE_SLA_TARGET_SECS`）→ **近似**，文档已注明。

### 快照 delta 语义
`cc_queue_snapshots` 的 `calls_offered/answered/abandoned` 是 MetricsCollector **累计值**；
`delta_offered/answered/abandoned/within_target` 是本区间增量（首条为 0，防启动尖峰）。
**区间图表必须聚合 delta 列**；范围内全为 0（迁移前旧数据）时端点自动回退旧行为。

### 集群语义
- 计数器（offered/answered/…）：跨 `instance_id` 行 **SUM**。
- 仪表型（calls_waiting 等）：**MAX/AVG**，且以事件驱动的共享 DB 值为准。
- 实时看板行（`assemble_metrics_rows`）的 `calls_waiting` 以共享队列读为准：**读成功时每行都带该字段**，没有未认领行就是 0；**读失败时省略**（未知不伪造 0）。断言：`zero_traffic_group_still_gets_a_row`、`rows_carry_name_waiting_and_agent_cols`（已知为 0）；`metrics_rows_omit_waiting_when_cluster_truth_unavailable`（读失败省略）。

## 3. API

### CC v2 报表（RBAC：`cc_reports:read`）
| 端点 | 参数 | 返回 |
|---|---|---|
| `GET /cc/reports/v2/queue` | from,to(RFC3339 或 YYYY-MM-DD)、bucket=hour/day/week、queue_id、tz=±h 或 +HH:MM | 按 (bucket, queue)：offered/answered/abandoned/transferred/voicemail、avg_wait、avg_handle、sla_pct、asr_pct、abandon_rate_pct |
| `GET /cc/reports/v2/queue/export` | 同上 | CSV |
| `GET /cc/reports/v2/agents` | from,to | 每 agent：calls/answered/talk/avg_handle/wrapup/break/occupancy/csat |
| `GET /cc/reports/v2/agents/export` | 同上 | CSV |

### Core CDR
| 端点 | 说明 |
|---|---|
| `POST /console/api/call-records`（列表） | filters 无 `dateFrom` 时读最近 7 天（只给 `dateTo` 时为其前 7 天，带 `q` 时 30 天），响应 `default_date_from` 给出实际应用的起始日期；控制台页面的“全部历史”预设发显式 `dateFrom`；分页总数取同条件汇总的 `total`，不另发 COUNT。`callerExact` / `calleeExact` 为整号精确匹配。合同：`list_without_a_start_date_reads_the_default_window`、`list_window_follows_the_end_date_and_an_explicit_start_date_wins`、`default_started_at_bound_follows_the_request_shape`、`list_page_and_summary_share_one_count`、`number_filters_match_exactly_*` |
| `GET /console/api/call-records/export` | 与列表页同过滤参数（camelCase query，含 `callerExact` / `calleeExact`），不受列表默认时间窗口影响（`default_started_at_bound_follows_the_request_shape`），游标分批拉取，上限 50,000 行，RFC4180 CSV |

## 4. 时间桶与时区
`crate::report::bucket_index_expr(backend, col, bucket_secs, tz_offset)` 三方言生成：
- SQLite: `FLOOR((CAST(strftime('%s', col) AS INTEGER) + tz)/bucket)`
- MySQL: `FLOOR((UNIX_TIMESTAMP(col) + tz)/bucket)`
- PostgreSQL: `FLOOR((EXTRACT(EPOCH FROM col) + tz)/bucket)`

DAY 桶按 tz 对齐本地零点；`bucket_start_utc(idx, bucket, tz)` 还原桶起点。

## 5. 运维指标（Prometheus）
`/metrics`（observability addon）已覆盖 SIP/media/trunk/CC/cdr/recording 全套 `rustpbx_*` 指标；
`/console/api/metrics/runtime/data` 提供 Media（RTP 收发/丢包/桥接数）与 Voicemail（邮箱数/今日留言）实时 JSON。
Grafana 样例：`docs/grafana/rustpbx-overview.json`。

## 6. 与旧行为的差异
- 旧 `/cc/reports/calls`、`/cc/reports/agents`、`/cc/reports/charts/*` 保留兼容；数据源问题（快照累计值曲线）已在底层修复。
- 旧 `/cc/dashboard/timeseries` 在含 delta 数据的日期改用区间增量。
- SPA reports 页切换到 v2 API 计划在后续前端迭代中完成（后端已就绪）。

## 7. 多 Addon 域报表（/console/reports Tab 化）

统一 API：`GET /console/api/reports/v2/{domain}`（参数 from/to/bucket/tz/direction），每域附 `/export` CSV。
权限：`reports:read`（新点，可运行时授权）OR `cdr:read`；CC 域兼容 `cc_reports:read`。

| Tab | 域 | 数据源 | 说明 |
|---|---|---|---|
| 呼叫 | call | `rustpbx_call_records`（主 CDR） | bucket 趋势（total/answered/missed/时长/ASR）、挂断原因分布、SIP 码 TopN（CAST TEXT 解码）、主叫 TopN、**忙时热力**（星期×小时，本地时区，hour 桶 Rust 侧聚合） |
| 中继 | trunk | `rustpbx_cdr_daily`（day 桶）/ CDR CASE 折叠（子日桶） | 出中继 `outbound_sip_trunk_id` 在 rollup/查询侧折叠进 trunk 维度，`direction` 区分 in/out；join `rustpbx_sip_trunks` 取名称/carrier；NULL → "(无中继)" |
| 路由 | route | CDR.route_id join `rustpbx_routes` | 每路由量/ASR；route_id NULL → "未命中路由"（配置遗漏探测器） |
| 语音信箱 | voicemail | `rustpbx_voicemail_*`（raw SQL，**commerce-gated**） | 汇总卡（总量/未读/已读率/转写覆盖率）+ 邮箱积压 Top10；表不存在时 enabled=false 优雅空返回；前端按 `features.voicemail`（`cfg!(feature = "addon-voicemail")`）隐藏 tab |
| 注册/终端 | locator | `LocatorStats` 实时 + `rustpbx_runtime_snapshots`（kind=locator） | 实时卡（在线位置/用户/WebRTC/传输分布）+ 趋势（60s 采样、30 天保留、桶均值） |
| 呼叫中心 | cc | P0–P3 既有体系 | 别名挂载 `/reports/v2/cc/queue`、`/cc/agents`；旧 `/cc/reports/v2/*` 保留兼容 |

### 7.1 `rustpbx_runtime_snapshots`（唯一的报表新增迁移）
泛化运行时快照表：`kind`（locator / system_capacity / 未来扩展）+ `num1..4` + `data` JSON + `instance_id`，
60s 采样任务（app.rs 启动），按小时清理 30 天前旧行。未来域的快照需求一律复用本表，不再新增迁移。

### 7.2 已知边界
- locator 实时卡在 SIP server 未启动时 `available=false` 显示 "—"；趋势在采样积累后出现。
- trunk day 桶依赖 rollup 任务（每 5 分钟重算今日/昨日），冷启动首 tick 即执行。
- IVR 节点统计（二期）：需独立结构化落库，见需求文档 gap G3。

## 8. CC 报表：技能组为主（skill-group-first）

`cc_calls.queue_id` 即 ACD 派发的技能组 id。CC 报表已重构为技能组维度：

- **`GET /console/api/reports/v2/cc/groups`**（`include_empty` 默认 true）：每组一行窗口聚合
  （进线/接通/放弃/转接/留言、AWT/AHT、ASR、放弃率、CSAT），**SLA 按各组 `sla_target_secs` 精确计算**
  （LEFT JOIN + COALESCE 目标值，跨组汇总不再用固定 20s 近似）。0 话务的已配置组也会列出。
- **`GET /console/api/reports/v2/cc/groups/series?group_id=`**：单组 bucket 趋势（组目标精确 SLA）。
- **`GET /console/api/reports/v2/cc/agents?group_id=`**：
  - 带 group_id → 按（技能组, 坐席）呼叫归因指标（呼叫/接通/通话/平均处理/CSAT）；
  - 不带 → 全局坐席报表（含来自状态历史的占用率/小休——状态历史无组维度，物理不可拆）。
- `/cc/reports/v2/*` 旧路径保留别名兼容；**CC SPA 的 Reports tab 已下线**（统一报表页为唯一 UI 入口），旧 REST 端点保留。

截图：`docs/tab_cc_groups.png`（组汇总）、`tab_cc_group_selected.png`（单组趋势+组内坐席）、`tab_cc_en.png`（英文 i18n）。

- **`GET /console/api/reports/v2/cc/groups/heat?group_id=`**（可选）：接待/排队热力
  （星期×小时 7×24 网格，本地时区）——接待=接通量（绿色标尺）、排队=平均等待秒（红色标尺）；
  由 hour 桶序列在 Rust 侧聚合，跟随技能组选择器过滤。

## 9. 客户端上报（client telemetry）

restsend-call 客户端通过唯一公开端点 `POST {api_prefix}/report` 上报异常/诊断/升级事件
（契约 = `restsend-call/crates/pc/src/telemetry.rs`，无鉴权，`api_auth_middleware` 与
`csrf_guard` 均对 `POST */report` 豁免；防滥用为按 IP 240/min 限频 + 16 MiB body /
64 MiB 解压上限）。元数据走 query params（`X-Restsend-*` headers 镜像兜底），body 为
gzip 压缩的日志纯文本。

**零迁移存储**：复用 `rustpbx_runtime_snapshots`，一行一事件：

| 列 | 内容 | 用途 |
|---|---|---|
| `kind` | `cr:{event}`（15 种事件，≤23 字符） | 事件分布 / 过滤（真实列） |
| `instance_id` | 客户端 `version` | 版本分布 / 下钻（真实列） |
| `num1..3` | body 字节数 / in_call / safe_mode | 数值维度 |
| `data` JSON | os/arch/**agent_id**/sip_user/registrar/call_id/remote_uri/note/ts/ip/storage_key/body_preview… | 其余维度（`crate::report::json_text_expr` 三方言提取） |

- **日志体不进 DB**：本地目录 `[release].telemetry_dir`（默认 `storage/telemetry`），
  `YYYY-MM-DD/*.gz` 原样保存；明细页按 `storage_key` 读取（路径穿越防护），与快照行
  共享 30 天保留（小时清理任务同时删过期天目录）。
- Uploads return HTTP 5xx when the body cannot be persisted. Desktop clients
  treat any 2xx response as an upload receipt; `stored_body: false` alone is insufficient.
- New uploads persist the stable server identity in `data.received_by`. Body
  queries can use configured peers' AMI-authenticated
  `GET {ami_path}/cluster/client-reports/body?id=` endpoint; this endpoint only
  reads locally owned bodies and never forwards. Upgrade all participating nodes
  and retain stable, unique node identities. Legacy rows without an owner remain
  readable on the receiving node, but cannot be safely claimed by another peer.
- `GET {api_prefix}/release` 更新检查落一行 `cr:update_check`（原 debug log 升级为数据），
  版本分布因此包含"活跃客户端"。
- **异常口径**（ABNORMAL_EVENTS）：login_fail / dial_fail / answer_fail / panic /
  crash_marker / engine_exit / link_lost / call_abnormal / update_fail /
  update_download_fail。
- 统计 API（RBAC：`reports:read` OR `cdr:read`）：
  - `GET /console/api/client-reports/summary` — KPI + 事件/版本/OS/客户端(agent_id) 分布
  - `GET /console/api/client-reports/trend` — 按天趋势（total/abnormal/update_checks）
  - `GET /console/api/client-reports/list` — 明细（event/version/agent 过滤）
  - `GET /console/api/client-reports/body?id=` — 单条日志体（解压后截断返回）
  - `GET /console/api/client-reports/export` — 趋势 CSV
- UI：版本管理页（`/console/releases`）"客户端上报" tab。
- 集群口径：事实行按需 COUNT；`instance_id` 语义此处为"客户端版本"（与 locator/
  system_capacity 的"节点 id"语义隔离，互不干扰——它们的看板按 kind 精确过滤）。

## 坐席今日小结：呼入/呼出计数规则（2026-12-20 定版）

> 本节是坐席桌面「今日小结」呼入/呼出计数的**唯一口径定义**。实现分三层，
> 每条规则标注其断言测试；改动任一层必须同步本表并补断言。

### 计数规则（按场景 × 归因）

| # | 场景 | 发起坐席呼入 | 发起坐席呼出 | 接听/接收坐席呼入 | 断言（单元层） |
|---|---|---|---|---|---|
| R1 | 外线（trunk/模组/EP）→ 队列或 `*81<技能组>` 派发 → 坐席 X 接听 | — | — | **X +1** | `dispatched_call_answered_counts_inbound_for_the_answerer` + `queue_wait_is_not_folded_into_the_answerers_talk`（等待与话时分开：队列提前应答时 talk 不含等待；见「时间口径」） |
| R2 | 顺序派发：候选 A 先响铃未接 → 坐席 B 接听 | — | A 0 | **B +1** | `dispatched_call_answered_counts_inbound_for_the_answerer`（served 冻结 A + B 接听 → 行归 B/inbound；变异 M2：去掉接听者优先 → 红） |
| R3 | 坐席 X 接听后单步转出给 Y（Y 接听） | X 保持原呼入 +1 | X 0 | **Y +1** | `on_call_ended_attributes_the_row_to_the_served_agent_after_transfer`（C2）+ `agent_dialled_outbound_then_transfer_target_counts_inbound`（外拨后转出：发起方 outbound / 接收方 inbound）+ `transferred_target_leg_row_counts_inbound_for_the_receiver`（独立目标腿恒 inbound，W5 不得清行）+ `same_node_blind_transfer_writes_the_receiving_agents_statistics_row`（同会话：`TransferTargetAnswers` stamp 在场 → 主行保持 served，R2 不越位）+ `first_connect_x_then_target_y_keeps_x_and_pays_y`（先接 X 再接 Y：首连者保行、第二连不夺）+ `stamped_queue_dispatch_row_stays_inbound_for_the_served_agent`（outbound 分类的队列派发：served 行恒 inbound）+ `transfer_first_segment_uses_the_real_first_answer_time`（首段 = 接管 − 真实首答时刻；等待/话时分开） |
| R3a | IVR 入口 → 坐席 X 接听 → 单步转出第三方 SBC（非坐席目标） | X 呼入 +1（保持） | X 0 | —（外部目标无行）；SBC 回流再接按 R9 再 +1 | `ivr_agent_transfer_to_external_sbc_keeps_transferor_inbound`（转出者保持 +1、无目标行）+ `transferred_out_session_with_no_live_agent_still_writes_the_served_row`（转出后活链全空仍落 served 行：inbound、含模组外拨形态 R8；红先实证早退门曾丢根行）+ `agentless_session_without_served_stamp_writes_no_row`（无 served 章不伪造行）+ `app_routed_ivr_leg_answered_by_callee_agent_counts_inbound`（IVR 派发腿被分类 outbound 时接听者照常入格、caller-恰是坐席对照不归因）+ e2e s40/s42 |
| R4 | 坐席 X 取号外拨 / 直接外拨外部号码 | — | **X +1** | — | cc 层=R5 控制组断言（agent-dial 保持归因） + `authenticated_dialer_with_a_presentation_from_keeps_her_outbound_row`（主叫侧"是坐席"的口径：**先看认证身份**（厂商复核 R4），再看 From 用户（分机别名）；From 是外显号码不影响归属——W5/W6 只清两侧都不是坐席的外线主叫行）+ `outbound_failure_idle_clock`（未振铃即失败的外呼同样落 X 的 outbound 行，话时 0）+ metrics 分桶（`today_call_metrics_excludes_refer_child_legs_and_splits_directions`）；方向分类决策表 `dial_direction_table_covers_every_shape`（proxy/call.rs：注册本地用户→Outbound、模组/trunk 入口→Inbound、双外域拒绝等 12 形态全表），生产实证（prd 2026-12-20 VM 直拨 +1210，call `66394897…`：CDR outbound + agent_id=1002 + 呼出+1） |
| R5 | 坐席 X 拨 `*81<技能组>` 派发 → Y 接听 | — | **X +1** | **Y +1** | `caller_side_rows_of_external_dispatch_stay_unattributed`（控制组：caller=坐席保持归因）+ `alias_extension_outbound_keeps_the_agents_attribution`（分机别名 2001→1001：W5 主叫侧判定走 `confirm_agent` 规范链，不得清已确认归属）+ `direct_queue_dial_keeps_the_diallers_effective_outbound_talk`（拨号者根行不做接管截断：话时=接通→结束不含振铃，等待=振铃；今日小结呼出 +1）+ `alias_extension_direct_queue_dial_keeps_the_diallers_outbound_talk`（别名同格）+ R1 |
| R6 | 坐席 X 直拨同事 Y（内线互拨） | 0 | 0 | 0 | `today_call_metrics_direction_matrix_for_derived_legs`（internal → 呼入/呼出 0，仅 total）+ `today_call_metrics_excludes_refer_child_legs_and_splits_directions` 的 internal 行 |
| R7 | 外线直拨坐席分机（P2P，无队列） | — | — | 接听坐席 +1 | `external_p2p_call_to_an_agent_extension_counts_inbound_for_her`（无 pin/无 served，callee 侧 `confirm_agent` 解析归因；变异 M1 拆解析→红、M3 W5 失去方向门→红且 W5 哨兵保持绿） |
| R8 | 模组外拨式呼叫（1012 → 分机/功能码） | — | — | 接听坐席 +1 | 同 R1（模组入口形态）+ `external_outbound_dispatch_answered_here_counts_inbound_for_the_answerer`（无队列单行形态：本会话接通即归接听者/inbound；放弃对照保持无归属）；被分类为 outbound 的中继直拨形态同样成立（见守则 1-2） |
| R9 | 接听后转回队列重入（SBC 回流 / REFER 转队列；CTI 通道目标经 SBC 回流时同样产生**新会话 id**，与 REFER 同形；**单步转功能码/路由点（\*81/8300 直达，不经 SBC）= 同会话换腿，重入接听在原会话内**） | **转出方保持 + 重入再接再 +1：同人回流一轮 = 转出者 +2（两次接听各计一次）** | 0 | 回流由他人接：接听者 +1、转出方保持 | 公式层 `answer_session_merge_counts_each_answer_exactly_once`（同人回流 +2、异人回流各自 +1、重叠去重、话时取最长行）+ `reentry_variants_count_exactly_once_per_answer`（换 id / 同 id / 异人三形态）+ `transfer_to_queue_feature_code_reentry_counts_the_receiving_agent`（同会话换腿：connect 章 `ReentryAnswerSessions` 写接收方行；变异 M1 拆章→红、M2 载体合并→根行翻转红、M3 拆消费→红）+ `same_agent_loop_back_counts_each_answer_from_real_times`（A→B→A：A 首段按真实首答时间算、A 计 2）+ `middle_agent_answered_twice_counts_twice_in_the_chain`（A→B→C→B：B 计 2）+ e2e s40（两通道每轮 +2、列表=头部一致）/ s37 / s42 |
| R10 | 放弃 / 响铃未接 | 0 | 0 | 0 | `on_call_ended_agent_ringing_hangup_is_abandoned_without_talk_time` + `today_call_metrics_excludes_abandoned_row_with_talk_time` |
| R11 | 设备自拨腿（consult/transfer 标记） | — | — | — | `persist_call_record_stamps_device_dial_leg_role` + `today_call_metrics_excludes_device_dial_legs_from_today_metrics` |

本表由 `src/addons/cc/tests/reporting_contract_tests.rs` **三重钉住**（文档↔代码
一致性合同）：① 每行规则一组 `reporting_r*` 严格数值用例，走生产读路径
（`read_agent_today_call_metrics`），改公式先红对应规则的用例；② 文档规则 id
集合与用例矩阵恒等（`reporting_doc_table_matches_the_rule_matrix`）——表中
增删行而不落用例即红；③ 锚点列每个反引号测试名必须存在于 `src/` 源码
（`reporting_doc_anchors_exist_in_source`）——改名/删除被引测试而不过文档即红。

### 实现分层与守则

#### 时间口径（2026-12-21 定版，写侧与断言唯一规范）

| 字段 | 定义 |
|---|---|
| `created_at` | 会话创建时刻（`ctx.started_at`，呼叫进入 PBX 的时刻） |
| `answered_at` | **首次有效接通**的墙钟时刻：connect 路径根行 = 首次接通的 agent connect 记录（first-wins，双上下文重复回调保留第一次）；接收行 = 该接听 stamp 的 `answered_at`；无首答记录/放弃/未接走旧回落（通常为 NULL） |
| `wait_time_secs` | **等待时长** = `max(0, ⌊answered_at − created_at⌋)` 秒（connect 路径根行，created→首次接通；含队列等待/振铃，若队列前有 IVR 也计入）；接收行 = 0；无首答记录/放弃/未接走旧回落 |
| `talk_time_secs` | **通话时长**（个人服务段，**不含等待/振铃**）：connect 路径根行 = 截止时刻 − 首次接通时刻（单调钟 instant，墙钟锚点为 `answered_at`），截止时刻 = 最早接管时刻**仅当原服务坐席被接替**（存在 in-session 接管戳且根行不是拨号者行，即 `QueueDispatchByAgentCaller` 不在场）；否则（普通单答、`*81` 直拨队列的拨号者根行）= 通话结束时刻。接收行 = 现有 stamp 分段（各段按接听 stamp 的单调钟 instant 计算：下家接替 instant − 本段 instant，末段 elapsed；墙钟仅作锚点） |
| `ended_at` | 通话结束时刻 |

规则（写侧必须遵守，测试按此逐字段断言）：
- **等待与话时各自独立计算，互不借用**：`wait_time_secs` 绝不写话时、`talk_time_secs` 绝不包含等待/振铃/队列等待。
- **通话时长**（根行与接收行各段）均用单调钟 `Instant`（首答与接管/接听 stamp 各带 instant）；`wait_time_secs` 由两个墙钟锚点之差计算（其定义即 `answered_at − created_at`）；墙钟 `DateTime` 只做锚点/落库与跨行排序（持久化行无法携带单调钟）。
- 截断为向下取整秒，负值夹 0（`saturating_duration_since` / `max(0)`）。
- 与 CDR 的关系：CDR reporter 采用「结束墙钟 `now` + 单调 `Instant` 偏移」推导 `start_time`/`ring_time`/`answer_time`；`cc_calls` 的持久化锚点为墙钟、话时用单调钟，`wait_time_secs` 为两个持久化墙钟锚点之差（不改变父仓/CDR 代码）。
- 无首次接通记录的非 connect 路径（直接 `persist_call_record` 调用等）保留旧回落：`answered_at = started_at + wait_secs`（可能 NULL）、`wait_secs` 取旧 elapsed、`talk_time_secs = duration_secs`；`abandoned` 的 `talk_time_secs` 恒为 NULL。
- 断言：`direct_queue_dial_keeps_the_diallers_effective_outbound_talk`（`*81` 直拨：拨号者 等待=振铃、话时=接通→结束、今日小结呼出 +1）+ `alias_extension_direct_queue_dial_keeps_the_diallers_outbound_talk`（别名扩展 2001→1001）+ `transfer_first_segment_uses_the_real_first_answer_time`（A→B：首段 = 接管 − 首答，末段 = 结束 − 接答，各自等待/话时独立；接收行 wait=0、answered_at=接答墙钟）+ `same_agent_loop_back_counts_each_answer_from_real_times`（A→B→A：A 计 2）+ `middle_agent_answered_twice_counts_twice_in_the_chain`（A→B→C→B：B 计 2）+ `queue_wait_is_not_folded_into_the_answerers_talk`（队列提前应答：等待不并入话时）+ `negative_service_window_clamps_to_zero`（负服务窗口夹 0）+ `receiver_segments_follow_monotonic_instants_not_wall_order`（接收行分段/根行接管按单调钟 instant，不随墙钟顺序）+ `persist_call_record_upserts_late_csat_score`（非 connect 回落 `talk = duration_secs`）+ `on_call_ended_agent_ringing_hangup_is_abandoned_without_talk_time`（放弃 `talk = NULL`）。

1. **行写入层**（`cc_call_session_hook::persist_call_record` / `persist_transfer_target_record`）：
   - 外部主叫的 outbound 行，**本会话无坐席接通**（放弃/仅响铃，或接通发生在
     另一条腿会话的呼叫方侧）→ 不归因坐席——ring-time pin 泄漏的坐席身份只会
     把从未外拨的呼叫写进接听/候选坐席的呼出（2026-12-19 实测：agent 1001
     四条幻影呼出）。
     断言：`caller_side_rows_of_external_dispatch_stay_unattributed` +
     `external_outbound_dispatch_answered_here_counts_inbound_for_the_answerer`
     的放弃对照。
   - 外部主叫的 outbound 行，**坐席在本会话接通**（中继/模组直拨分机被分类为
     outbound 的单腿形态）→ 行归接听者、direction=`inbound`（R8 在该形态的
     落地；呼出计数不受影响）。断言：
     `external_outbound_dispatch_answered_here_counts_inbound_for_the_answerer`。
   - 派发/转接的**接收方行** direction 恒为 `inbound`（接收方视角）。
     断言：`transferred_target_leg_row_counts_inbound_for_the_receiver`。
   - 回流重入行**天然落在自己的会话 id 下**（SBC 回流 / REFER 均为新入呼
     会话，CTI 通道目标经 SBC 回流同形）——无需任何特殊写入机制；曾评估的
     「场次边界章 + 按边界拆行」方案在集群上不成立（边界无法跨实例/跨节点
     传播），已否决删除（2026-12-20）。
   - **转出到非坐席目标（路由点/IVR/SBC）后，根行的 served 门**：
     `clear_agent_attribution` 清活链、队列应用退出清 queue_name、callee 槽
     换成路由点腿 → `on_call_ended` 的无坐席早退曾**早于行计算**触发，
     served 章已冻结却无人读 → 根行丢失（2026-12-20 实测：CTI 回流每轮只剩
     回流腿一行 = +1；REFER 因其转接不改写根实例而不受影响）。修复 =
     无坐席门解析链补 served 回退 + 行规则 served 臂（转出根、无
     in-session stamp → served 行、inbound——R1/R3a/R8 口径）。served 不
     回灌状态机活链（wrapup 有 call-id 守卫，不双触发）。
     断言：`transferred_out_session_with_no_live_agent_still_writes_the_served_row`
     （含模组外拨形态 R8 格）+ `agentless_session_without_served_stamp_writes_no_row`。
2. **公式层**（`stats_writer::today_call_metrics`）：**每接听场次每坐席恰一次**——
   计数单位是「接听场次」：同一坐席对同一逻辑呼叫、时间上不重叠的一次接听。
   同一场接听产生的多行（根行+子腿、接管/并发重复腿）按 answered_at 时序归并
   只计一次；转出后回流再接（无论同一人还是别人）是**新场次，再计一次**
   （R9）。放弃/未接的根行不是场次，不再遮挡可计兄弟行（3.6.2 消解）。
   锚点语义（2026-12-21 时间口径）：`answered_at` 是**首次有效接通的真实
   墙钟时刻**（见「时间口径」）；**connect 路径的根行**一律有锚（不再依赖
   "结束时仍绑定"；正常路径也不再由 `created_at + wait_secs` 反推），接收行
   以各自 stamp 为锚；放弃/未接、迁移前旧行与非 connect 回落路径可能无锚。
   无锚行排序在前、只开场/
   并入第一场，有锚行的时间必然 ≥ i64::MIN 因而永远并不进无锚场次，
   回流对因此恰好两场；同答重复行窗口重叠 → 归并一场。每场话时取**场内
   最长行**（`talk_time_secs` 已是个人服务段且不含等待；窗口并集会多计：
   两条相隔 2s 的 4s 重复行并集 6s，实答 4s）。
   断言：`answer_session_merge_counts_each_answer_exactly_once`（回流 +2 /
   重叠去重 / 废弃根不遮挡 / 无锚+有锚两种排序 / 话时最长行）+
   `today_call_metrics_*` 家族。
   方向/挂机归因按场次开场行；并列时根行先开场、再按 call_id 破同分
   （`today_call_metrics_direction_matrix_for_derived_legs` 保持绿）。
   **同场重复行方向不一致时取服务/接收视角**（`inbound`/`outbound` 优先于
   leg 分类出的 `internal`；跨节点转移目标腿的 cluster 子腿行与接收章行
   是同一答案的两行，前者方向按 from/to 被分 internal——不能让排序位置
   决定呼入/呼出桶）。断言：
   `today_call_metrics_duplicate_rows_prefer_the_served_direction_over_internal`。
3. **e2e 层**：s41 四格矩阵 / s37 / s40 / s42（rustpbx-e2e 仓）。

### 已知残留（未实现规则）

- ~~R2 顺序派发漏计 / R7 外线直拨分机不归因~~（2026-12-20 晚复核修正）：
  两项此前标注基于推测，实证后**机制均已存在且正确**——R2 队列形态由
  `dispatched_call_answered_counts_inbound_for_the_answerer` 钉住（接听者优先
  于 ring-time 冻结的 served），R7 由 callee 侧 `confirm_agent` 解析归因
  （`external_p2p_call_to_an_agent_extension_counts_inbound_for_her` 首跑即绿，
  无需任何生产代码改动）。两条测试加变异检查（M1/M2/M3）钉住。当日产线无
  R7 实呼样本（外线全走 `*81support`），R7 的集群级实呼验证留待用户下次
  手工拨测（外线直拨任一分机后看接听坐席呼入 +1）。
