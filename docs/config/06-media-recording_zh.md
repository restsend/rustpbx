# 媒体、录音与 CDR

> 译者注：本篇保留英文原文的全部示例及说明。原文关于录音优先级、SipFlow 和 CDR 默认表的描述与其他文档存在版本差异；本次修复翻译完整性，不将这些描述视为已通过实现验证。

## 媒体代理

控制 RTP 流量的处理方式，可在两个层级配置：

### 服务器级（`[proxy]`）

设置所有通话的默认值。存在中继级配置时，由中继级配置覆盖。

```toml
[proxy]
# Modes: 
# - "auto": Bridge RTP only when necessary (e.g. WebRTC <-> UDP, or NAT detected)
# - "all":  Always bridge RTP (B2BUA style)
# - "nat":  Bridge only if private IP is detected
# - "none": Direct media (signaling only)
# - "bypass": SDP rewrite only, RTP direct (experimental)
media_proxy = "auto"

# Codec Negotiation
codecs = ["opus", "pcmu", "pcma", "g729"]

# RTP external/bind IP
# external_ip = "203.0.113.1"   # IP advertised in SDP c=/o= and ICE candidates
# auto_external_ip = "http://ifconfig.me"  # Auto-detect external IP
# bind_ip = "0.0.0.0"           # Local RTP socket bind address

# RTP port range
# rtp_start_port = 10000
# rtp_end_port   = 20000

# Latching (learn callee's actual RTP address from first received packet)
# enable_latching = true
# latching_probation_max_packets = 6
```

### 中继级覆盖（`[proxy.trunks.<name>]`）

对通过此中继路由的通话，覆盖服务器级 `media_proxy`。适用于不同中继需要不同媒体处理方式的情况，例如覆盖网络上的呼叫终结，或强制将容易受 NAT 影响的端点媒体锚定在 PBX。

```toml
[proxy.trunks.overlay_trunk]
dest = "sip:overlay.example:5060"

# Trunk-level media mode (overrides server's media_proxy):
# - "auto":           bridge only for app/queue flows
# - "none":           no media proxy (SDP passthrough, RTP direct)
# - "bypass":         SDP rewrite only, RTP direct
# - "force_transcode": always bridge through PBX (equivalent to server "all")
media_mode = "force_transcode"

# Per-trunk SDP IP override (overrides server's external_ip):
# Use when this trunk terminates on an overlay network (Tailscale/WireGuard)
# that needs a different advertised IP than the public NAT address.
external_ip = "100.64.10.1"
bind_ip = "100.64.10.2"

# Codecs (overrides server-level codecs)
codec = ["opus", "pcmu"]
```

媒体由 PBX 锚定时，两条腿各自基于全局 RTP / `default_network_profile` 默认配置独立解析媒体网络：
入局中继显式配置的 `profile`、`external_ip` 和 `bind_ip` 仅覆盖原始主叫（A-leg）的媒体网络；
出局中继配置仅覆盖 B-leg。分机腿（或未显式配置网络的中继）保持全局 / 默认 profile 的媒体网络，
不会继承对端腿的中继覆盖项。中继直接配置的地址优先于 profile，profile 的 RTP 端口范围也按腿生效。
例如，局域网分机或入局 `wan` 可在 A-leg 公布各自网卡/公网地址，而出局 `ims` 在 B-leg 公布 IMS 网卡地址。
这些媒体覆盖项不改变 SIP Contact/Via 的选择。出局重试切换中继时，已建立的主叫媒体传输保持不变。

### 使用两个 SIPp 验证媒体网络

```sh
SIPP_BIN=/opt/homebrew/bin/sipp cargo test --lib sipp_two_legs_media_network -- --ignored --nocapture
```

SIPp 已在 PATH 中时可省略 `SIPP_BIN`。测试无需第二张物理网卡，覆盖两侧均使用
localhost、A 使用本机 IPv4 而 B 使用 localhost、入局中继与出局中继公布不同地址、
以及无入局中继的分机出局（A-leg 保持默认 profile）四种情况。检查 A-leg 的
183/200 SDP 地址和端口一致性、B-leg 的 INVITE SDP，以及 ACK/BYE 流程；主叫不发送
RTP。日志位于 `target/sipp-media-network/`。

显式绑定 loopback 时，rustrtc 会保留 loopback 公布地址，不映射 `external_ip`。
测试不同公布地址应使用实际本机接口或通配绑定。第三种情况使用文档专用地址，
只验证 SDP，不验证公网 NAT 可达性或音频传输。

### Latching（源地址学习）

`enable_latching = true`（默认）时，即使被叫 SDP 公布的是局域网私有 IP，PBX 也会从第一个收到的数据包学习被叫实际 RTP 地址。这使 `media_proxy = "auto"` 或 `"force_transcode"` 能正确处理 NAT 后的端点，无需显式改写 SDP。

**服务器级默认值：**

```toml
[proxy]
enable_latching = true
latching_probation_max_packets = 6
```

**中继级覆盖：**

```toml
[proxy.trunks.example]
enable_latching = false
```

### ICE-Lite（`ice_lite`）

开启后，**普通 RTP 腿**的应答/提供 SDP 携带 `a=ice-lite`（RFC 8445 §2.4）。此时 PBX 以 *受控 ICE-lite* 代理运行：自身不发起连通性检查，而是应答对端全量 ICE 代理发起的检查（目标为 SDP 中公布的候选地址）。

**适用场景：**

- 严格的全量 ICE 对端：应答缺少 ICE 属性时**不会回退纯 RTP** —— 典型是 **Microsoft Teams Direct Routing**（微软明确要求 SBC 侧以 ICE-lite 应答）。
- PBX 部署在 NAT 之后时，由对端全量 ICE 通过检查发现正确的回流路径，不依赖 SDP 地址。

**行为与安全性：**

- **不支持 ICE 的端点**会完全忽略 ICE 属性，继续直连 RTP + 对称源地址学习 —— 开启该开关不会影响普通话机。
- **WebRTC 腿不受影响**：浏览器始终运行全量 ICE + DTLS，该标志对 WebRTC 腿（以及 SDES/Srtp 腿）强制关闭。
- 对端在检查完成前直接发送 RTP 时媒体照常流动；PBX 接受来自对端信令地址的 RTP 并进行源地址学习。

**服务器级默认（`[media]`）：**

```toml
[media]
ice_lite = false
```

**中继级覆盖** —— 优先级高于全局默认和分机自动探测：

```toml
[proxy.trunks.teams]
dest = "sip:pstn.teams.microsoft.com:5061"
ice_lite = true   # false = 显式关闭；不设置 = 继承全局
```

Console 入口：*中继 → 媒体选项 → ICE-Lite*（存储为 `metadata.sbc.ice_lite`）。

**分机级（自动探测，免配置）**：分机注册时 Contact 带 RFC 5768 `;+sip.ice` 参数且走非 WebSocket 传输的，rustpbx 自动以 ICE-lite 应答；WebSocket/WebRTC 端点排除（始终全量 ICE）。

| 场景 | 全局 `[media] ice_lite` | 中继 `ice_lite` | 主叫注册带 `;+sip.ice` | 会话 RTP 腿 |
|------|--------------------------|------------------|--------------------------|--------------|
| 普通运营商中继 | 关（默认） | — | — | 无 ICE 属性（保持旧行为） |
| Teams Direct Routing 中继 | 关 | `true` | — | 该中继腿带 `a=ice-lite` |
| 支持 ICE 的分机（UDP/TCP） | 关 | — | 是 | 应答带 `a=ice-lite` |
| 对已探测主叫 opt-out | 关 | `false` | 是 | 关闭（中继优先） |
| 全局开启 | `true` | — | — | 所有 RTP 腿带 `a=ice-lite` |

### 自定义 SDP 属性透传（`passthrough_custom_sdp_attrs`）

中继对端常在 SDP offer/answer 中携带厂商自定义属性（如 `a=x-switch-context`、`a=carrier-id`）。默认（不配置）rustpbx 把这些**非标准 `a=` 属性跨 B2BUA 重写双向透传**：主叫 INVITE 里的属性出现在发给中继的 INVITE 上，中继应答里的属性出现在回给主叫的 200 OK 上。媒体段级属性留在对应媒体段（按 `a=mid` 匹配，无 mid 时按段顺序回退）；会话级属性保持会话级。标准属性（`rtpmap`、`fmtp`、`ice-*`、`candidate`、方向属性等）不受本开关影响，遵循各自的 RFC 语义。

按中继关闭（`passthrough_custom_sdp_attrs = false`）的两个典型动机：

- 对端解析器严格，遇到未知 SDP 行直接拒呼。
- 内部属性名不允许泄露给对端（或反向）。

关闭对该中继**双向生效**：它自己的自定义属性不出向对端，它收到的 SDP 也不带对端的属性。来源与目标中继取 AND——只要经过的任一中继关闭，整条呼叫链路剥离。

```toml
[proxy.trunks.strict-pstn]
dest = "sip:pstn.example.com:5060"
passthrough_custom_sdp_attrs = false   # 默认（不设置）= 透传
```

Console：存储为 `metadata.sbc.passthrough_custom_sdp_attrs`。

### 选择合适的组合（Bug 1 + 2 场景）

| 场景 | 服务器 `media_proxy` | 中继 `media_mode` | 中继 `external_ip` | 结果 |
|----------|---------------------|--------------------|--------------------|--------|
| 普通 SIP 中继（公网） | `auto`（默认） | — | — | 直接呼叫旁路，应用/队列呼叫锚定 |
| 覆盖网络中继 | `auto` | `force_transcode` | `100.64.x.x` | 媒体锚定在 PBX，SDP 使用覆盖网络 IP |
| 出站中继（被叫在 NAT 后） | `auto` | `force_transcode` | — | 锚定并通过 latching 处理 NAT |
| 分机直接通话 | `auto` | — | — | 旁路，由 SIP 自然处理 NAT |

### 仅中继的 WebRTC 腿（`relay_only`）

拨号计划级开关（`media.relay_only`，默认 `false`）。启用后，该通话的
WebRTC 腿只广播、只检查 TURN **中继（relay）** 候选：SDP 应答中不再包含
host 与 server-reflexive 候选，对端只能通过 TURN 分配通道到达 PBX。

#### 适用场景：EIP NAT（1:1 NAT）故障

PBX 位于 1:1 NAT（如云厂商弹性公网 IP）后时，WebRTC 主叫腿会出现特定故障：

- “浏览器 srflx ↔ PBX host（NAT 后）”候选对**能通过单个 STUN binding
  check**，浏览器（ICE controlling）据此提名，呼叫正常接通。
- 随后的 **DTLS 握手报文无法到达 PBX**——NAT/防火墙对 PBX 未先外发注册的
  流放行小体积 STUN，但拦截其后的 DTLS 载荷。
- 结果：SIP `200 OK` 已接通，约 30 秒后 `PC state New → Failed`，主叫腿
  零媒体、无录音。而同一坐席**应答** PBX 发起的呼叫一切正常——因为该方向
  由 PBX（ICE controlling）先发包，已注册 NAT 流。

设置 `relay_only = true` 将 DTLS 迁移到 `浏览器 → TURN → PBX` 路径，完全
绕开该 NAT。

```toml
# 拨号计划媒体配置（路由 media 段 / API 拨号计划）
[media]
relay_only = true
# 需要含 turn: 的 ICE 服务器（服务器 [rtp] ice_servers 或拨号计划
# ice_servers）——没有 TURN 服务器时 relay-only 无可用候选
```

**运维注意**

- relay-only 通话的媒体全部经过 TURN：按话务量规划 coturn（带宽 ≈ 每通话
  2 × 音频码率）并监控；TURN 不可用时 relay-only 通话无法建立媒体。
- 回退即时：`relay_only = false`（配置热加载）后恢复标准 RFC 5245 行为。
- 该类失败在 CDR 可见：应答后某腿零媒体结束的通话会标记错误码
  `proxy.leg_media_incomplete`（见通话记录 `metadata.error_code` /
  trace 事件 `media_issue`）。
- 相关 ICE 选项：`prefer_srflx_over_natted_host`（服务端作为 controlling
  时的检查排序）。

**诊断**（rustrtc ≥ 0.3.133）：debug 日志 `ClientHello decoded`（对端
套件）、`Buffering out-of-order handshake message` /
`Handshake message reassembled`，以及
`Received DTLS packet but no receiver registered — dropped` 计数，可将
失败精确定位到浏览器侧 / 接收竞态 / 网络丢包。

## 录音策略

> **对于 RTP 采集，[recording] 和 [sipflow] 互斥。**
> 默认配置使用 `[sipflow]` 同时采集 SIP 信令和 RTP 音频。只有明确需要旧版实时 WAV 录音器时才配置 `[recording]`。详见 [08-sipflow.md](08-sipflow_zh.md)。

控制何时录音。可在顶层 `[recording]` 或代理级 `[proxy.recording]` 设置（代理级覆盖顶层）。

`[recording]` 控制实时 WAV 录音器。启用时，录音器总是先写入本地 WAV。设置 `type = "http"` 或 `type = "s3"` 只会在通话结束后上传该本地 WAV。

录音配置优先于 SipFlow RTP 录音。如果配置了顶层 `[recording]` 或代理级 `[proxy.recording]`，它就拥有录音决策权：

- `enabled = true`：使用实时 WAV 录音器以及可选的 `[recording]` 上传。
- `enabled = false`：不录制 RTP 媒体。
- 启用 `[sipflow]` 时仍然采集 SipFlow SIP 消息。
- 对本通通话禁用 SipFlow RTP 采集以及 `[sipflow.upload]` 录音导出。

只有在希望由 SipFlow 采集 RTP 音频和/或让 `[sipflow.upload]` 作为录音来源时，才完全省略录音节。

```toml
# Top-level recording config (applies to all proxies unless overridden)
[recording]
enabled = false

# Recording upload mode: "local" (default), "http", or "s3".
type = "local"

# Record these directions
directions = ["inbound", "outbound", "internal"]

# Auto-start recording on answer
auto_start = true

# Storage path for raw audio files
path = "./recordings"

# Optional local filename template. Supported tokens:
# {session_id}, {caller}, {callee}, {direction}, {timestamp}
filename_pattern = "{session_id}"

# Fine-grained filters
caller_allow = ["1001", "1002"]
caller_deny = ["anonymous"]
callee_allow = []
callee_deny = ["911"]

# Recording quality
samplerate = 16000      # Resampled 16-bit PCM WAV output rate (Hz); optional
ptime = 20              # File-recorder flush interval (ms); default 500
# 立体声声道分配（仅立体声录音生效）：
#   caller_left   （默认）主叫 → 左声道，被叫 → 右声道
#   callee_left             被叫 → 左声道，主叫 → 右声道
#   external_left           外部用户 → 左声道，内部 → 右声道；
#                           无法区分（双方同域/内部互拨）时回退主叫在左
#   external_right          外部用户 → 右声道，内部 → 左声道（external_left
#                           的镜像）；无法区分时回退主叫在右
# stereo_mode = "external_left"
# 已废弃的直接交换开关（true 等价 callee_left）；仅在任何层级都未配置
# stereo_mode 时生效：
# stereo_swap = false

# Hybrid mode: force legacy WAV recorder even when [sipflow] is active
# When true, SipFlow captures signalling only; [recording] handles media
# force_file = true

# SIP signalling JSONL sidecar (written next to the WAV file). Default true.
# Without a [sipflow] backend, every recorded call also writes a lightweight
# {session_id}.jsonl (same schema as SipFlow export_jsonl) capturing the SIP
# messages of the call. It is uploaded together with the WAV when
# type = "http"|"s3", and powers the console "SIP flow" view/download.
# Set signaling = false to record WAV only, with no JSONL sidecar or upload.
# signaling = true

# Or configure per-proxy
[proxy.recording]
enabled = true
directions = ["inbound"]
auto_start = true
```

这些文件录音设置也适用于按需录音，单次通话的设置优先于服务器录音策略。显式设置 `samplerate`（8000–192000 Hz）时，输出重采样后的 16 位 PCM WAV；省略时保留按编码器选择的 WAV 格式。`ptime` 必须大于零，仅控制文件刷新间隔，不改变 RTP 打包间隔。`stereo_mode = "external_left"` 将外部用户放在立体声录音的左声道（`external_right` 为镜像，放在右声道）——按入中继上下文、呼叫方向（由 realm 推导）与外呼拓扑逐通话判定——无法区分（双方均为内部或均为外部）时分别回退主叫在左 / 主叫在右。这些设置不影响 SipFlow 报文采集（sipflow 录音在采集阶段交换 leg 实现 `stereo_mode`，导出结果一致）。

### 按呼叫形状决定（`[recording.scopes]`）

按呼叫类型决定是否录音，可以取代、也可以叠加在 `directions` / `caller_*` / `callee_*`
选择器之上：

```toml
[recording]
enabled = true

[recording.scopes]
whole_call = false                 # 所有呼叫，不分形状
extension_to_extension = true      # 两个本地用户之间的呼叫
three_way = true                   # 发展成会议的呼叫
cluster_child_leg = false          # 从集群对端收养的腿
agent_leg = true                   # （呼叫中心）坐席自己的腿
```

呼叫在建立时分类一次；加入会议时会重新判定。**已设置的最具体的 scope 直接生效**，
只有没有任何 scope 生效时才轮到上面的选择器——因此不含 `scopes` 的策略行为与从前完全一致。

- `extension_to_extension` 只收窄内部呼叫，对 `whole_call` 的其它呼叫不起作用。
- `three_way = false`：会议不录音。`three_way = true`：整场会议只录**一份**，由第一个
  自带录音的加入会话录制；其它参与者加入时结束自己的录音。
- `cluster_child_leg`：集群中，本节点为另一节点派发的呼叫接下的队列坐席腿。**每通呼叫只有一份
  全程录音，由拥有该呼叫的节点录制**：派发节点的全程录音器在运行时会在腿上说明，本节点就不再录它——
  既不产生第二份全程文件，呼叫中心版本也不在其上叠加坐席段。只有派发节点不录这通呼叫时，才按本节点
  自己的规则处理这条腿。`cluster_child_leg = true` 无论派发方是否录制都要求本节点录下自己这条腿；
  `false` 永不录。两端都需要本版本：来自旧版本派发节点的腿照旧按本节点规则录制。
- `agent_leg`（呼叫中心版本）：坐席的腿是否作为独立段录音。当本呼叫的全程自动录音已配置
  运行时让位（录音段绝不叠在全程录音之上）；一旦设置，它的优先级高于控制台的录音开关
  和 `cc.toml` 的默认值。

**注意：** `whole_call = true` 是显式的"全部录制"，它同样覆盖会议——会议随之遵循上面的
单文件规则。

### 策略从哪里来（单一解析器）

所有消费方——建计划的 dialplan、安装录音器的会话、会议 scope 检查、外呼回铃、CDR 上报——
都经同一个函数解析策略（`SipServerInner::effective_recording_policy`），一通呼叫只在
一份策略下录音。层次由低到高，上层只在设置了的字段上生效：

1. 配置文件（`[proxy.recording]`，否则顶层 `[recording]`）；
2. 控制台 **存储 → 录音** 设置——它改写 live 策略，整体取代第 1 层；
3. 呼叫的路由层——路由规则 / 中继 / 队列的 `recording` 块，逐字段合并。`scopes` 按 key
   合并，路由可以只翻一个 scope 而不必重述其余。

按请求的录音（RWI `record.start`、应用录音、呼叫中心坐席段）不在这条链的层次里：
它们在链解析出的策略之上另起自己的段。

控制台把五个已知 scope 渲染为三态开关（录制 / 跳过 / 继承），并保留文件里已有的其它
scope（插件自定义的）；未动 scope 区块的保存不会改写 `[recording.scopes]`。

### HTTP 录音上传

```toml
[recording]
enabled = true
auto_start = true
type = "http"
path = "./recordings"
url = "https://archive.example.com/recording"
# headers = { "Authorization" = "Bearer token" }
```

### S3 录音上传

```toml
[recording]
enabled = true
auto_start = true
type = "s3"
path = "./recordings"
vendor = "minio" # aws, gcp, azure, aliyun, tencent, minio, digitalocean
bucket = "recordings"
region = "us-east-1"
access_key = "MINIO_ACCESS_KEY"
secret_key = "MINIO_SECRET_KEY"
endpoint = "http://minio:9000"
root = "recordings"
```

使用 `[recording] type = "http"` 或 `type = "s3"` 时，CDR 可能在媒体上传结束前写入。上传成功后更新数据库中的 `recording_url`。本地 CDR JSON 在 `recordingUrl` 中保留本地录音路径，在 `recorder[]` 中保留录音器元数据。

### 按录音来源分发到不同桶（sources）

`type = "s3"` 时可通过 `[recording.sources.<source>]` 把不同来源的录音上传到不同的 S3 兼容桶。`<source>` 是规范化来源标签：`full`（整通）/ `ivr` / `agent`（坐席）/ `consult`（咨询转接）/ `ringing`（外呼回铃）/ `voicemail`（预留，当前留言走 `[voicemail.storage]`）/ `external`（自定义 `segment_type` 及 CSAT 等兜底来源）。

每个条目是**完全独立**的 S3 目标（自带 vendor/endpoint/密钥/前缀，不从主配置继承）。没有映射到的来源，以及条目构建失败的来源，上传到主 `[recording]` 配置的默认桶。每条录音实际命中的桶记录在 CDR `recorder[].extra.uploadUrl` 与 `recording_metadata_available` 事件的 `download_url` 中。

```toml
[recording]
type = "s3"
bucket = "default-recordings"     # 默认桶：未映射来源都进这里
endpoint = "http://minio:9000"
access_key = "..."
secret_key = "..."

[recording.sources.agent]         # 坐席录音 → 独立平台的 isc_sr 桶
bucket = "isc_sr"
endpoint = "https://v2-isc.example.com"
access_key = "..."
secret_key = "..."
root = "agent"                    # 可选：对象键前缀（独立于主 root）

[recording.sources.ivr]           # IVR 录音 → test1 桶
bucket = "test1"

[recording.sources.ringing]       # 外呼回铃段 → test2 桶
bucket = "test2"
```

说明：

- 仅 `type = "s3"` 时生效；`local`/`http` 模式配置 `sources` 会被忽略并记录告警。
- console 录音页下载/回放对每个桶分别预签名，无需额外配置。
- 上传失败的 `.upload_failed.*` 标记记录了来源标签，重试时仍写回各自的桶。
- 配置支持热更新（console 保存或重载配置后所有桶的 Storage 自动重建）。

### 视频通话录制（`[recording.video]`）

启用后，凡是 SDP 协商出 **H264** 视频 m-line 的通话（需
`video_policy = "pass_through"` 让视频留在媒体路径上），会在音频工件之外
**逐腿录制独立的 MP4 文件**：

- `{base}_caller.mp4` / `{base}_callee.mp4` —— 每条腿一个文件，内容恰为该
  腿发出的媒体（与立体声 WAV 的逐声道约定一致）。
- 录制从**第一个关键帧（IDR）**开始：通话中途启动录制会等待下一个自然 IDR
  （通常远小于一个 GOP，约 1–2 秒），丢弃 IDR 之前的帧，保证文件从首个
  采样起即可解码。
- MP4 文件与音频 WAV 走完全相同的生命周期：CDR `recorder[]` 分段（携带
  `media_kind = "video"`）、`recording_metadata_available` 事件、控制台
  通话详情页（逐腿视频播放器），以及上传钩子 —— S3/OSS/HTTP 上传按扩展名
  设置 `content-type: video/mp4`，按来源分桶（`[recording.sources.*]`）对
  伴生文件同样生效。
- 控制台回放端点支持 HTTP Range 流式播放
  （`GET /call-records/{id}/recording?segment={unique_id}`）。

范围说明：

- **音频仍在 WAV 工件中** —— MP4 仅含视频轨。这是刻意的生态约束：纯 Rust
  生态没有支持 Opus 的 MP4 封装器，也没有成熟的纯 Rust AAC 编码器，
  而 RustPBX 默认不引入新的 C 依赖。
- **仅协商 VP8 的通话**降级为纯音频 WAV（每次呼叫告警一次）。VP9/WebM
  属后续工作。
- 丢包只影响个别帧（解码器跳到下一个 IDR），不会损坏文件；视频抓包队列
  饱和时按计数丢弃，音频录制永不因视频而饥饿。

```toml
[recording]
enabled = true
type = "s3"
bucket = "recordings"

[recording.video]
enabled = true
codec = "h264"   # 目前仅支持 h264；VP8 通话回退纯音频
```

### 外呼回铃段录音（record_ringing）

`[recording].record_ringing = true` 启用系统管理的外呼回铃段：

- **每个外呼**（`call.originate`）在收到早期媒体（180/183）时自动开始一段 `segment_type = "ringing"` 的录音，不再要求请求携带 `record` 选项。
- **被接听后保留**回铃段（历史行为是接听即删除，仅未接通呼叫保留）：回铃段作为独立产物收尾——发 `record_stopped` / `recording_metadata_available`（`source = "ringing"`）、写入 CDR `recorder[]`，随后通话段照常启动。配合 `[recording.sources.ringing]` 可将回铃段单独送入专属桶。
- 未接通（拒接 / 超时 / 取消）行为不变：回铃段保留并上传。

```toml
[recording]
type = "s3"
bucket = "recordings"
record_ringing = true

[recording.sources.ringing]
bucket = "ringings"
```

未配置 `record_ringing`（默认 false）时行为与历史版本完全一致：仅携带 `record` 选项的外呼录制回铃，且接听后删除。

### 按需分段录音

每个媒体 leg 都带有录音捕获通道，任何通话都可以**通话中**随时开始/停止录音——即使 `[recording] enabled = false`、路由策略未命中也是如此。用于"只录 IVR 阶段"、"坐席接通后才录"等分阶段录音场景，无需开启整通话录音。

触发方式：

- IVR 节点 `record_start` / `record_stop`（见 IVR Step 协议文档）
- RWI `record.start` / `record.stop`（`call.originate` 也支持内联 `record`）
- Console / CTI HTTP API（`POST /calls/active/{session_id}/commands`、`POST /cc/calls/{call_id}/record`）
- 对话内 SIP INFO（`application/vnd.rustpbx+json`，`{"action": "record.start", "params": {...}}`）

自动生成的分段文件名为 `{path}/{root_session_id}_{seq}_{label}.wav`：

- `seq` — 本通通话内从 1 递增的录音序号；目标文件已存在时自动顺延（同一逻辑通话的不同 leg——如转接前后——共享根 session id）。
- `label` — 启动时解析：显式 `label` 参数 → 会话扩展 `resolved_agent_id` / `agent_id`（坐席接通后写入）→ 会话扩展 `ivr`（IVR 阶段写入）→ `segment_type`。

示例：来电在主 IVR 录一段、坐席接通后录一段 → `abc123_1_main-ivr.wav`、`abc123_2_1001.wav`。

每个完成的片段都会写入 CDR（`metadata.recording_segments`，每段含 `seq` / `label` / `segment_type` / `segment_id` / 起止时间）。上传成功后**每个片段各发一条** `recording_metadata_available` RWI/webhook 事件（`filename` / `download_url` / `file_size` 为该段独有，`extra` 在呼叫级元数据之外附带 `seq` / `label` / `segment_type`；一等字段 `source` 标注录音来源：`ivr`/`agent`/`consult`/`ringing`/`voicemail`/`full`/`external`）。通知契约是**每个录音产物恰好一条**——分段呼叫（如 IVR 段 + 坐席段）各自独立通知，不存在呼叫级汇总事件；`record_end` 已移除。上传配置与整通话录音一致（`type = "local"|"http"|"s3"`，失败写 `.upload_failed.*` 标记并后台重试）。

呼叫中心坐席段：cc.toml 支持

```toml
[recording]
record_on_agent_connect = true
```

开启后，坐席接通时 CC addon 自动启动一段 `segment_type = "agent"` 的录音（以坐席 id 作为 label）；坐席挂断但客户通话继续时（满意度调查、回 IVR）自动收段。已在录音中的会话（策略整通话录音或前一段未结束）不会被改动。

### SIP 信令 JSONL 伴随文件

使用 `[recording] enabled = true` 且**没有**配置 `[sipflow]` 后端（或使用 `force_file = true`）时，每通录音都会在 WAV 文件旁额外写入 SIP 信令伴随文件：

- 路径：`{path}/{session_id}.jsonl`（额外通话腿为 `{path}/{session_id}_{call_id}.jsonl`）。
- 格式：每行一个 JSON 对象，**与 SipFlow `export_jsonl` 的结构逐字节一致**：

```json
{"timestamp":1753000000123456,"seq":0,"leg":null,"msg_type":"Sip","src_addr":"192.168.1.10:5060","dst_addr":"","payload":"INVITE sip:1001@pbx SIP/2.0\r\n..."}
```

| 字段 | 类型 | 说明 |
|-------|------|-------------|
| `timestamp` | u64 | Unix 微秒时间戳 |
| `seq` | u64 | 采集序号 |
| `leg` | null / i32 | 媒体腿（SIP 消息为 null） |
| `msg_type` | string | 始终为 `"Sip"` |
| `src_addr` / `dst_addr` | string | 传输地址（按方向填入其中一侧） |
| `payload` | string | 完整 SIP 消息文本 |

- 上传：`type = "http"` 或 `type = "s3"` 时，JSONL 与 WAV 一起上传（同一存储路径）；仅在上传成功后删除本地文件。失败时写入同目录的 `.upload_failed.{filename}` 标记。
- 控制台：未配置 SipFlow 后端时，CDR 详情页的“SIP flow”查看/下载功能回退到该文件。
- 禁用：在 `[recording]` 中设置 `signaling = false`，完全跳过伴随文件及其上传，仅录制/上传 WAV。

## CDR（通话明细记录）

### 数据库 CDR（始终开启）

每通通话自动持久化到所配置数据库的 `rustpbx_call_records` 表。这是主要的 CDR 机制，无需额外配置；Web 控制台的“Call Records”页面从该表读取。

只要设置了 `database_url`（始终必填），就会写入通话记录。

### 可选 CDR 输出端（`[callrecord]`）

`[callrecord]` 节是**可选的**。它在始终开启的数据库持久化之外增加一个原始 CDR 输出端。如果只需要数据库 CDR（通常如此），可以完全省略该节。

`max_concurrent` 控制可同时运行的通话后 CDR 保存/上传/钩子任务数，默认为 `64`；小于 `1` 的值会被限制为 `1`。

### 数据库

将 CDR JSON 写入单独的数据库表（默认 `call_records`）。

```toml
[callrecord]
type = "database"
# database_url = "sqlite://cdr.sqlite3"     # Optional: separate database
# table_name = "call_records"               # Optional: custom table name
max_concurrent = 64
```

### 可选存储类型

以下示例均为**可选**的附加输出。不论是否使用，上述数据库 CDR 都保持启用。

### 本地文件系统

```toml
[callrecord]
type = "local"
root = "./cdr_archive"
max_concurrent = 64
```

### S3 兼容对象存储

将 CDR JSON 上传到 AWS S3、MinIO、DigitalOcean Spaces 等。

```toml
[callrecord]
type = "s3"
vendor = "minio" # aws, gcp, azure, digitalocean, etc.
bucket = "my-recordings"
region = "us-east-1"
# S3 Credentials
access_key = "MINIO_ACCESS_KEY"
secret_key = "MINIO_SECRET_KEY"
endpoint = "http://minio:9000" # needed for non-AWS
root = "/daily-records"
max_concurrent = 64

# Deprecated and ignored. Recording media upload is configured by [recording].
with_media = true
keep_media_copy = false
```

### HTTP Webhook

将 CDR JSON 发送到指定端点。

```toml
[callrecord]
type = "http"
url = "http://my-crm/cdr-hook"
max_concurrent = 64

# Deprecated and ignored. Recording media upload is configured by [recording].
with_media = true
keep_media_copy = false
```

HTTP CDR 投递使用 `multipart/form-data`，字段名为 `calllog.json`。录音媒体由 `[recording] type = "http"` 单独投递。
