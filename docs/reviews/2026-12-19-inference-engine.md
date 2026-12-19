# 2026-12-19 推理引擎重建与验证

> 本文保留当时的实测结果。后续变更、修复结果及当前升级要求见[最终验收记录](2026-12-19-inference-final-validation.md)。

以本地提交 `59127fd` 为改造基线。改造保留现有单进程部署、认证目录、SQLite 历史记录和三个推理 URL。本文记录实际实现与验证。[设计稿](../superpowers/specs/2026-12-19-inference-engine-design.md)和[实施计划](../superpowers/plans/2026-12-19-inference-engine.md)中的旧实现位置以改造前提交为准。

## 复审后的结论

12 月 19 日第二轮重构完成了本地验收。原复审的 219 条记录全部按修正后的期望核对，另验证了客户端断开、配置重载和隔离升级回滚。本文的验证对象是当前工作树构建的 Linux Release，SHA-256 为 `de69149faf8f95332b8b9e48648e88695f0cea3a6802005e364a2161a1cb01a0`。原复审二进制的摘要以 `823a8f93129e` 开头。

| 复审问题 | 本次验收结果 |
|---|---|
| Lite 丢字段 | 36 组组合均保留指令、原输入和已声明工具。三入口共用[请求定稿逻辑](../../crates/aisub2api-providers/src/chatgpt/responses.rs)，先规范化输入，再处理严格模式和 Lite 工具命名空间 |
| 终态工具冲突 | [项目状态](../../crates/aisub2api-protocol/src/lifecycle/items.rs)保留响应 ID、项目 ID、调用 ID、类型、名称和参数。参数完成、项目完成和响应完成时逐次核对。重复调用、身份漂移、截断参数和冲突快照均未交付成功终态 |
| 客户端交付 | 完整 Chat 与 Responses 文档可以[直接构建 Messages](../../crates/aisub2api-protocol/src/document.rs)。增量消息校验内容块的次序和关闭状态，临时停止原因在终态确认后交付。流式交错文本与聚合结果均为 `BA`。原生 Chat 未报告用量时不会额外发出全零的用量帧 |
| WebSocket 续传 | [传输层](../../crates/aisub2api-providers/src/chatgpt/transport.rs)在缓存外等候交付确认。冲突父请求连续 5 轮均未被复用。身份不一致、输出带未识别属性、编辑历史或身份缺失均全量发送。可信会话正常对照仍可增量发送 |
| 重试和身份 | 禁止重试的 504 均只发送一次。最大次数为 1 时，三个 HTTP 上游的 503、WS 父 ID 拒绝、1009 也都只提交一次。三个入口的合成 401 均保留凭据，后续请求成功。重载前后的同目录认证实例在进程内共享刷新锁与凭据版本 |
| 能力与保真 | 纯文本目录对三个入口的图片请求一致返回 400。显式不支持的推理档位不再被替换为目录末项。自定义 Chat 网关和原生 OpenAI 的入口声明与实际分发一致。不可表达的工具、文档、工具结果和中途指令明确失败 |
| 资源与结算 | 非流式预算 2048 字节时，原生 Chat 流的 20 个片段全部交付。[结算所有权](../../crates/aisub2api-server/src/routes.rs#L1631)从发送前持续到交付，JSON 断开、SSE 断开、成功各记一次。配置版本在鉴权时绑定，跨重载排队返回 503，重载后的新请求按新别名发送 |

## 现在的执行路径

三个入口进入 [routes::execute](../../crates/aisub2api-server/src/routes.rs#L242)。[ExecutionPlan](../../crates/aisub2api-engine/src/lib.rs) 绑定模型、上游端点、凭据归属和可用的 Responses 策略。Provider 通过 [send](../../crates/aisub2api-engine/src/provider.rs) 执行绑定后的请求。[协议状态](../../crates/aisub2api-protocol/src/lifecycle.rs)按单一来源帧识别项目和终态。[执行器](../../crates/aisub2api-engine/src/execution.rs)控制超时和转换。[输出模块](../../crates/aisub2api-protocol/src/output.rs)负责客户端编码。HTTP 层对已建立的流和聚合响应共用 [deliver](../../crates/aisub2api-server/src/routes.rs#L1452)。

- 已删除生成请求哈希、广播与跟随者，旧的 Chat 专属 Provider 方法、独立原生 Responses 调用接口、预制双份事件、推测助手前缀、工具名称改写与固定历史裁剪。
- 原生 Chat、Messages 和 Responses 各有自己的表示。Chat 与 Messages 之间可直接转换，二者也可分别映射到 Responses。只有选中相应映射才进行转换。TUI 的推理探测检查实际返回结果。
- 每次实际提交都要先从[执行预算](../../crates/aisub2api-engine/src/retry.rs)取得尝试序号。引擎控制 HTTP 重试、退避、重放许可和一次性恢复动作。适配器负责认证、压缩、握手、连接回收和 SSE 启动暂存。`upstream_attempts` 持久化实际尝试次数，旧记录该字段为空。
- 目录不可用时内置回退缓存最多使用 60 秒。对照模型的 Ultra 映射使用有效目录及离线回退。模型能力和端点选择有单独边界。目录的可见性不能证明真实账号有权使用某项能力。

## 升级注意事项

| 改动 | 对调用方的影响 |
|---|---|
| 生成独立执行 | 相同的并发请求会分别消耗上游额度。保留并发许可、取消和连接池 |
| 输入完整性 | 工具结果和历史不再按模型名或固定字节数缩短。可能增加发送量并更早收到真实上游超限错误。资源限额仍生效 |
| 续传 | 默认发送完整历史。仅限单一可信调用方的部署可将 `[providers.chatgpt.chatgpt]` 中的 `trusted_session_continuation` 设为 true。身份缺失、历史编辑、推理项无法核对或连接变化时回到全量 |
| 行为控制 | Ultra 不注入多代理提示。fast 意图不会在模型绑定后切换模型。Copilot 不再自动换小模型或合并工具结果。原配置中的 `small_model`、`enable_warmup`、`enable_tool_result_merge`、`enable_compact_detection` 不再生效 |
| API | Responses 支持默认 JSON 和显式 SSE，维持无状态范围。ChatGPT 仍使用流式上游。对不能强制执行的输出上限，响应头 `x-aisub2api-output-limit` 为 `not-enforced` |
| 不兼容输入 | 结构化输出按目标协议映射。要求并行工具但实际通道禁用、无法兑现的停止序列或无效工具声明可能收到 400。中途失败不补造正常完成 |
| 模型目录 | `supported_endpoints` 改为客户端可用路径，原上游目录路径由 `upstream_endpoints` 提供。兼容网关默认使用 Chat |
| 协议转换 | Chat 请求省略输出上限且必须转成 Messages 时，采用 4096 个 token 和目录上限中的较小值。来自客户端的显式值优先 |
| 资源保护 | `limits.max_retained_state_bytes` 默认 32 MiB，分别限制协议状态和待交付事件。`max_non_stream_response_bytes` 用于非流式响应。逻辑字节预算不能作为进程总内存的上限 |
| 重放 | `x-should-retry: false` 禁止重发。没有明确重试许可的超时、409 和 500、502 等结果不明的错误直接交给调用方。过载拒绝和限流仍受可用次数、服务端退避及账户额度限制 |

## 可重复验证

以下命令在仓库根目录运行。测试使用回环端口和合成凭据。Python 检查使用 OpenAI 2.24.0、httpx 0.28.1、aiohttp 3.13.4、zstandard 0.22.0。

```bash
cargo fmt --all --check
cargo clippy --locked --offline --workspace --all-targets -- -D warnings
cargo build --locked --offline --release --bin aisub2api
cargo test --locked --offline --workspace --all-targets
AISUB2API_TEST_BINARY="$PWD/target/release/aisub2api" cargo test --locked --offline -p aisub2api-cli --bin aisub2api update::tests::isolated_linux_daemon_restart_and_rollback -- --exact --ignored
python3 scripts/inference-contracts.py target/release/aisub2api
git diff --check
```

常规工作区测试 740 项通过，默认忽略的隔离升级回滚测试单独通过，共 741 项。常规测试包含 CLI 及其集成测试 91 项、配置 35 项、核心 1 项、引擎 11 项、协议 56 项、Provider 410 项、Server 及其集成测试 136 项。已退役行为的专属断言随实现移除。依赖检查确认协议层无网络与 Provider 依赖，引擎无具体 Provider 和 Server 依赖。

[仓库回环脚本](../../scripts/inference-contracts.py)验证出站正文、头部、实际响应格式、投影、发送次数、续传和结算。对工具调用，模拟 OpenAI 始终回完整 Responses JSON，模拟 ChatGPT 始终回 SSE，分别验证 Chat 和 Messages 的 JSON 与 SSE 四种交付，共八种组合。正常生产请求依旧优先请求与客户端匹配的格式。脚本还覆盖受限目录、Lite 三种配置、并发隔离、原生扩展、长历史、结构化输出、SDK、错误码、取消、配置重载及重试。独立回放的 219 条记录包括输出 93 条、请求与目录 50 条、Lite 36 条、WS 13 条、凭据 6 条及执行 21 条，包含对照组与重复实验。

## 本地对照

对照本轮复审前后的 Release。以旧、新、新、旧顺序运行，每个进程先预热各场景 4 次。原生 Responses 和短 Chat 各测 60 次，长 Chat 测 20 次。下表为完整 HTTP 流读完的中位耗时，两轮分别列出，单位为毫秒。

| 条件 | 复审前 | 本轮重构后 |
|---|---|---|
| 原生 Responses | 43.94 / 43.94 | 43.93 / 43.88 |
| 短 Chat | 44.02 / 44.63 | 44.75 / 44.81 |
| 长 Chat，16 条各约 80 KB 的重复文本 | 63.44 / 61.65 | 49.77 / 62.63 |

长 Chat 解压后的紧凑 JSON 均为 1,281,039 字节。进程峰值常驻内存旧版为 36,504 / 34,776 KiB，新版为 36,692 / 35,172 KiB。存在轮次波动，不据此宣称有性能提升。回环结果不能推算真实模型延迟、计费、吞吐或缓存命中率。

## 验证边界

使用临时 HOME、合成凭据和本机模拟服务。未使用真实订阅、生产流量、第三方账号或真实 OAuth 刷新。未实际执行工具。交付确认的边界为构造出成功的 HTTP 响应或完成流式入队，无法证明客户端已消费内容。后端对模型、Lite 工具形状、超长输入和多模态的实际接受度需要账号级验证。未实现持久会话、下游 WebSocket 和独立压缩端点。没有重启或替换现有服务。
