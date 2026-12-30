# CC / 控制台升级说明（2026-12-25 批次）

## 部署要求

- **集群必须全节点一起升级**。坐席状态事务不再通过范围 DELETE 清理 `cc_entity_extras`（意图改为每键一行的 slot 行原地更新/清空）。仍在旧版本上的节点会继续保留 gap 锁，两个旧节点之间仍会死锁；已升级节点与旧节点相邻不会死锁，混合期间功能安全。
- 无 DDL：本批次没有新增或修改任何迁移，无需提前改表或建索引。所用索引均为既有迁移已建立的索引。
- 外部直接读 `cc_entity_extras` 的查询：投递后的 webhook outbox 用 `events` 为空数组的 JSON 表示无待投事件，兼容旧空串和已删除行。消费后的 deferred-offline 仍用 `value = ''` 表示无待处理意图。

## 行为变化

- 话单列表 `POST /console/api/call-records`：不传 `dateFrom` 时只读最近 7 天；只给 `dateTo` 时读该日期之前的 7 天；带 `q` 搜索时读 30 天。响应新增 `default_date_from` 字段（实际应用的起始日期；显式传 `dateFrom` 时为 `null`）。控制台页面提供“全部历史”预设（显式发送 `dateFrom=2000-01-01`）。CSV 导出不受默认时间窗影响。
- `caller` / `callee` 默认仍是“包含”匹配；传 `callerExact=true` / `calleeExact=true` 时按整号等值匹配（走既有号码索引，加密候选匹配保持不变）。
- `/cc/reports/charts/sla-trend`、`/cc/reports/charts/call-volume`：未给 `start_date` 时只返回一天（`end_date` 所在日，缺省为今天）；需要更大范围请显式传 `start_date`。无法解析的日期按未提供处理。
- 看板趋势改为数据库按小时聚合，响应字段与平均值/增量判定口径不变。

## 运维观察

- MySQL 死锁排查以 `SHOW ENGINE INNODB STATUS` 的 `LATEST DETECTED DEADLOCK` 段或错误日志为准（`Innodb_deadlocks` 计数器在 8.0.46 上即使记录死锁也可能保持为 0）。建议生产开启 `innodb_print_all_deadlocks=ON`。
- 状态迁移重试、话单 metadata 回写重试均带抖动并记录尝试次数/延迟/错误；状态路径只重试 1213，不重试 1205。
- 话单 metadata 回写在提交报错时会先无锁回读该行，确认本次写入已落库则按成功处理，否则返回错误由调用方重试。
