# Antigravity Proxy：迁移至 agy ACP 单上游

状态：设计目标和验收清单，非功能承诺。已有本地实现，实际支持范围及未验证项见 [README](../README.md)。本文取代之前的双后端方案。依据公开文档和 ACP-Ant c8959d1 源码；本机 PATH 未发现 agy，尚未进行真机验证。

## 1. 范围

- 推理只启动官方 `agy acp`，通过 stdio JSON-RPC 通信。删除 Google 内部 HTTP 直连、后端选择器和回退链路。下游仍是 Axum HTTP 服务。
- 推理 API 仅保留 `GET /v1/models` 和 `POST /v1/chat/completions`，支持流式及非流式。Chat 请求仍用 `messages` 数组。不提供 Anthropic `/v1/messages`、Responses 或 Gemini Native 接口。迁移公告列出原 Gemini 路由下线及客户端变更。
- 保留 Web 管理和 `/api/sse`。管理事件与模型响应分流，客户端不接收 ACP 私有事件、进程日志、工作目录或账号信息。
- 保留基础模型名及 `reasoning_effort`；列表来自已授权账号实际能力，选中账号后再次验证。不静默改模型、改档位或忽略强约束参数。

## 2. 通信和生命周期

客户端 → Chat 参数校验 → 选择有能力的空闲账号 → 创建独立会话 → 配置模型与档位 → 提交一次 prompt → 按序处理更新和终态 → 输出 SSE 或聚合 JSON → 清理。

1. 每账号独立登录目录和空工作目录，复用进程，不共享 Session。首版每进程并发 1，队列有界且有超时。拒绝文件、终端和权限请求，不注入 MCP，验证无内置工具的 Agent 和操作系统隔离。无法验证时不对外开放。
2. 以 ACP v1 为实施目标。进程启动时 initialize，校验协商版本；按 RPC id 匹配响应、按 sessionId 分发更新。只让一个读取任务维护到达顺序；最终结果不能越过已读但未消费的末尾分片。标准错误独立排空、脱敏，不混入 stdout。
3. 每请求 session/new，按 configOptions 选择 model，重新读取 thought_level 后设置档位。探测 agy 的 systemPrompt.append 扩展，它不等价于替换 CLI 系统指令。历史消息按角色和工具 ID 序列化；最新输入不截断，超预算明确报错。图片和生成参数仅开放已验证能力。
4. session/prompt 的会话事件与终态共用一个有序队列。超时、背压超限或下游断开时发送 session/cancel，限时等待，按版本能力 session/close；清理失败则隔离并回收进程。正常和异常路径都释放许可。进程退出唤醒所有等待方，不自动重放已提交的 prompt。

## 3. Token 统计

**可按回合转换，不能承诺每个分片有精确计数。** Google 文档确认进程通信方式；ACP v1 的 usage_update 描述上下文占用和可选累计成本。回合末 usage 仍是草案。agy 1.5.14/1.5.15 的公开用户报告及 ACP-Ant 实现支持从 session/prompt 最终 result.usage 读取计数，不能由此推定本机每个模型都支持。

| 来源 | Chat 字段或去向 | 约束 |
|---|---|---|
| inputTokens | prompt_tokens | 先验证是否已包含缓存读取或写入 |
| outputTokens | completion_tokens | 先验证是否已包含推理 |
| cachedReadTokens | prompt_tokens_details.cached_tokens | 仅缓存读取，是输入的子集；缺失不同于 0 |
| cachedWriteTokens | 内部独立指标 | 缓存写入不是命中；不并入 cached_tokens |
| thoughtTokens | completion_tokens_details.reasoning_tokens | 输出的子集，不按可见推理文本长度估算 |
| totalTokens | 核对 total_tokens | 保留原值，对照归一化后的输入加输出；冲突时标记口径未确认 |
| usage_update.used / size | 面板上下文占用 | 不求和、不做差推算输入或输出 |
| CLI /usage | 可选账号剩余额度 | 与本次请求的 usage 完全分开 |

**口径校准：** ACP-Ant 将 inputTokens 加 cachedReadTokens、outputTokens 加 thoughtTokens。这只能作为待验证假设。按 agy 版本及模型保存脱敏样本，对照非零缓存读取、写入和推理样本，分别检查包含与互斥两种计数关系。仅在确认为互斥且属于同一请求时加一次；若已包含则直接采用。总量需满足 prompt_tokens + completion_tokens = total_tokens，明细不超过对应总项。无法区分时不猜测。示例：已确认输入 1000 含命中 600，输出 200 含推理 80，总量应为 1200，不是 1880。

**缺失策略：** 内部区分已报告、缺失、冲突。明细缺失则省略对应明细；主计数缺失或矛盾时不伪造 usage，非流式省略，流式不发虚假的统计尾帧，面板标记不可用。此时属于兼容性降级，不能宣称完整 include_usage 支持。只结算一次，不累加重复快照。面板把未知样本排除出命中率分母。计数描述 CLI 本轮实际工作，可能包含 CLI 指令和历史包装，不等于客户端文本长度或账单。复用进程不保证跨 Session 缓存命中。

## 4. SSE 转换契约

成功路径：角色帧一次 → 零到多个内容增量 → 结束帧一次 → 可选统计帧 → data: [DONE]。采用 text/event-stream，每条 data 以空行结束，同请求保持固定 id、created、model，单 choice 的 index 为 0。

| 阶段 / ACP 输入 | 下游处理 | 转换性质 |
|---|---|---|
| 排队、初始化、建会话、配置模型 | 提交前不发 Chat 数据；失败可返回 HTTP JSON 错误 | 仅内部进度 |
| 首次可交付事件或正常空回复 | 先发 delta.role=assistant 一次 | 网关生成 |
| 已开流等待 | 可发 SSE 注释心跳，不计正文或 Token | 网关生成 |
| agent_thought_chunk | 仅上游明确可展示且启用兼容扩展时发 delta.reasoning_content；否则省略 | 非标准、可选 |
| agent_message_chunk 的 text | 逐段 delta.content，不等待整轮；仅保留可能构成工具标签的短前缀 | 直接转换 |
| 思考和正文多次交替 | 保持到达顺序；不生成虚假思考开始、结束或耗时帧 | 只映射可见增量 |
| plan、配置、usage_update、权限、内部 tool_call / tool_call_update | 不发给 Chat；反馈权限拒绝，异常本地执行终止请求 | 无等价 Chat 事件 |
| 已验证的客户端工具调用 | delta.tool_calls，分配稳定 index、id 和函数名；参数可整段发送 | 提示词模拟，非原生参数流 |
| end_turn | 排空分片后发空 delta 和 finish_reason=stop；完整有效的客户端工具请求改为 tool_calls | 终态映射 |
| max_tokens | finish_reason=length，不自动续写，不发残缺工具调用 | 直接映射 |
| max_turn_requests、refusal、未知终态 | 不误报 stop；有明确内容过滤信号才映射 content_filter，其他返回相应错误 | 不完全等价 |
| result.usage | 仅 stream_options.include_usage=true 且用量可靠时，结束帧之后发 choices=[] 和 usage；之前的帧 usage=null | 回合末统计 |
| 正常完成 | data: [DONE] 一次，之后不再输出 | 网关生成 |
| cancelled、RPC 错误、进程退出、超时 | 开流前用 HTTP 错误；开流后连接可写则发 data 错误对象并终止，不补 stop 或成功尾帧；客户端断开只清理 | 异常路径 |

非流式使用同一套有序事件和终态判定，聚合成 message、finish_reason 和可用的 usage，不另写一套计数逻辑。仅影响流式的 include_usage 不控制内部统计或非流式 usage。

**工具边界：** 只在客户端声明工具且允许调用时启用文本工具协议。验证工具名、参数 JSON、Schema、tool_choice 和并行限制后才交付；保留调用 ID 供下一轮 tool 消息配对。测试代码示例、跨块标签、非法 JSON、重复工具名和截断。不能把 agy 已执行的内部工具事件再次交给客户端执行。无法可靠支持的强制选择应明确报错。

## 5. 实施顺序与验收

| 阶段 | 变更位置及交付 | 完成条件 |
|---|---|---|
| P0 真机探测 | 记录 agy 版本、系统、模型；采集脱敏的原始 JSON-RPC 时序与计数样本 | Windows 验证登录隔离、会话、权限、模型配置、取消；重复长前缀并变更末尾测试缓存，区分未报告、零和正命中。未取得非零样本不宣称缓存口径已验证 |
| P1 单上游切换 | src/main.rs、src/config.rs、src/proxy/server.rs、src/account/、src/upstream/acp/ | 替换 AppState 和旧账号启动依赖；只启动 agy。找不到 CLI 或未授权时明确失败，不发旧 OAuth、模型或配额请求 |
| P2 Chat 与计数 | src/proxy/routes_openai.rs、src/proxy/stream.rs、ACP 会话和用量解析 | 同一录制样本回放，流式与非流式正文、结束原因及计数一致；模拟 CLI 暂停结束响应时客户端已收到首段正文，证明没有整轮缓冲 |
| P3 工具及异常 | ACP 提示词、工具解析与模拟进程测试 | 两轮工具往返、并行 ID、中文跨分片、末帧竞态、缺失 usage、超时、断流、子进程退出均通过；无重复结算、串流或许可泄漏 |
| P4 清理和发布 | src/cli/、src/proxy/routes_web_api.rs、web/、Cargo.toml、README 和示例配置 | 删除旧推理 HTTP、OAuth、Project ID、请求头、Google SSE、旧配额轮询、Gemini 路由和无用依赖；旧凭据文件不读取、不覆盖、不删除；更新自检和升级说明 |

发布前运行 cargo test、cargo build --release 和真实 OpenAI SDK 流式/非流式冒烟测试。验收 include_usage 开关、空回复、正缓存命中、真实零值和缺失字段。若实测无法稳定区分输入、输出和缓存，发布说明明确列为未支持，不以估算冒充精确统计。回滚通过部署上一发行版完成，新二进制没有旧后端开关。

## 6. 依据

- [Google Antigravity CLI：ACP 入口与认证](https://antigravity.google/docs/cli/acp/)
- [ACP v1 Prompt Turn：事件、上下文用量与取消](https://agentclientprotocol.com/protocol/v1/prompt-turn)
- [ACP End-Turn Token Usage 草案](https://agentclientprotocol.com/rfds/end-turn-token-usage)
- [agy 仓库 issue #1776：特定版本的使用者实测，非官方保证](https://github.com/google-antigravity/antigravity-cli/issues/1776)
- [ACP-Ant：会话与更新](https://github.com/czg86389-hub/ACP-Ant/blob/c8959d1977d48de972d11e05925bf93a0d1e39b0/acp_ant.py#L1210-L1368) 和 [用量换算](https://github.com/czg86389-hub/ACP-Ant/blob/c8959d1977d48de972d11e05925bf93a0d1e39b0/acp_ant.py#L2272-L2288)
- [OpenAI Chat Completions：stream_options.include_usage](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)
