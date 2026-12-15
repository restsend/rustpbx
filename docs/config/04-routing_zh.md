# 路由

> 译文说明：代码、配置及注释原样保留；字段和功能状态按英文原文翻译。

路由决定如何处理呼叫。

## 静态路由（`[[proxy.routes]]`）

在 TOML 中定义。按 `priority` 从高到低求值；同一优先级内，目的号码前缀（`"to.user_prefix"`）更长的先；
再按定义顺序。**第一条匹配的规则决定呼叫**。

```toml
[[proxy.routes]]
name = "Internal Calls"
priority = 100
direction = "any" # inbound, outbound, any

# Match Conditions (Regex supported)
[proxy.routes.match]
"to.user" = "^10[0-9]{2}$"
# "from.host" = "internal.net"
# "header.X-My-Header" = "secret"

# Optional Rewrites
[proxy.routes.rewrite]
"to.host" = "127.0.0.1"

# Action fields are flattened into the route:
# action = "forward"
# dest = "trunk-name"
# select = "sequential"
```

### 路由规则字段

| 字段 | 类型 | 默认值 | 说明 |
|-------|------|---------|-------------|
| `name` | string | 必填 | 路由名称 |
| `description` | string | `""` | 可选描述 |
| `priority` | int | `0` | 求值顺序（越高越先） |
| `source_trunks` | [string] | `[]` | 仅匹配来自这些中继名称的呼叫 |
| `source_trunk_ids` | [int] | `[]` | 仅匹配来自这些中继 ID 的呼叫 |
| `match` | table | 必填 | 匹配条件（SIP 字段上的正则表达式） |
| `rewrite` | table | 无 | 可选的 SIP 头/用户/主机改写 |
| `codecs` | [string] | `[]` | 限制此路由允许使用的编解码器 |
| `disable_ice_servers` | bool | `false` | 对此路由禁用 ICE |
| `policy` | string | 无 | 计费策略引用 |
| `disabled` | bool | `false` | 禁用路由而不删除它 |
| *平铺的动作字段* | — | — | 见下面的 RouteAction |

### 匹配条件

`[proxy.routes.match]` 下的键。第一条匹配的规则决定呼叫——匹配到的规则中继失败时，**不会**落到后面的规则。

| 键 | 匹配对象 | 值 |
|----|----------|-----|
| `"to.user"` | 被叫用户（被拨号码） | 正则；不含正则字符的字符串按精确匹配 |
| `"to.user_prefix"` | 被叫用户 | **字面前缀**，不是正则（`"+86"` 在这里是前缀；作为 `"to.user"` 模式则是正则错误） |
| `"from.user"` / `"from.host"` | 主叫用户 / 主机 | 正则 |
| `"to.host"` / `"to.port"` | 被叫主机 / 端口 | 正则 |
| `"request_uri.user"` / `"request_uri.host"` / `"request_uri.port"` | Request-URI 各部分 | 正则 |
| `"header.<Name>"` | INVITE 上的该 SIP 头 | 正则；头不存在则规则不匹配 |

`"to.user_prefix"` 用来写号码计划与最低成本路由表：成千上万条嵌套前缀的规则，每条只是一次字符串比较。
**同一优先级内按前缀长度定序**——无论规则以什么顺序书写或存储，`1380` 都先于 `138` 被尝试——而显式的
`priority` 可以覆盖这一点。特异性只在前后缀规则之间有定义：无前缀的规则相对同侪保持原位，排在同优先级的
前缀规则之后；正则 `"to.user"` 视为"无前缀"——所以在同一优先级混用正则与前缀规则时，用 priority 把意图写明。

前缀之后的部分作为改写用的捕获组 1（组 0 是整个号码），因此用普通的改写规则即可剥掉或替换前缀：

```toml
[[proxy.routes]]
name = "Outside line"
priority = 100
[proxy.routes.match]
"to.user_prefix" = "9"
[proxy.routes.rewrite]
"to.user" = "{1}"        # 913800123456 → 13800123456
```

空前缀匹配所有号码。在数据库里（控制台路由页）同一个键以 `to_user_prefix` 存在该路由的匹配过滤器中；键里的
`_`、`-`、`.` 读法相同。

### RouteAction 字段

直接平铺在路由内（不嵌套在 `[proxy.routes.action]` 下）。

| 字段 | 类型 | 默认值 | 说明 |
|-------|------|---------|-------------|
| `action` | string | `""` | `forward`、`reject`、`queue`、`app`，或省略以进行本地处理 |
| `dest` | string | 无 | 目标中继或 SIP URI（用于 `forward`） |
| `select` | string | `"rr"` | 目标选择：`"rr"`（轮询）、`"sequential"`、`"parallel"` |
| `hash_key` | string | 无 | 用于目标选择的一致性哈希键 |
| `reject` | table | 无 | `reject` 动作的拒绝设置，例如 `{ code = 486, reason = "Busy Here" }`：SIP 状态码和可选的原因短语。未设置时以 `403` 拒绝 |
| `queue` | string | 无 | `queue` 动作的队列名称 |
| `app` | string | 无 | 应用名称（例如 `"ivr"`） |
| `app_params` | table | 无 | 应用专属参数（JSON） |
| `auto_answer` | bool | `true` | 路由到应用之前自动接听 |
| `busy_wait` | table | 无 | forward 路由的忙时等待（camp-on）策略，见下文 |

### 转发示例

将指定前缀转发到中继。

```toml
[[proxy.routes]]
name = "Outbound US"
priority = 10

[proxy.routes.match]
"to.user" = "^1[2-9][0-9]{9}$"

# Route action fields are flattened:
action = "forward"
dest = "provider-trunk" # Name of a defined trunk
select = "sequential"
```

### 队列路由

将呼叫送入队列。

```toml
[[proxy.routes]]
name = "Support Line"

[proxy.routes.match]
"to.user" = "support"

# Route action fields are flattened:
action = "queue"
queue = "support-queue" # Name of queue config
```

### 忙时等待路由（camp-on）

未配置 `dest` 的 forward 路由指向本域分机时，将直接拨打分机的注册联系人。
为该路由添加 `[busy_wait]` 表即可启用忙时等待：当分机以 **486 Busy** 拒接时，
主叫被保持（183 早媒体循环播放等待音），并每隔 `retry_interval_secs` 重拨一次
分机。分机空闲后呼叫自动接通；超过 `max_wait_secs` 后主叫被 486 拒接
（先播放 `[proxy.audio_profile]` 配置的忙音，例如中文语音
`sounds/failure-busy-zh.wav`）。

```toml
[[proxy.routes]]
name = "busy-wait-1001"
priority = 10

[proxy.routes.match]
"to.user" = "1001"

[proxy.routes.busy_wait]
enabled = true            # 默认 true；设为 false 可保留配置但停用
max_wait_secs = 60        # 总等待时长；0 表示一直等待
retry_interval_secs = 5   # 重拨间隔（最小 1 秒）
hold_audio = "sounds/phone-calling.wav"  # 可选；默认保持音
```

说明：
- 仅 **486 Busy** 触发等待；其他失败（不在线/无人接听）仍按各自失败提示音立即拒接。
- 等待期间出现非忙失败（分机注销、错误等）会终止等待并按该状态拒接。
- 主叫在等待期间挂机，会话立即结束（停止重拨，不残留状态）。

### 路由的导入与导出（控制台）

路由页可以把全部路由导出为 CSV，再导回来。CSV 的一行就是一条路由的表格形式：

- **只写表头里有的列，别的一概不动。** 只有 `name` 和 `to_user_prefix` 两列的表格，恰好只改这些指定路由的
  这两个字段。导出带着全部列，所以导出再导入不改变任何内容（只有路由的备注没有对应的列）。
- `name` 是键：名称已存在的行更新该路由，否则新建。
- 列内以单元格为准：空单元格清空该值。
- 导入是全有或全无——只要有一行有错就什么都不写。控制台会先检查文件并报告将要发生的
  事情，包括导入的路由参与的前缀包含关系。

列：`name`（必填）、`description`、`owner`、`direction`（`inbound` | `outbound`）、`priority`、
`active`（`true` | `false`）、`to_user_prefix`、`to_user`、`from_user`、`from_host`、`to_host`、
`request_uri_user`、`header.<Name>`、`source_trunk`、`target_type`（`sip_trunk` | `queue` |
`voicemail` | `ivr` | `realtime`）、`trunks`（`name` 或 `name:weight`，用 `|` 分隔）、`select`
（`roundrobin` | `weighted` | `hash`）、`hash_key`、`target`（队列、语音信箱、IVR 或实时目的地）、
`rewrite_to_user`、`rewrite_from_user`、`rewrite_to_host`、`rewrite_from_host`、
`rewrite_request_uri_user`、`rewrite_request_uri_host`、`rewrite_header.<Name>`。单个文件最多
20,000 行。

脚本可以直接调同样的端点：`GET <api_prefix>/routing/export.csv`，以及
`POST <api_prefix>/routing/import`，正文 `{"csv": "<文本>", "dry_run": true}`
（写 `false` 才真正写入）。导入后要重新加载路由。

### 前缀包含关系

按被叫号码前缀的路由会嵌套——`138` 包含 `1380`——路由页列出全都生效的前缀路由之间的每一条包含
关系（`GET <api_prefix>/routing/containment`；加 `?prefix=138&priority=100` 可纳入一个草稿）。
同一优先级内更长的前缀先匹配（*最长前缀优先*）。**更高**优先级上的宽前缀会先于嵌套的规则匹配，并接走它的
全部呼叫：这条窄规则*永远不会匹配*，路由栈会就此告警。带有其它条件（来源中继、主叫、头）的宽规则，只在
那些条件成立时接走窄规则的呼叫。两条规则前缀与优先级都相同时：先存入的（id 较小的）先匹配。
快速创建表单在保存前会拿草稿的前缀与已存路由核对。

## HTTP 动态路由器（`proxy.http_router`）

针对每通呼叫向外部服务请求路由指令。

HTTP Router 的管理和测试位于 **Web Console** 的 **Settings > Proxy Settings**。“Test router”按钮向你的服务发送一个 INVITE 示例载荷，以确认它返回有效的路由 JSON。

```toml
[proxy.http_router]
url = "http://route-engine/decision"
timeout_ms = 500
fallback_to_static = true # If HTTP fails, use static routes
headers = { "X-Api-Key" = "secret" }
```

### 协议详情

**请求载荷（JSON POST）：**

```json
{
  "call_id": "...",
  "from": "sip:alice@...",
  "to": "sip:bob@...",
  "source_addr": "1.2.3.4:5060",
  "direction": "internal",
  "method": "INVITE",
  "uri": "sip:1001@example.com",
  "headers": {
    "User-Agent": "Linphone/...",
    "X-Custom-Info": "..."
  },
  "body": ""
}
```

**响应载荷（JSON）：**

| 字段 | 类型 | 说明 |
|-------|------|-------------|
| `action` | string | `forward`、`reject`、`abort`、`not_handled`、`spam` |
| `targets` | [string] | SIP URI 列表（`forward` 时必填） |
| `strategy` | string | `sequential` 或 `parallel`（默认 `sequential`） |
| `status` | int | SIP 状态码（用于 `reject`、`abort`，默认 `403`） |
| `reason` | string | 原因短语（用于 `reject`、`abort`、`spam`） |
| `record` | bool | 是否录制本通通话 |
| `timeout` | int | 最大通话时长，单位为秒（默认 3600） |
| `max_ring_time` | int | 呼叫建立/回铃阶段的最大振铃时长，单位为秒。`0` 或未设置表示禁用振铃超时（一直振铃直到接听或取消）。不对数值进行钳制。覆盖全局 `[proxy] max_ring_time` 以及路由/中继设置 |
| `rtp_timeout` | int | 每个方向的 RTP 超时，单位为秒；任一方向在此时间内未收到音频则终止通话。覆盖代理级 `rtp_timeout`。设为 `0` 禁用（默认使用代理配置，30 秒） |
| `media_proxy` | string | 媒体代理模式：`auto`、`all`、`none`、`nat` |
| `headers` | object | 添加到出站 INVITE 的自定义 SIP 头（键值对） |
| `caller` | string | 覆盖被叫腿的主叫（From 头）。接受完整 SIP URI（`sip:88888888@pbx.example.com`）、`user@host` 简写，或使用主叫 Realm 补全的纯用户名。省略时保留已认证主叫。无法解析的值会使通话以 `500 Server Internal Error` 失败 |
| `with_original_headers` | bool | 按路由覆盖原始头透传策略：`true` 将原 INVITE 的自定义头转发到被叫腿（等价于 `header_passthrough.mode = "all"`）；`false` 不转发。省略时按内部/中继目标决定：内部目标转发所有自定义头，外部中继按 `header_passthrough` 配置转发（默认不转发）。核心 SIP 头（`Via`/`From`/`To`/`Call-ID`/`CSeq`/`Contact`/…）始终不转发 |
| `extensions` | object | 存储在拨号计划中的自定义键值对（可用于 CDR） |

### Python 示例（Flask）

```python
from flask import Flask, request, jsonify

app = Flask(__name__)

@app.route("/decision", methods=["POST"])
def route_call():
    data = request.json
    call_to = data.get("to", "")
    
    # Custom business logic: route 1xxx to internal extensions
    if "sip:1" in call_to:
        return jsonify({
            "action": "forward",
            "targets": [call_to.replace("sip:", "sip:ext_")],
            "strategy": "sequential",
            "record": True,
            "media_proxy": "all",  # Force media proxy
            "headers": {
                "X-Custom-Info": "Routed-By-Python"
            },
            "extensions": {
                "account_id": "ACC123",
                "customer_tier": "gold"
            }
        })
    
    # Reject everything else
    return jsonify({
        "action": "reject",
        "status": 403,
        "reason": "Forbidden"
    })

if __name__ == "__main__":
    app.run(port=5000)
```
