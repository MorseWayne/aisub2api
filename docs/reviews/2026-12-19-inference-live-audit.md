# 推理引擎复审与真实上游验收

> 本文保留当时的实测结果。后续变更、修复结果及当前升级要求见[最终验收记录](2026-12-19-inference-final-validation.md)。

**结论为暂缓发布。** ChatGPT 主路径可用。额外故障注入发现凭据切换、发送次数和工具交付仍然可能出错。已退役的推理入口没有重新出现，但新模块还会在计划绑定、响应校验或请求结算后作出互不一致的决定。

2026-12-19，Linux，工作树基于 `59127fd`，包含未提交及新增源码。实测对象为 `aisub2api 6.0.17`，Release SHA-256 为 `de69149faf8f95332b8b9e48648e88695f0cea3a6802005e364a2161a1cb01a0`，与[上一轮报告](2026-12-19-inference-engine.md)一致。本次复审未修改被测业务代码、个人配置或现有服务。下文 JSON 编号从 1 开始。脱敏证据和离线校验脚本在本地 `target/verification/inference-live-audit-2026-12-19.zip`。

## 一、发布阻断项

### P0　旧请求存活时，新请求沿用已替换的账号

在隔离实例用合成凭据 A 启动，挂起一条生成请求，将临时凭据换为账号 B，再调用临时实例的重载接口。重载返回 200。随后发出的新请求仍携带 A。放行旧请求，再发一条仍使用 A。直到第二次重载才使用 B。独立重复 4 轮，每轮均为 `A → A → A → B`。见 `rotation-repeated.json`。实验没有切换真实用户账号。

[Grant::for_dir](../../crates/aisub2api-providers/src/chatgpt/auth.rs#L89) 按目录复用仍存活的对象，命中时跳过磁盘读取。[get_existing_token](../../crates/aisub2api-providers/src/chatgpt/auth.rs#L325) 对未过期令牌直接返回。[计划所有者校验](../../crates/aisub2api-engine/src/lib.rs#L244) 检查的仍是同一个旧对象。影响是新请求可能交给已退役的账号。配置代际检查不能单独解决凭据代际问题。

**验收要求**　在目录级同步下读取实际凭据版本，给每次绑定固定账号和版本。重载后新请求只能使用 B 或明确失败。覆盖换账号、删除凭据、同账号刷新和旧请求延迟 401，且旧实例不能覆盖或删除新记录。

### P0　生成重放仍能绕过次数上限或许可条件

- 同源 307 携带 `x-should-retry: false`，且 `max_attempts=1`。OpenAI Chat、Anthropic Messages、ChatGPT SSE 三条路径的模拟上游都收到了两次相同正文的 POST。三条观测记录的 `upstream_attempts` 全是 1。见 `extra.json` 1–3。[HTTP 发送边界](../../crates/aisub2api-providers/src/http.rs#L253) 在客户端自动跟随后才拿到最终响应。[ChatGPT 重定向策略](../../crates/aisub2api-providers/src/chatgpt.rs#L3168) 仍允许同源跟随。
- 两次预算、没有明确重试许可，直接 HTTP 500 和 504 都只发一次。上游 HTTP 200 先发 `response.created`，再发带相同状态的 `error` 和 `server_error`，两条 SSE 路径各发两次，最终用第二次成功覆盖第一次错误。显式禁止重试的 SSE 对照仅发一次。见 `secondary.json` 1–12。[错误分类](../../crates/aisub2api-providers/src/responses/errors.rs#L54) 把普通服务端错误和明确过载合为一类，[启动恢复](../../crates/aisub2api-providers/src/chatgpt/sse_recovery.rs#L135) 和 [HTTP 策略](../../crates/aisub2api-engine/src/retry.rs#L100) 对同一状态使用不同重放条件。

这里证明的是模拟上游收到第二次提交。没有证据表明真实服务已重复计费。**验收要求**是生成客户端禁止自动重放，所有重新提交都由引擎根据同一证据裁决和计数。保留明确拒绝、明确许可和预算耗尽的正反对照。

### P0　工具调用在校验与客户端输出之间发生合并

给模拟 Chat 上游的两个调用设置不同 ID，索引分别为 0 和 4294967296，每个参数都是合法的 `{"x":1}`。原生 Chat 保留两项。转为 Messages SSE 时只剩一个 ID，参数变成 `{"x":1}{"x":1}`，同时发出了 `tool_use` 与 `message_stop`。见 `extra.json` 4–5。极大索引是边界注入，未在真实账号上观察到。

[Chat 状态机](../../crates/aisub2api-protocol/src/lifecycle/chat.rs#L54) 使用 64 位键。[转换器](../../crates/aisub2api-protocol/src/chat_to_messages.rs#L379) 截成 32 位并[再次累加参数](../../crates/aisub2api-protocol/src/chat_to_messages.rs#L166)。应让投影直接消费校验过的调用对象，保证全程身份一致。无法表示的索引须在交付前拒绝。任何失败都不能发出可执行成功终态。

## 二、仍有分歧的责任边界

| 等级 | 实验结果 | 修改与验收方向 |
|---|---|---|
| P1 | 目录只允许 low、high。显式 max 被本地拒绝，Messages 的 `metadata.intent=deep_think` 却发出了 max。见 `policy.json` 1–4 | [计划校验](../../crates/aisub2api-engine/src/lib.rs#L224)在[适配器意图转换](../../crates/aisub2api-providers/src/chatgpt.rs#L2377)之前执行。将显式值、默认值、意图和别名统一解析，再检查最终有效档位 |
| P1 | 合成 Copilot 目录只提供 Responses。Messages 传入 256，出站上限消失且没有限制提示。Chat 的同值被保留。另两种端点保留原值。见 `policy.json` 5–10 | [Copilot 转换器](../../crates/aisub2api-providers/src/copilot/mod.rs#L311)删除上限，[提示条件](../../crates/aisub2api-server/src/routes.rs#L435)只识别 ChatGPT。依据所选端点确定是否能执行限制，统一转发、提示或拒绝 |
| P1 | 外层 completed、消息项 incomplete 仍映射为 Chat stop 和 Messages end_turn。没有 output 且无可恢复内容时也可产生空成功。见 `extra.json` 16–27、34–39 | [项目核对](../../crates/aisub2api-protocol/src/lifecycle/items.rs#L49)只对函数执行严格状态检查。[终态核对](../../crates/aisub2api-protocol/src/lifecycle/items.rs#L233)需要区分合法空数组、缺失输出和与外层冲突的项目 |
| P1 | 同一推理摘要，Messages JSON 为 `VIEW-MORE`，流式只有 `VIEW`。两次工具按索引 1、0 到达，终态为 0、1，两种转换协议的 JSON 按 a、b 排列，流式按 b、a。见 `extra.json` 28–33、46–51 | [Messages 推理收尾](../../crates/aisub2api-protocol/src/responses.rs#L1067)与[完整文档投影](../../crates/aisub2api-protocol/src/document.rs#L42)处理不同。[Chat 工具序号](../../crates/aisub2api-protocol/src/chat_tools.rs#L95)依据到达顺序。应共享最终项目顺序、已发长度和剩余后缀 |
| P1 | 可信续传开启。首帧前断开，原会话随后三轮都是 busy，独立对照能连续两次续传。见 `stuck.json` | [占用会话](../../crates/aisub2api-providers/src/chatgpt/transport.rs#L296)早于[等待首帧](../../crates/aisub2api-providers/src/chatgpt/transport.rs#L988)，取消等待时没有释放该标记。需要覆盖从占用开始到交付结束的取消清理 |
| P1 | 隔离源码副本调用实际会话清理代码。2,048 个互异会话都因带 phase 放弃续传。清理后活跃和前缀均为 0，代际表仍为 2,048 项。见 `generation.txt` | [代际表](../../crates/aisub2api-providers/src/chatgpt/transport.rs#L531)只增不清，[过期清理](../../crates/aisub2api-providers/src/chatgpt/transport.rs#L535)仅清前缀。无在途所有者及有效基线时回收代际键，继续防止旧请求发布 |
| P2 | 2048 字节非流式预算下，40 字符以一帧送达时三入口都成功，拆成 40 帧时全部 502。见 `secondary.json` 29–34 | [累计输入帧](../../crates/aisub2api-engine/src/execution.rs#L158)发生在[丢弃中间帧](../../crates/aisub2api-engine/src/execution.rs#L193)之前。应分开限制传输量、实际保留量和最终文档，或明确对外声明累计输入预算 |
| P2 | 模拟 OpenAI Responses 忽略 JSON 偏好返回 SSE，两个转换入口都按 JSON 解码而失败。反方向的完整 JSON 转客户端流式成功。见 `secondary.json` 13–24 | [接收分支](../../crates/aisub2api-providers/src/openai.rs#L411)仅单向识别响应格式。可依据实际媒体类型解码，或把不符合协商的格式作为独立协议错误 |

## 三、真实上游结果

所有真实推理均使用单独的临时目录、回环端口、合成内容和 `max_attempts=1`。ChatGPT 使用已有的未过期访问授权，未复制刷新凭据。测试自行构造工具结果，没有执行用户工具。未改写个人令牌或生产配置。只在隔离诊断轮次提取请求和输出形状，目录随测试进程清理。证据包仅保留脱敏观察值。

| 项目 | 已验证结果 |
|---|---|
| 请求和结算 | 71 次 ChatGPT 推理，70 次正常完成，1 次在收到 `response.created` 后主动断开，记录一次 `client_disconnected`，后续请求成功。32 次 SSE，39 次 WebSocket。49 次 Full，22 次 Lite。每次观测均记录 1 次尝试。计量结果不能独立证明所有物理发送次数 |
| 模型与路由 | 实时目录 9 个模型全部成功调用。default、reasoning、opus、sonnet、haiku 五个别名均成功。目录外的 gpt-5.6-sol 和 gpt-5.6-terra 可通过本机别名调用 |
| 交付矩阵 | gpt-6.3-astra 和 gpt-6-luna 各覆盖三个入口的 JSON 与流式文本。12 组强制函数调用逐项核对名称、ID 和参数。其中 6 组回传随机值并验证第二轮回答 |
| 其他能力 | 三入口结构化输出均能解析为目标对象，三个图片用例均识别合成色块。Ultra、persistent、adaptive 请求成功。两个相同的并发请求都有完整答案和独立结算 |
| 真实客户端 | Codex CLI 0.179.0、Claude Code 2.1.353 各完成一轮。OpenAI Python 2.24.0 的 Responses JSON 和流式均通过。4 次计入上述 71 次 |
| 未验证范围 | Copilot 使用本项目已有授权进行令牌交换，HTTP 403，未进入模型推理，未重新登录。没有独立的 OpenAI、Anthropic API Key 路由或其他真实网关配置。真实 Claude Code 走的是 ChatGPT 上游。未主动制造真实 401、限流或付费故障 |

### 可信续传的实测限制

39 次 WebSocket 请求里有 20 次复用了连接。启用可信续传的两批实验覆盖 11 次 WebSocket 请求，包含 5 次未编辑的连续追问或工具结果回传，以及 1 次编辑历史对照。实际增量命中为 0。对 6 次请求另行核对了出站形状，`previous_response_id` 均缺席。普通历史由 1 项增至 3 项，Lite 历史由 3 项增至 5 项，工具历史由 1 项增至 3 项。

真实消息带有 `phase`，内容项带 `logprobs`，函数项还有白名单外的属性。[精确历史匹配](../../crates/aisub2api-providers/src/chatgpt/transport.rs#L826)会拒绝这些前缀。全量回退避免了错误续传，应继续保留。需要修正的是[无条件写为 true 的缓存日志](../../crates/aisub2api-providers/src/chatgpt/transport.rs#L1389)和无效状态的回收。未证明真实后端可在这些会话上节约传输量。

## 四、旧架构与验证边界

检查了 [HTTP 分发](../../crates/aisub2api-server/src/routes.rs#L242)、[执行计划](../../crates/aisub2api-engine/src/lib.rs#L85)、四个 Provider 实现、[响应生命周期](../../crates/aisub2api-protocol/src/lifecycle.rs#L47)、[请求结算](../../crates/aisub2api-server/src/routes.rs#L1639)与 TUI 探测。未发现旧生成请求合并、跟随者广播、Copilot 自动换小模型、工具结果合并、固定历史裁剪、独立的旧 Responses 入口重新接入生产路径。仍存在的设计问题是二次决策和状态所有权分散，上述实验给出了可观察的后果。

工作区常规测试 740 项通过，隔离升级回滚 1 项通过。格式、严格 Clippy、Release 构建、差异检查、16 组仓库回环和上一轮 219 条记录的原验收断言均通过。本轮新增 113 条模拟请求记录，并独立测试了 4 轮凭据切换、首帧前取消、会话代际清理。故障注入用于验证代理对特定输入的处理，不代表线上发生率。

建议先解决凭据归属、物理发送和工具身份，再统一校验与投影、配置策略、会话清理及预算。修复后应将本次失败样例反转为仓库回归断言，再对修复产物执行真实验证。
