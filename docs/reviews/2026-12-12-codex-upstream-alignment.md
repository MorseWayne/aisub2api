# 2026-12-12 Codex 协议适配

本轮在 aisub2api 6.0.16（`4d35a5c101544195cdd50809bb6f30a7972978e2`）上审查了 1,212 个上游提交涉及的 4,517 个文件，重点核对模型、请求构造、流式传输和错误处理。审查从上次记录的 `b9559ff737` 开始。Codex 参考仓库同步前为 `91424c4884`，同步后 HEAD 和 `origin/main` 均为 `af624ee136ac4320981eed98df146bd1242ed202`，同步前后工作树均干净。[上游差异](https://github.com/openai/codex/compare/b9559ff737000a4fcf7a0e12c3353cca1ea4d008...af624ee136ac4320981eed98df146bd1242ed202)

核验时 GitHub Latest 和 npm latest 均为 0.177.1（`68bee04c62`）。0.177.2 标签（`50f488a05b`）包含 GPT-6.3 Astra，其 `codex-rs/models-manager/models.json` 与本次 main 一致。WebSocket 冷却和网关支出错误属于本次 main 的跟进项。[0.177.1 发布](https://github.com/openai/codex/releases/tag/rust-v0.177.1) · [0.177.2 标签](https://github.com/openai/codex/releases/tag/rust-v0.177.2)

## 协议变化与验证

| 上游行为 | 代理处理与兼容性 | 验证与边界 |
| --- | --- | --- |
| GPT-6.3 Astra 的活跃窗口为 272K，目录最大值为 872K，支持 Lite、Ultra 和 Persistent。[目录](https://github.com/openai/codex/pull/67276) · [推理档映射](https://github.com/openai/codex/blob/rust-v0.177.2/codex-rs/protocol/src/openai_models/reasoning_effort.rs) | 已适配。ChatGPT 新增 872K 回退、图片输入和 priority 能力。在线优先账号目录最大窗口，Auto 默认使用 Full。显式配置优先。Ultra 发出 `xhigh`，Persistent 发出 `disabled`。原生配置更新识别这两种预设。 | 模拟目录将 6.3 标为首选。离线沿用代理的 GPT-5.6 Sol 推荐。订阅实测结果见下文。持续执行指令和时间预算由 Codex 管理。 |
| 可排除工具回显、逐项用量、部分增量序号和初始推理密文。[排除字段](https://github.com/openai/codex/commit/ae6c0c8ac) · [增量协商](https://github.com/openai/codex/commit/98f8a3311) | 已适配。原生 Responses 转发客户端的两组排除头。ChatGPT 转换路径的 SSE 和 WebSocket 使用 Codex 默认排除项，允许配置覆盖。 | 回环验证上游收到的头。最终 reasoning item 仍用于签名回放。 |
| 认证请求携带安装 ID，多个请求 ID 头可标识同一响应。[安装 ID](https://github.com/openai/codex/commit/f20d485ea) · [请求 ID](https://github.com/openai/codex/commit/55ea9a462) | 已适配。仅对受信任的 ChatGPT HTTPS/WSS 地址自动生成安装 ID 头，排除 Host 覆盖，限制跨站重定向。原生成功响应透传多种请求 ID。 | 验证地址、覆盖配置及响应头过滤。代理的自动发送范围限于 `chatgpt.com` 和 `chat.openai.com`。 |
| 网关 HTTP 429 携带 `usage_limit_reached` 和 `spend_limit_reached`。[错误分类](https://github.com/openai/codex/pull/66999) | 已适配。仅成对命中时按网关支出上限停止重试，原生响应保留状态、类型、代码、指引及识别出的 Codex 额度头。 | 验证请求次数、空消息、单字段命中、活动额度窗口及私有头过滤。 |
| WebSocket 写入阻塞时接收上游拒绝，写入失败后检查已就绪的消息。[上传处理](https://github.com/openai/codex/pull/62771) | 已适配。发送阶段有界读取，优先使用明确的关闭码或结构化错误，限制已收到响应后的重放。 | 12 MiB 回环上传覆盖 1009、先发元数据再关闭、429。空闲池采用按需读写，未引入 Codex 的常驻心跳任务。 |
| 临时 HTTP 回退冷却五分钟，遵循更长的 Retry-After。426 持续禁用升级。[恢复逻辑](https://github.com/openai/codex/pull/67023) | 已适配。Auto 按 provider 实例冷却，替换连接池以隔离并发旧请求。因实例由多个客户端共享，握手尺寸上限和首条文本前的 1009 仍只回退当前请求。 | 模拟时间经过，验证过期后新握手与完整输入、旧连接迟到的失败、426、强制 WebSocket 和 SSE。 |
| 目录刷新提示、工具和音频历史、提交者会话归属。[目录提示](https://github.com/openai/codex/pull/63533) · [归属范围](https://github.com/openai/codex/pull/67125) | 原生路径已透传 `x-models-etag`、输入项和客户端元数据。代理按身份和 TTL 缓存模型。提交者身份由宿主提供。 | 上游 WebSocket 握手 ETag 触发的后台刷新仍有差异。音频历史裁剪、工具发现与第三方云平台模型选择属于客户端或对应 provider。 |

## ChatGPT 订阅实测

经授权，在隔离的代理实例中对一个订阅账号调用原生 `/v1/responses`。模型为 `chatgpt/gpt-6.3-astra`，使用 HTTP/SSE、Full、`reasoning.effort=low` 和合成数据。每个请求的发送预算为一次。

| 检查 | 结果 |
| --- | --- |
| 同轮并行调用 | 上游报告 `parallel_tool_calls=true`。一次响应返回两个独立调用 ID，函数参数分别为 ALPHA、BETA，3.35 秒收到 `response.completed`。 |
| 高重复单段输入 | HTTP 400，`invalid_request_error`，没有机器码和用量。回环复现中 5,232,490 字节的 JSON 经 zstd 压缩为 892 字节，模拟端解压后输入完整。首次拒绝原因未确定。 |
| 低重复分段输入 | 8 段随机三位数字，首、中、尾各放一个随机标记。16.76 秒收到 `response.completed`，上游统计 872,127 个输入 tokens、36 个输出 tokens，三个标记按顺序完整读回。 |
| 调整后查询真实目录 | 代理对该模型返回 `context_window=872000`。Auto 默认选 Full，显式 Lite 覆盖继续生效。v3 缓存中的旧窗口会在迁移时失效。 |

实测确认该账号至少能处理上述输入规模。第二次同时调整了重复度和分段方式，无法据此单独判定首次失败来自压缩、单段长度或其他限制。WebSocket 和 Persistent 的验证范围为代码与本地协议测试。

## Persistent 的执行范围

Codex 的 GPT-6.3 Astra 内置目录为主任务提供 24 小时预算，满 12 小时后的下一次模型请求刷新模型可见的截止时间。客户端管理任务指令和工具循环。ChatGPT 适配器将 `persistent` 转为 `disabled`，仅完成请求字段映射。公开 Responses API 的 Persistent beta 通过 `reasoning.experimental.persistent.deadline` 和托管 `clock` 工具启用，并省略普通 effort。[Codex 模型目录](https://github.com/openai/codex/blob/rust-v0.177.2/codex-rs/models-manager/models.json) · [截止时间逻辑](https://github.com/openai/codex/blob/rust-v0.177.2/codex-rs/core/src/session/time_reminder.rs) · [公开 API 指南](https://developers.openai.com/api/docs/guides/persistent-reasoning)

## 本地验证

使用本轮编译的二进制、合成凭据和隔离目录运行 10 组回环检查。模拟上游分别返回 0.177.2 完整模型目录和 HTTP 404。两次查询 `/v1/models` 均得到 872K 与七个推理选项。另八组请求覆盖两种目录状态、Messages 和原生 Responses、Ultra 和 Persistent。检查解压后的上游请求、Full 并行参数、字段排除头和下游流终态。

工作区测试通过 747 项，跳过仓库默认忽略的 Linux 守护进程升级测试。格式、Clippy 严格检查及差异空白检查通过。
