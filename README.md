# Antigravity Proxy

Antigravity Proxy 是一个将 Google Cloud Code 内部 API（Antigravity）桥接为标准 OpenAI 与 Gemini Native 协议的反向代理服务。

本项目基于 TypeScript 开源实现 [Kazuki-0147/Antigravity-Proxy](https://github.com/Kazuki-0147/Antigravity-Proxy) 重构，使用 Rust 编写。

## 架构与支持协议

- **OpenAI 兼容端点**
  - `/v1/chat/completions`（流式与非流式）
  - `/v1/models`
  - 只公开基础模型名，通过 `reasoning_effort` (`low`, `medium`, `high`；Hydrogen 另支持 `xhigh`) 控制推理档位。
  - 带 `-high`、`-medium`、`-low`、`-xhigh`、`-max`、`-thinking` 等推理后缀的模型请求返回 `400 invalid_model`；旧客户端需要改用基础模型名和参数。上游内部模型 ID 不受此限制。
- **Gemini 原生端点**
  - `/v1beta/models/{model}:{action}`
  - `/v1/models/{model}:{action}`
- **管理与状态接口**
  - 内嵌 Web 管理面板（默认端口 `8317`）
  - Server-Sent Events (`/api/sse`) 状态与日志推送
  - 多端点配额同步与轮询机制

## 支持模型映射

服务自动处理内部 Sandbox 通道与 CLI 生产通道的分流：

| 客户端请求模型名 | 内部路由通道 | 思考支持 | 说明 |
| :--- | :--- | :--- | :--- |
| `gemini-3.8-flash` | Sandbox | low / medium / high | 默认等级为 high |
| `gemini-3.7-flash` | Sandbox | low / medium / high | 默认等级为 high |
| `gemini-3.1-pro` | Sandbox | low / high | - |
| `gemini-4-argon` | Sandbox | 默认开启 | Google 旗舰推理模型 |
| `claude-sonnet-4-6` | Sandbox | thinking | 映射至 `claude-sonnet-4-6-thinking` |
| `claude-opus-4-6` | Sandbox | thinking | 映射至 `claude-opus-4-6-thinking` |
| `gemini-2.5-pro` | CLI | 预算制 | 需相应访问权限 |
| `gemini-2.5-flash` | CLI | 预算制 | 需相应访问权限 |

## 构建与运行

### 依赖环境
- Rust 1.80 或更高版本
- Cargo

### 编译
```bash
cargo build --release
```
编译产物位于 `target/release/antigravity-proxy`（Windows 下为 `antigravity-proxy.exe`）。

### 账号配置
初始化配置文件与账号文件：
```bash
cp antigravity-accounts.example.json antigravity-accounts.json
```
向 `antigravity-accounts.json` 中填入凭据后，可执行刷新命令同步配额：
```bash
./target/release/antigravity-proxy account refresh
```

### 启动服务
```bash
# 默认监听 127.0.0.1:8317
./target/release/antigravity-proxy serve

# 指定监听地址与端口
./target/release/antigravity-proxy serve --host 0.0.0.0 --port 8317
```

服务启动后，可通过浏览器访问对应地址查看管理面板。

### 调试日志

在 `config.toml` 的 `[server]` 下设置 `log_level = "debug"`，或使用 `antigravity-proxy --log-level debug serve` 开启调试日志。支持 `error`、`warn`、`info`（默认）、`debug` 和 `trace`；`RUST_LOG` 优先于配置文件，命令行参数优先于 `RUST_LOG`。

DEBUG 会在终端输出推理接口上下游的 HTTP 请求、响应和流式分片；不记录管理接口、OAuth 和配额请求。**报文可能包含凭据、提示词及模型回复，日志不会脱敏，请勿公开或分享。** 更改日志配置后需要重启服务。

### 系统指令关键词混淆

可在 `config.toml` 的 `[features]` 中设置 `sensitive_words = ["示例词"]`。默认空列表表示关闭；修改后重启服务。Antigravity 通道的 OpenAI 和 Gemini 请求会对系统指令中的匹配词进行不区分大小写的确定性 U+034F 混淆，不修改用户消息；Gemini CLI 通道不受影响。相同文本和规则产生相同结果，但不保证缓存命中或规避上游检测，且可能影响模型理解和 token 计数。

### OpenAI 出站协议白名单

OpenAI 的 Antigravity 推理请求使用本地抓包确认的 `2.32.0` User-Agent，仅主动构造 `Authorization`、`Content-Type` 和 `User-Agent`。连接、长度及传输编码由 HTTP 客户端管理；不复制抓包凭据、Cookie、设备标识或遥测，也不透传下游请求头。Gemini CLI 保留独立的既有头部集合，Gemini Native 和账号/配额接口不变。

发送前按协议层级验证 JSON：外层仅允许 project/model/userAgent/requestId/requestType/enabledCreditTypes/request；内层仅允许 contents/systemInstruction/generationConfig/sessionId/safetySettings/tools/toolConfig，并继续检查消息 part、工具声明、Schema 和生成参数。未知控制字段会明确报错且不发送。工具 args、response 和 Schema 的 properties 名称属于业务数据，不做按名字递归删除；这不是敏感内容扫描，提示词和工具结果仍由调用方负责。

保留既有身份前缀、用户文本包裹、关键词配置、safetySettings、toolConfig 及 `enabledCreditTypes: ["GOOGLE_ONE_AI"]` 行为；其中 credits 可能涉及额度使用。未映射的 OpenAI 扩展字段不透传上游。抓包仅验证了 Gemini 请求，不能证明 Claude 行为相同，也不保证请求不可检测或模型能力不变。

OpenAI 转换会合并 system/developer 文本及文本数组；`max_completion_tokens` 优先于 `max_tokens`。Hydrogen 的默认输出上限与样本一致为 262144，`xhigh` 映射为数字 `thinkingLevel: 100`，其他档位不外推数字值。Gemini 3.1 Pro 的 high/low 不再被强制降为 low；GPT OSS 基础名默认映射到原有 medium 上游 ID。

工具声明、历史调用和结果统一规范化函数名，并在返回时恢复客户端工具名；冲突名称和无效 JSON 参数明确拒绝，避免静默替换成空参数。保留常见工具 Schema 长度/数量/数值约束，并支持 `tool_choice` 的 auto/none/required/指定函数。未知 OpenAI 扩展字段仍不直接转发。

流式和非流式工具调用会将上游签名编码到不透明的 `tool_calls[].id`（`sig:<signature>:<id>`），下游必须原样回传该 ID；代理随后恢复原始调用 ID 与签名。并行工具使用独立流式 index，SSE 按字节缓存以避免 UTF-8 跨分片损坏；读取失败、畸形事件及上游错误事件不再伪装成正常完成。相关回归测试使用本地 mock 上游验证请求白名单和两轮工具往返，不连接真实账户或消耗上游额度。

### 命令行工具

```text
Usage: antigravity-proxy [COMMAND]

Commands:
  serve    启动代理服务与管理控制台
  account  账号与配额管理（list, add, remove, refresh, reset）
  config   查看或更新本地配置
  test     连通性自检与流式调用测试
  help     显示帮助信息
```

## 致谢

本项目参考了 [Kazuki-0147/Antigravity-Proxy](https://github.com/Kazuki-0147/Antigravity-Proxy) 的逆向工程与协议分析成果，特此向原作者及相关贡献者致谢。

## 许可证

本项目基于 [MIT 许可证](LICENSE) 分发。
