# 原生 Responses 长会话传输与首内容延迟

设计基线为 aisub2api v6.0.12（`84fa5458`），范围为 Codex 经本机 `POST /v1/responses` 访问 ChatGPT 的流式请求。**V1 交付两项观测。原生 WebSocket 续传进入对照实验，默认路径继续使用压缩 SSE。** 是否启用续传由整段会话的首内容延迟、发送量和协议等价性决定。

本规格承接已有的安全回退与逻辑字节统计。Messages 以已转换的下游事件作为提交边界；原生 Responses 会把更多原始协议事件交给客户端，因此实验有独立的提交判定。[续传与回退规格](2026-06-02-chatgpt-continuation-context-metrics-design.md) · [Lite 与逻辑字节规格](2026-06-08-codex-responses-lite-observability-design.md)

## 现场证据与离线对照

2026-12-03 北京时间截至 15:45，本机有 1,631 条已记录请求。1,593 条成功流式请求的准备阶段 P95 为 2 ms，首协议事件 P95 为 4.49 s。109 条耗时至少 15 s 的成功流式请求，流阶段占比中位数为 89%。准备阶段从 JSON 提取和入口校验之后起算。容量、首内容等待和长输出需要各自的测量点。

14:58 重启后到 15:45，同为 `gpt-6.2-astra`、SSE，0.25 至 <1 MB 的 159 次发送等待响应头 P95 为 2.74 s，≥1.5 MB 的 67 次为 7.30 s。同期配对的 458 次 SSE 发送均已使用 zstd。不同分组的上游负载和上下文可能有差异，分组结果只用于选择实验对象。

**用 24 个实际请求核算整段流量。** 取重启前 14:57:00 至 14:58:18 留存的同模型上游 JSON 和事件。按时间排序，用当次 provider 请求 ID 关联发送日志、`response.output_item.done` 和成功终止 ID。仅做离线候选比较时按相同 `prompt_cache_key` 寻找上一条已完成请求。比较全部非 input 字段，再逐项核对「旧 input + 实际输出 items」是否是新 input 的严格前缀。3 次没有上一条，9 次的 `include`、`reasoning`、`tools` 发生变化，12 次满足条件。

| 子集 | 次数 | SSE 实测请求体字节（zstd 后） | WS 模拟消息体字节 |
| --- | ---: | ---: | ---: |
| 可以只发增量 | 12 | 6,523,222 | 674,053 |
| 需要发送全量 | 12 | 3,292,738 | 7,827,206 |
| 全部请求 | 24 | 9,815,960 | 8,501,259 |

SSE 使用每次发送日志的 `body_wire_bytes`。WS 按当前 `response_create_request_text` 封装紧凑 UTF-8 JSON，包括 Lite 标记，命中时带实际的前序响应 ID 和剩余 items。两列均排除协议头、握手与 TLS 开销。命中子集少发 89.7%，整批仅少发 **13.4%**。模拟假定连接可用，未计失败重传，也未证明线上会话身份可解析。此前观测到的 72% 相同输入前缀只描述字节重复度。上述聚合可从同窗口的 raw 轮转日志复核，保留期过后应使用新的配对样本。仓库仅保留聚合结果。

也核对了成本更低的改动候选：直接调 SSE 压缩级别。对同一批原始上游 JSON，用本机 libzstd 1.5.5 交错运行 1、3、6 级各三轮，每轮单线程压缩全部 24 条。对应大小为 10.71、9.84、9.52 MB，进程 CPU 时间中位数为 37、63、141 ms。3→6 只额外减少 3.3% 字节，CPU 时间约为原来的 2.2 倍，维持现有 3 级。此处是同版本库的离线相对比较；上表使用服务实际日志。

## GitHub 实现与协议对照

Stars 为 2026-12-03 GitHub API 快照。代码和文档链接已固定到核查提交。

| 来源 | 已核对的行为 | 本项目采用的边界 |
| --- | --- | --- |
| OpenAI Codex · 137,174 stars | `get_incremental_items` 检查请求属性，将旧输入和上一响应实际新增的输出共同作为基线，逐项比较，允许忽略其内部元数据。 | 代理面对任意 native JSON，初版只接受精确相等和非空增量，覆盖 reasoning、工具调用和未知字段。使用成功完成的响应 ID。[Codex 实现](https://github.com/openai/codex/blob/5d4f487e643d17c7eb0d04617631866998b44823/codex-rs/core/src/client.rs#L1838-L1902) |
| CLIProxyAPI · 59,933 stars | 当前 native passthrough 检查已固定的上游认证身份，连接丢失有明确错误。已关闭的 #3569 记录了给增量工具结果补回历史调用所导致的重复。 | 把所有者变化和工具结果单独设为验收用例。该项目提供下游 WS，本项目的实验仍对客户端提供 HTTP/SSE。[当前源码](https://github.com/router-for-me/CLIProxyAPI/blob/1c0d1cd5fea1cb2aeda5a06358bf74ae9277a3cd/sdk/api/handlers/openai/openai_responses_websocket.go#L1419-L1458) · [原始问题](https://github.com/router-for-me/CLIProxyAPI/issues/3569) |
| vLLM · 98,087 stars | 基准将首输出、输出间隔和每输出 token 耗时分开。其 Responses 测试会把 reasoning delta 计入 TTFT，只测单轮文本生成。 | 采用分段测量，代理明确测首段回答或工具调用，独立回放多轮工具流量；两个口径不直接对比数值。[指标公式](https://github.com/vllm-project/vllm/blob/566de592ed118596def36ceddf7b747b7f95b154/docs/benchmarking/cli.md#L206-L230) · [Responses 基准边界](https://github.com/vllm-project/vllm/blob/566de592ed118596def36ceddf7b747b7f95b154/docs/benchmarking/cli.md#L755-L765) |

公开 Responses WS 协议允许 `store=false` 在活动连接上续传，父响应不可用时可用完整历史建立新链。ChatGPT 订阅后端还需单独验证握手、请求元数据、错误与响应头。本实验只使用同一连接上的顺序轮次。[OpenAI WebSocket 协议](https://developers.openai.com/api/docs/guides/websocket-mode)

## V1 可观测规格

消费者为现有 `/admin/metrics` 请求明细和离线 A/B 报表。沿用 provider observer、请求结束聚合、SQLite 写入器和既有请求行。以下两列只对已接入测量的原生 ChatGPT 请求赋值，旧行及其他路径读作 NULL。SQLite 采用可空列增量迁移，内存 recent 与 stored 使用相同单位。保留 `first_event_ms`、`upstream_send_body_bytes` 和 `continuation_saved_bytes` 的既有口径。[请求明细](../../../crates/aisub2api-server/src/app.rs) · [持久化](../../../crates/aisub2api-server/src/persistence.rs)

| 新字段 | 权威测量点 | 边界与验收 |
| --- | --- | --- |
| `first_content_ms` | 从 `execute_responses_request` 的单调时钟起点，到第一帧符合条件的 native 内容成功进入下游发送队列。只记一次。 | 计入非空 `response.output_text.delta`、`response.refusal.delta`、`response.function_call_arguments.delta`、`response.custom_tool_call_input.delta`，或含有效名称的 function/custom tool 的 `response.output_item.added`（含无参调用）。心跳、created、reasoning、空文本和终止事件不触发。只有这些事件或首内容前断开记 NULL。入队之后失败保留已测值，报表另按终态筛选。 |
| `upstream_submitted_body_bytes` | 一条下游请求内，累计每次实际提交给传输层的应用负载。HTTP 按提交的压缩或 identity body 长度；WS 按提交的完整 UTF-8 消息长度。 | 在每次真正发起 HTTP attempt 或通过 WS 消息上限检查后提交写入时记一次。内部 HTTP retry、重新认证、identity 重试和 WS→SSE 的已提交负载都计入。仅准备 body 或握手失败计 0；部分写失败仍计该次提交长度。该数不声称 TCP 对端收到了全部字节。 |

验收 fixture 应覆盖：created→reasoning→文本、只调用工具、只有终止、下游队列已满、zstd→identity 两次发送、WS 握手失败→SSE 单次发送、历史数据库升级及管理接口读回。客户端基准从发请求到实际读到匹配内容另行计时。对有明确输出 token 数的纯文本 fixture，基准从首内容到末内容计算 `(输出 tokens − 1) / 秒数`，少于两 token 或区间为零记缺失；含隐藏 reasoning 或混合工具输出按类型另报流时长。无需跨两张历史表猜测请求对应关系。[下游编码与入队](../../../crates/aisub2api-server/src/routes.rs) · [HTTP 实际尝试循环](../../../crates/aisub2api-providers/src/http.rs)

## 原生续传实验契约

实验使用隔离实例，只改变 ChatGPT provider 的上游传输。下游继续提交完整的 `POST /v1/responses`、`stream=true`、`store=false`；客户端传入非空 `previous_response_id` 仍按现有入口拒绝，GET 探测继续返回 426。OpenAI provider 和 Messages 路径使用各自现有实现。[入口校验](../../../crates/aisub2api-server/src/openai.rs) · [ChatGPT 原生发送](../../../crates/aisub2api-providers/src/chatgpt.rs)

1. **归属与并发。** 由代理持有连接上的易失状态。使用现有 provider、账号、凭证与路由隔离、上游模型，加上受信的同一客户端作用域和明确的 thread/session 身份；实际连接 ID 必须相同。身份取自该请求允许转发的头或原生元数据。只有单用户隔离实例或已能区分下游调用方时进入实验；共享访问令牌下，调用者自报相同 thread ID 不足以授权共享状态。身份缺失、冲突、同键并发或连接被他人占用时走完整 SSE。离线分组用的 prompt cache key、父线程 ID、代理生成的运行时 ID 均不足以授权续传。
2. **建立与更新。** 首次合格请求需在 WS 上全量发送以建立基线。只保留该所有者和连接上的最近一条成功响应。按顺序收集原生 `response.output_item.done.item`，在确认成功终止、响应 ID 非空且输出集合完整后原子发布基线。取消、错误、缺终止、输出集合无法确认和过期都不发布。沿用连接池容量及 60 s 空闲期限，每连接最多一份基线，内存另外设字节预算，实验取每连接 4 MiB（覆盖本次约 1.7 MB 大请求及输出）。超预算立即放弃缓存，流继续交付；在同一把会话锁内校验连接和 generation，旧请求不得覆盖新状态。
3. **精确匹配。** 比较所有影响行为的非 input 属性、未知字段及有效协议协商设置。握手绑定字段变化时重建连接或走 SSE。完整新输入必须以旧输入和上一轮原生输出逐项开头，数组顺序、工具参数、ID、加密推理均参与比较。只发送剩余非空 items，每个 call result 出现一次。新根、分支、压缩后的上下文、旧字段变化均使用全量。复用连接管理和消息大小检查；Messages 的 `terminal_assistant_output_items` 会跳过 reasoning，`continuation_delta_with_inferred_assistant_prefix` 会推断 assistant 前缀，这两处不能承担 native 精确比较。[已有连接与续传实现](../../../crates/aisub2api-providers/src/chatgpt/transport.rs)
4. **协议等价。** 下游观察到的事件类型、字段、顺序、失败终态和取消均按 native SSE 编码。可借用现有原生事件转发逻辑。请求侧核对 Lite、turn-state、beta、session/thread 和逐请求元数据；响应侧核对现有允许转发的 request ID、模型、turn-state、限流和退避等头。现有 WS 连接只保留流和消息上限，连接握手并不天然提供每轮响应头。逐轮值缺可验证来源时，对需要该契约的请求使用 SSE；若连适用请求都不能可靠区分，止于实验。不可向后续请求重复返回旧握手头。[原生头部名单](../../../crates/aisub2api-server/src/routes.rs) · [原生事件转发](../../../crates/aisub2api-providers/src/responses.rs)
5. **失败与回退。** 发送前握手失败或超过对端消息上限，可直接选择完整 SSE。上游明确拒绝失效父响应且尚未对下游提交响应时，清掉失效基线，在同一请求预算内至多回退一次完整 SSE。已提交下游响应头或任一 native 事件（包括 `response.created`），返回原生失败或断流；即使首内容指标仍为空也禁止重放。请求可能已经被上游接受但结果未知时，禁止把它当作可安全重放。1009 按现有发送阶段与是否已收首文本的边界处理；区分当前请求的大小拒绝与 provider 级自动降级。客户端取消立即停止读取并释放占用。实验失败不得改变其他入口的传输状态。

## 对照、发布与回退

| 验证 | 条件 | 建议通过标准 |
| --- | --- | --- |
| 确定性协议回归 | 本地模拟 SSE、WS 两路，使用相同合成脚本，逐事件核对内容与错误；包括有参/无参工具、reasoning、未知字段、请求头变化、并发父子、过期、1009、首事件前后失败和取消 | 全部 fixture 通过。上游接收到的完整上下文等价，错误后零重复发送，安全回退用例只出现预期的两次尝试。旧库新增观测列后正常读写。 |
| 配对性能实验 | A 为现有 zstd SSE，B 为上述 WS 方案，按完整会话分配。匹配模型、effort、Lite、输出上限、输入和并发；交错运行、分开身份及连接，记录 prompt cache 冷热。每组至少 100 个 ≥1 MB 的合格请求，涵盖首轮、连续续传、失配、失败与实际输出。 | 以全部入组请求计发送量，失败/取消单列分母；成功样本报客户端首内容 P50/P95、末内容耗时。建议整组发送字节下降 ≥10%，大请求首内容 P95 改善 ≥10%，小请求 P95 回退 ≤5%。按会话重采样报告差异区间，跨零则继续取样。以上是实验门槛，尚无实测首内容改善值。 |
| 真实后端兼容性 | 用隔离账号或已授权凭证验证顺序续传、工具结果、Lite、逐轮头部、失效恢复。对照完整 SSE 的错误率、取消和重放数，单列 WS 冷启动成本。 | 所有必需协议项均有可验证来源，无串会话、重复输出或额外终态错误，性能门槛同时满足后再决定是否提供启用选项。 |

先单独发布加法指标；实验期间通过隔离实例切换 A/B，停止实验即可回到 SSE，易失基线随实例释放。首轮 CPU 优化候选是复用已序列化 body 的长度，避免 `json_len` 后再对同一 body 完整编码。现有配对请求中 provider 阶段超出“开始发送到响应头”的部分 P95 为 14 ms，只有并发采样证明本地序列化影响首内容或 CPU 预算时再实施。原始日志采集继续沿用短窗口，常态分析走上述指标。
