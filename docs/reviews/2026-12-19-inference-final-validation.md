# 推理引擎重构收尾与验收

2026-12-19 · Linux · 基于 `59127fd` 的工作树 · `aisub2api 6.0.17`

[上次复审](2026-12-19-inference-live-audit.md)的三个发布阻断项均已由原失败输入验证修复。GitHub Copilot 已下线。保留的入口为 Messages、Chat Completions、Responses。已完成工作区验证、隔离回滚、故障回放与真实 ChatGPT 验证。未发布或替换运行中的服务。

## 一、架构边界及核对结果

| 责任 | 实现和验收 |
|---|---|
| 账号与凭据归属 | [目录级共享凭据](../../crates/aisub2api-providers/src/chatgpt/auth.rs)串行同步磁盘记录。登录、刷新、失效处理使用文件锁，私有文件经临时文件原子替换。[执行计划](../../crates/aisub2api-engine/src/lib.rs)固定账号与凭据版次，提交时再次核对。更换或删除令牌使旧绑定失效，迟到的拒绝不能删除另一份凭据。4 次账号替换实验均得到 `A → B → B → B`，新请求在第一次重载后就使用 B |
| 物理发送权 | [上游客户端](../../crates/aisub2api-providers/src/http.rs)禁用自动重定向和透明重试，[引擎预算](../../crates/aisub2api-engine/src/retry.rs)控制提交和恢复。三种上游的同源 307 均只收到一次提交、记录一次尝试并返回 502。HTTP 和 SSE 的 500、504 在未指示、明确禁止、明确允许三种条件下均分别发送 1、1、2 次。明确过载与限流仍按上游建议和总预算处理 |
| 最终请求策略 | 动态目录、模型别名、用户显式选择和生成默认值在绑定期间确定，最后核对模型和实际推理档位。受限目录只允许 low/high 时，显式 max 在出站前返回 400，深度思考意图和两个自动推导用例发出 high。已知函数参数 Schema 与输入类型在提交前校验 |
| 工具身份 | [Chat 生命周期](../../crates/aisub2api-protocol/src/lifecycle/chat.rs)全程使用 64 位调用索引，统一组装分片并验证参数。Messages 投影不再二次拼接。索引 0 和 4294967296 转成两个不同调用，每个 JSON 对象都能独立解析。调用与结束原因不符、参数冲突或身份重复均无法交付成功 |
| 终态与输出顺序 | [Responses 项目表](../../crates/aisub2api-protocol/src/lifecycle/items.rs)核对项目与外层终态，区分显式空数组、可恢复结果和缺失输出。乱序调用在 Chat 和 Messages 的流式、聚合结果中均为 a、b。只在快照中补齐的推理摘要尾部在两种交付中均保留一次 |
| 响应形态与预算 | OpenAI Responses 根据实际媒体类型选择解码器。完整 JSON 与 SSE 向两个客户端协议的双向交付均通过。[执行器](../../crates/aisub2api-engine/src/execution.rs)单独限制活动状态、待发终态和缓冲结果。2048 字节聚合预算下，40 字符以 1 帧或 40 帧到达，三个客户端均得到完整结果 |
| 续传所有权 | [WebSocket 会话](../../crates/aisub2api-providers/src/chatgpt/transport.rs)只登记仍存活的请求。释放发生在所有权结束时，重叠分支不能成为新基线。首帧前取消后，原会话首轮全量、随后两轮均成功续传。2,048 个无法表示的不同会话完成清理后，活动表和前缀表均为空，旧代际表已移除。日志使用实际提交结果，区分连接可复用和历史可复用 |

## 二、下线与迁移

已删除 Copilot 模块及备份代码、专用 OAuth、账号读取、配置类型、Provider 工厂分支、CLI/TUI 入口和面向当前版本的使用示例。旧配置名只保留在[迁移拒绝逻辑](../../crates/aisub2api-config/src/settings.rs)、回归测试和历史资料里。

旧配置含 `copilot`、`github-copilot`、旧适配器子表或已退役的模型别名时，配置加载报错。升级前应移除旧 Provider 和相应子表，重新指定受影响别名。保留用户已有登录文件与 SQLite 历史数据。CLI 不会把旧类型回退到自定义网关，TUI 读取失败时在进入编辑界面前退出。当前本机配置只有 ChatGPT，未修改该配置。

生成请求遇到 3xx 将直接失败。配置必须使用最终端点。普通服务器错误和网关超时仅在具备明确重试许可并且预算足够时允许重放。

## 三、自动验证

- 工作区 723 项通过，默认忽略的隔离守护进程升级与回滚另行通过，共 724 项。已删除适配器的专属测试不计入。格式、严格 Clippy、Release 构建和差异检查通过。
- [仓库回环脚本](../../scripts/inference-contracts.py)通过 20 组检查。上次复审的 219 条原验收记录和 107 条额外记录分别回放核对，共 326 条。另有 4 轮账号切换和首帧前取消对照。旧包中 6 条 Copilot 成功转发用例已由下线拒绝、旧配置保留和禁止改路验证取代。
- 第一轮曾出现 WebSocket 握手测试受并发代理环境修改影响。已隔离测试任务的代理配置，去除进程级环境变量修改。最终 34 项 WebSocket 测试以 12 个线程连跑 3 轮均通过，未重复计入总数。

在仓库根目录执行以下命令可复现本地验收。Python 回环脚本需要 aiohttp、httpx、openai 和 zstandard。

```bash
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
cargo build --release --offline --locked --bin aisub2api
cargo test --offline --locked --workspace --all-targets
AISUB2API_TEST_BINARY="$PWD/target/release/aisub2api" cargo test --offline --locked -p aisub2api-cli --bin aisub2api update::tests::isolated_linux_daemon_restart_and_rollback -- --exact --ignored
python3 -B scripts/inference-contracts.py target/release/aisub2api
git diff --check
```

## 四、真实上游

使用独立临时 HOME、回环端口、合成提示和本机 ChatGPT 已有的访问授权。未复制刷新令牌，未启用原始请求及事件日志，未调用 Copilot。工具返回由测试程序生成，未执行实际用户工具。所有真实请求的观测记录均为一次提交。取消只证明代理记录了客户端断开并释放资源，不能据此推断上游计费。

| 实测对象 | 请求 | 实际结果 |
|---|---:|---|
| 首轮 Release `ddd18426e9b7f298b2d33737c9c1e179b3bebf46c34597a1028ef2a589f65ae3` | 64 | 63 次正常完成，1 次收到首事件后主动取消，随后请求成功。26 次 SSE、38 次 WebSocket |
| 最终 Release `2487b1d41ec47c8e8270c0d96166606065630e1ee1501fdeec440f1a149ce1a2` | 14 | 加入 TUI 配置保护和测试环境隔离后，复测三入口 JSON/SSE、两组完整工具往返和四次客户端调用。14 次均成功。7 次 SSE、7 次 WebSocket |

首轮覆盖实时目录中的 9 个模型和 5 个本机别名。Full 与 Lite 各覆盖三入口及两种客户端交付格式，核对 12 次强制函数调用的 ID、名称和参数，并在其中 6 组回传随机结果。三个入口均完成结构化输出及图片识别。另验证了 Ultra、persistent、adaptive 请求、两个相同并发请求和编辑历史。两轮都使用 Codex CLI 0.179.0、Claude Code 2.1.353 和 OpenAI Python 2.24.0，SDK 分别验证 JSON 及 SSE。

**边界**　真实测试中，带稳定会话身份的六次 WebSocket 调用都返回了无法无损映射的输出，记录为 `continuation_cached=false` 和 `UnrepresentableOutput`，安全回退到全量历史。可精确回放的增量命中由受控上游验证。此结果不能用于宣称真实增量命中率或成本收益。未使用独立 OpenAI 或 Anthropic 账号，也未主动制造真实授权失效、超额、服务故障或生产重载。

## 五、本地性能复测

使用同一回环服务按旧、新、新、旧顺序运行，原生和短 Chat 各 60 次，长 Chat 20 次，每个场景先预热 4 次。表中为读完整个 HTTP 流的中位耗时，单位毫秒。

| 场景 | 复审前 | 最终版 |
|---|---|---|
| 原生 Responses | 43.68 / 43.91 | 43.90 / 43.89 |
| 短 Chat | 44.75 / 44.70 | 44.78 / 44.30 |
| 长 Chat | 61.25 / 61.10 | 61.09 / 59.48 |

长历史上游正文解压并紧凑序列化后均为 1,281,039 字节。旧进程峰值常驻内存 40,580 / 36,624 KiB，最终版为 36,316 / 35,864 KiB。这里只用于检查明显回退。

脱敏结果位于本地构建目录 `target/verification/inference-final-2026-12-19.zip`。解压运行 `python3 -B verify.py` 可离线核验。该归档不包含真实登录文件、原始回复、用户配置、数据库和二进制。
