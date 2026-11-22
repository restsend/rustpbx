# Rolling Handover — 滚动发布操作手册

无中断滚动升级：新容器（successor）先起并等待端口，`docker stop` 老容器
（predecessor）触发交接而非普通排水。存量通话在老进程跑完自然结束；期间
UDP in-dialog 信令经 loopback HTTP 在两代之间双向摆渡；WS 客户端被限速
驱逐后秒级重连落到新代。

## 启用方式（默认关闭，显式 opt-in）

rolling 需要**显式开启**（自 core `0e04c78a` 起默认值翻回 `false`——
上游选择让它作为显式 opt-in 特性；机制本身由两套 e2e 套件全量验证）。
新旧容器共用同一份 config.toml，加一段：

```toml
[rolling]
enabled = true            # 缺省 false；两个容器都靠这段进入 rolling 模式
# predecessor_port = 18181           # 交接窗口期老进程的 loopback 管理口
# handoff_registrations = true       # memory locator 单机部署建议开启
# bind_wait_secs = 60                # successor 等端口的最终重试预算
# hello_interval_secs = 2            # successor → predecessor 心跳间隔
```

- **单实例部署**（只跑一个容器）：开启后行为不变——启动即自 ping 自己
  的 loopback（hello 回包带自身 instance_id，`note_hello` 忽略自包），
  SIGTERM 走普通排水，与非滚动部署完全一致。
- **滚动对部署**：先起新容器再 `docker stop` 老容器 → 交接自动发生。
- **hello 心跳时序（实现要点）**：successor 的 hello pinger 在**进程创建
  时**启动（不是首次成功绑定时）——successor 等端口期间（build 失败重试
  循环）心跳就已在流动，predecessor 收到 SIGTERM 时的心跳门
  （`successor_heartbeat_fresh`，新鲜窗 = 3× 间隔）才能放行交接。心跳打
  的是对方的**公共 HTTP 端口**（rolling 路由随主 router 常驻），不是
  `predecessor_port`。
- 唯一行为差异提醒（开启后）：HTTPS/WSS 走手工 TLS accept 循环（为关监
  听保留存量连接所必需），证书文件更新后需重启进程生效（滚动发布本身即
  自然的证书更新点）；依赖 ACME 热加载的部署保持 `enabled = false` 回
  axum_server 路径。

## 操作时序

```
1. 发布新镜像（配置变更点见下节）
2. 确认 config.toml 已含 [rolling] enabled = true（新旧共用同一份）
3. 启动新容器：
     docker run -d --network host \
       --name rustpbx-new \
       -v /home/ubuntu/<product>/config:/app/config \
       -e RUST_LOG=info -e TZ=<tz> \
       --hostname rustpbx \                        # 身份 pin，见下节"改名与身份"
       --restart unless-stopped \
       <image> --conf /app/config/config.toml
   - 公共端口被老容器占用 → 200ms 重试，无限等待（hello 心跳已开始流动，
     日志 `rolling: waiting for predecessor to release the SIP ports`）
   - RTP 端口段必须与老容器错开（config `rtp_start_port/rtp_end_port`）——
     若两代共用同一 config 文件无法错开，则为新容器单独挂一份改过 RTP 段
     的 config
4. 停老容器：
     docker stop -t 3700 rustpbx
   - SIGTERM 在 rolling 模式下转义为交接（不再走普通排水）
   - `docker stop -t` 必须 > `[graceful_shutdown].drain_timeout_secs`
     （默认 3600s），否则 SIGKILL 会把正在排水的老进程打死、排水保证
     全部作废
5. 观察日志：
     - 新: rolling: waiting for predecessor to release the SIP ports
     - 旧: received SIGTERM — rolling handover path
     - 旧: rolling: fresh successor heartbeat — starting handover
     - 旧: rolling: UDP transport switched to loopback relay
     - 旧: rolling: public listeners closed (Xms)
     - 新: rolling: successor owns the public listeners — takeover complete
     - 旧: rolling: handoff manifest accepted by successor
     - 旧: rolling: registrations handed off       (handoff_registrations)
     - 旧: rolling: idle connections evicted        (WS 驱逐)
     - 旧: rolling: handover window complete (Xs) → 容器退出
6. 清理 + 改名（见下节）：
     docker rm rustpbx && docker rename rustpbx-new rustpbx
```

## 容器改名与身份 pin（host 网络 / 无 compose 部署）

生产容器名是固定的（监控/脚本/`docker ps` 语义），但老容器占着名字，
新容器只能用临时名（`rustpbx-new`）。交接完成、老容器退出并删除后：

```bash
docker rm rustpbx                    # 老容器名字释放（必须先删）
docker rename rustpbx-new rustpbx    # 瞬时完成：不重启、不断连接、
                                     # restart policy 原样保留
```

`docker rename` 对运行中容器零扰动——新代已经在承载全部生产流量，rename
只是修正 docker 层的记账。**禁止**用"删新容器 → 按生产名重建"改名：那会
重启新代进程，WS/SIP 连接全断，滚动发布白做。

**身份陷阱**：rename 只改 docker 的视图，容器创建时定下的
HOSTNAME（默认容器 ID 短串）不变，而节点身份解析链是
`RUSTPBX_INSTANCE_ID env → config.instance_id → [cluster].peers 自匹配 →
HOSTNAME → kernel hostname`。靠 hostname 兜底的部署，rename 后 CDR/事件
的 `node`、`enqueued_by`、presence 归属仍报旧容器 ID。根治：**两代都显式
pin 身份**——`docker run --hostname rustpbx` 或
`-e RUSTPBX_INSTANCE_ID=rustpbx`（env 优先），新容器从创建那一刻身份就是
生产名，rename 前后事件流完全连续。rolling 的 hello 握手用 per-runtime
随机 u64（刻意不用 pid/hostname），不受影响。

**compose 注意**：rolling 对部署是"新老两容器同 host 端口共存"的拓扑，
compose 无法编排（同端口映射第二个容器起不来）；用裸 `docker run`。改名
操作也不要在 compose 管理的容器上做（compose 按 label/名字记账，rename
会让 `compose ps/down` 认不出容器）。

## 配置（[rolling]）

**缺省关闭**（见上节"启用方式"）——开启后本节仅调优。显式配置示例：

| 字段 | 默认 | 说明 |
|---|---|---|
| `enabled` | false | 滚动交接总开关（新旧共用同一 config） |
| `predecessor_port` | 18181 | 交接窗口期老进程的 loopback 管理监听口。**必须**与同机其它节点/容器的端口不冲突（含集群另一节点的 AMI 口） |
| `bind_wait_secs` | 60 | 交接宣布后 successor 最终绑定的重试预算（之前的空闲等待无上限） |
| `handoff_registrations` | false | 注册表交接（memory locator 单机部署开；DB locator 部署无需） |
| `hello_interval_secs` | 2 | successor → predecessor 心跳间隔；新鲜窗口 = 3× |

## 窗口期行为（什么会变、什么不会）

**不受影响**：
- 存量通话：信令与 RTP 全程在老进程，BYE/re-INVITE 正常（UDP 经中继），
  媒体端口不动
- 新呼入/新外呼（UDP 与 WS 信令）：交接完成后立即由新进程承接（亚秒级
  端口缝隙由 SIP 强制重传吸收）；TCP 新连接例外，见下方"有界的临时变化"
- AMI：`/ami/v1` 常驻；对老代资源的操作（hangup、cluster session op、
  userdata/var）由新进程自动代理到老进程
- 队列（ACD）：老代队列的等待者继续被老代坐席服务；**队列有等待者期间
  坐席连接不被驱逐**（`active_call_registry` 的 queue 上下文门控）

**有界的临时变化**（窗口结束即消失）：
- WS/WSS 坐席连接被限速驱逐（每 2s 一轮、轮内 ≤20 连接、连接间 50–200ms
  抖动）→ 坐席重连落新进程并重新 REGISTER；正在通话中的坐席连接保留到
  通话结束
- SIP-over-TCP 话机**不会被驱逐**（rsipstack 无 per-conn API）：既有连接
  保留在老代且窗口期照常服务（in-dialog 正常；**新 REGISTER/新呼叫按排水
  门控回 503**——这是排水期的统一行为）；新 TCP 连接要等老进程退出才能
  落新代：rsipstack 的 listener socket 由 accept 任务持有、无法在换线时
  关闭，**successor 在接管时 bind 不到 TCP 端口**。successor 内置了
  **stream-listener repair**：探测到端口随老进程退出而释放后，自动重建
  自身 app 重新服务所有监听（重建期间注册/呼叫有秒级缺口；in-memory
  locator 会被清空，靠话机周期性 REGISTER 刷新恢复）。日志
  `rolling: stream listeners were never inherited ... rebuilding`
- 窗口期老进程自身发起的外呼（trunk 方向）经新进程 socket 发出，源
  ip:port 不变，运营商无感知
- 队列清空后才开始坐席迁移：新呼入在新代排队等待首批坐席迁入

**已知限制**：
- 不支持窗口重叠的级联交接（gen2 排水中收到新 SIGTERM → 安全降级为
  join drain）
- 列表类 AMI 查询（如活跃通话列表）不合并两代结果；需要全量时直接查
  `predecessor_port` 上的老进程
- 窗口期任一进程崩溃：等价于今天的容器重启行为（successor 依赖 docker
  restart policy 拉起重绑端口）

## 回滚

发布后发现新版本问题：
1. 新容器有问题但老容器还在排水窗口内：`docker restart <new>`（restart
   policy 拉起后重新绑定端口，窗口继续）
2. 需要退回旧版本：对**旧镜像再走一次滚动**（新容器用旧镜像 + 同一
   `[rolling]` 配置）；`drain_timeout_secs` 内老进程（当前一代）的通话
   同样受保护

## 前置条件与红线

- **同宿主机 host 网络**：rolling 控制通道是 loopback HTTP（127.0.0.1）
- `predecessor_port` 默认 18181：**确认**不与集群其它节点的 SIP/AMI/RTP
  端口冲突（例：call 节点 AMI=18081 / agent 节点 AMI=18082 的双机拓扑，
  18181 安全）
- `docker stop -t` > `drain_timeout_secs`（+60s 余量），默认配置下
  `-t 3700`
- WS 证书（WSS）新旧容器挂载同一证书文件
- RTP 端口段两代**必须错开**（config `rtp_start_port/rtp_end_port`，
  例：老 22000-22999 / 新 23000-23999），否则媒体端口冲突
- 发布节奏：一次一个窗口；上一窗口（老进程退出）完成前不要触发下一次

## 测试覆盖（两套 e2e 套件）

| 套件 | 形态 | 覆盖 |
|---|---|---|
| `cargo test --test rolling_handover` | **单进程双代**（真实 app 栈 + 直接调 `handle_termination`） | UDP 中继、注册交接、ACD 队列门控、AMI 转发、TLS 手工 accept、任务泄露哨兵 |
| `cargo test --test rolling_container` | **双真实进程**（`CARGO_BIN_EXE_rustpbx` + `--conf` + 真 SIGTERM）——两台 `docker run` host 网络容器的等价物，无 compose 依赖 | WS/TCP/UDP 三传输跨交接、等待期 hello 心跳（pinger 进程创建即启动的回归守卫）、端口竞争 bind-wait、TCP 窗口期存活、WS 限速驱逐、注册交接行为化验证、BYE 中继 + 老进程退出、新代三传输全新呼叫、**源 IP ACL 端到端**（127.0.0.2 允许 / 127.0.0.1 拒绝——直接流量与**中继流量都按原始源地址判定**，中继注入保留真实源；拒绝=静默丢弃是设计行为）、**禁止降级断言**（`falling back to plain drain` 不得出现） |

container 套件的关键回归守卫：hello pinger 必须在**进程创建时**启动。曾
经的实现把 pinger 放在首次成功绑定之后——而成功绑定要等 predecessor 放
端口，等待期内心跳永远流不动，predecessor 的 SIGTERM 心跳门永远不过，
**文档化的双容器流程会 100% 静默降级普通排水**。单进程 e2e 捕捉不到这个
缺陷（测试自己手动起了 pinger），只有双真实进程形态能暴露它。

## 排障速查

| 症状 | 原因 | 处置 |
|---|---|---|
| SIGTERM 后走普通排水（`falling back to plain drain`） | successor 未启动或心跳过期（等待期 < 3×hello_interval 就 stop 了老容器） | 先起新容器，等日志出现 `waiting for predecessor` 再 stop 老容器 |
| 新容器一直 `waiting for predecessor` | 老容器未收到 stop / 端口被第三方占用 | 检查 docker ps 与端口占用 |
| `egress POST failed after retry` | successor 未起或已退出 | restart policy / 检查 successor |
| BYE 挂不断、`relay_ingress` 200 但无响应 | manifest 未被 successor 接收（老版本 bug 已修，带 `Connection: close`） | 升级到含本修复的版本 |
| AMI hangup 404 空 body | 转发 URL 缺少 `/ami/v1` 前缀（旧版本 bug 已修） | 同上 |
| 交接成功但事件/CDR 的 `node` 字段变啦 | 新容器未 pin 身份（hostname 兜底成容器 ID） | 两代都加 `--hostname` 或 `RUSTPBX_INSTANCE_ID`（见"改名与身份 pin"） |
