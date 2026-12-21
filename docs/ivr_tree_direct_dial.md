# Tree 模式 IVR：问候期并行直拨 + 分机收号位数策略

Tree 模式（`ivr_mode = "tree"`，TOML 菜单树）内置两类交互能力：

1. **问候期并行直拨**：菜单欢迎语还在播放时，用户按下**非菜单键**数字 →
   立即打断欢迎语并执行该菜单的 `unknown_key_action`（通常是
   `collect_extension` 收分机号）。菜单键仍然优先：按已映射的键直接插断并
   执行对应动作。
2. **可配置位数策略**：`collect_extension` 通过 `min_digits` / `max_digits`
   组合表达「必须 N 位」或「a..=N 位」，并支持可配终止键、可选无效提示 +
   重试。

> Step 模式（`ivr_mode = "step"`）由外部 Provider 自行决定 DTMF 处理；本页
> 所述行为仅针对 Tree 模式状态机。

## 1. 最小示例

完整可解析示例见 `examples/ivr/direct_dial_menu.toml`。

```toml
[ivr]
name = "direct-dial"

[ivr.root]
greeting = "config/prompts/welcome.wav"
timeout_ms = 6000
timeout_action = { type = "repeat" }
max_retries_action = { type = "hangup" }

# 未匹配菜单键的数字 → 分机收号（问候语播放期间也会立即进入）
[ivr.root.unknown_key_action]
type = "collect_extension"
prompt = "config/prompts/enter_extension.wav"
min_digits = 4
max_digits = 4
inter_digit_timeout_ms = 5000
invalid_prompt = "config/prompts/invalid_extension.wav"
max_attempts = 2

[[ivr.root.entries]]
key = "2"
label = "Support queue"
action = { type = "queue", target = "support" }

[[ivr.root.entries]]
key = "0"
label = "Voicemail"
action = { type = "voicemail", target = "1003" }
```

## 2. 位数策略（`min_digits` / `max_digits`）

统一判定规则：收号在「收满 `max_digits` / 按终止键 / 位间超时」时结束，
**已收位数满足 `min_digits <= len <= max_digits` 则转接，否则视为无效**。

| 配置 | 语义 | 收满 max | 按终止键 / 位间超时 | 不足 min |
|---|---|---|---|---|
| `min=4, max=4` | 必须 4 位（`Min(4) && Max(4)`） | 立即转接 | 不足 4 → 无效 | 回菜单/重试 |
| `min=2, max=4` | 2~4 位（`Min(2) && Max(4)`） | 立即转接 | 已收 2~3 位 → **提交转接**（超时也算） | 回菜单/重试 |
| 只写 `max=4` | 1~4 位（`Max(4)`，min 默认 1） | 立即转接 | 已收 1~3 位 → 提交转接 | — |
| 只写 `min=4` | 必须 4 位（max 默认 = min） | 立即转接 | 不足 4 → 无效 | 回菜单/重试 |
| 都不写 | 沿用旧默认 3~4 | — | 同 `min=2,max=4` 语义 | — |

校验规则（加载/`validate()` 时报错）：`min_digits >= 1`、
`max_digits >= min_digits`、`max_digits <= 16`。

`collect_extension` 字段：

| 字段 | 默认 | 说明 |
|---|---|---|
| `prompt` | 必填 | 收号提示音（也支持 `prompt_text` / `prompt_voice` 走 TTS） |
| `min_digits` / `max_digits` | 都不写 → 3/4 | 见上表 |
| `end_key` | `"#"` | 提前结束收号的终止键（取首个字符）；写空串 `""` 禁用终止键（此时 `#` 会被当作普通按键收进号码） |
| `inter_digit_timeout_ms` | 3000 | 位间超时；也用于推导整体收号超时 |
| `invalid_prompt` / `invalid_text` / `invalid_voice` | 无 | 收号无效时先播的提示音 |
| `max_attempts` | 1 | 收号总尝试次数（含第一次）；`>1` 时无效后播 `invalid_prompt` 并重新收号；超过次数回菜单重播欢迎语 |

**0 位输入**（一位都没按就超时）始终直接回菜单，不触发无效重试。

## 3. 问候期并行直拨

| 时机 / 按键 | 行为 |
|---|---|
| 欢迎语播放中，按菜单映射键（如 `2`） | 打断欢迎语，立即执行该键动作（原有行为不变） |
| 欢迎语播放中，按非映射键（如 `1`） | 打断欢迎语，把该数字作为首位进入 `unknown_key_action`（通常是收分机号）；后续数字按上一节策略收号 |
| 欢迎语播完（等待按键），按菜单键 | 执行对应动作 |
| 欢迎语播完，按非映射键且配置了 `unknown_key_action` | 进入收号，首位数字有效 |
| 未配置 `unknown_key_action` 的菜单 | 问候期非映射键仍被忽略（旧行为） |

菜单未配置 `unknown_key_action` 时行为与历史完全一致；内置 `post_call_csat` /
`check_voicemail`（空问候 + `timeout_ms = None`）不受影响。

## 4. 限制与建议

- **菜单键开头的分机号无法直拨**：首位数字若命中菜单键会被优先当作菜单动作。
  例如菜单用了 `2`/`0`，则 `2xxx`/`0xxx` 分机不能走直拨；`1xxx` 不受影响。
- **固定 4 位分机建议使用 `min_digits = 4, max_digits = 4`**：范围策略
  （如 `min=2, max=4`）下，用户只按 2 位就停顿也会按超时提交（这是业界
  FreeSWITCH/Cisco/Avaya 的通用语义），可能转接到不存在的短号。
- **号码模式/存在性校验**（如仅允许 `^1\d{3}$` 或已注册分机）暂未内置，
  列为后续项；需要时可在后续以 `pattern` 字段扩展。
- `min=max=1` 时未匹配键会直接转接该单数字分机，请确认与菜单键无冲突。

## 5. 与业界实现对照

| 平台 | 对应机制 |
|---|---|
| FreeSWITCH `play_and_get_digits(min_digits max_digits … timeout terminator …)` | min/max + 位间超时 + 终止键，超时已收 `>=min` 即提交 |
| Cisco CVP / Avaya "Collect Digits" | Min/Max Digits + Digit Timeout + Termination Digit + timeout-on-incomplete |
| Twilio Studio Gather | `numDigits`（定长）+ `finishOnKey` + `timeout` |
| Asterisk `Read(maxdigits)` + dialplan 模式 `_1XXX` | 定长靠模式匹配，收满立即匹配 |

本实现与上述语义一致：`min == max` 即定长模式，`min < max` 为范围模式，
终止键/超时后按 `[min, max]` 统一判定。

## 6. IVR Editor（Console 可视化编辑器）

Tree 编辑器的 **Menu → Settings → Direct Extension Dial** 卡片已同步上述字段
（`min_digits` / `max_digits` / `inter_digit_timeout_ms` / `end_key` /
`max_attempts` / `prompt` / `invalid_prompt`），留空的可选字段保存时会被移除
并按默认值推导；菜单键的动作类型 `collect_extension` 也提供同样字段。

![IVR Editor Direct Extension Dial](screenshots/ivr_editor_direct_dial.png)

手工验证（Suite 截图）：在 Console 新建 tree IVR → Root Menu → Settings →
勾选 Enable → 填 `min=4,max=4,timeout=5000,end_key=*,max_attempts=2,prompt,
invalid_prompt` → Save（Saved）→ Validate（仅空菜单 warning，无字段错误）；
保存后的 `current_data.root.unknown_key_action` 保留全部新字段。
