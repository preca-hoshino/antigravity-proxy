# Antigravity Proxy

Rust / Axum 双模式反代网关与中文控制台，默认使用 **HTTP 直连**（Google Cloud Code 内部接口 + OAuth / Refresh Token），并支持在 Web 控制台或启动参数中实时切换 **ACP**（官方 `agy acp` 子进程）模式。下游统一提供 OpenAI Chat Completions 兼容接口（`GET /v1/models`、`POST /v1/chat/completions`），不提供 Gemini Native `/v1beta/*` 路由。

## 快速启动

安装 Rust stable（若需使用 ACP 模式，另行安装支持 ACP 的 [Antigravity CLI](https://antigravity.google/docs/cli/acp/)）：

~~~bash
cargo build --release --locked
export AG_API_KEY="$(openssl rand -hex 32)"
export AG_WEB_PASSWORD="$(openssl rand -hex 32)"

# 1) HTTP 模式（默认）添加账号：OAuth 浏览器授权或直接导入 Refresh Token
./target/release/antigravity-proxy account add --oauth
# 或: ./target/release/antigravity-proxy account add --token <REFRESH_TOKEN>

# 2) 启动网关服务（默认模式为 http，可用 --mode acp 或 AG_MODE=acp 指定初始模式）
./target/release/antigravity-proxy serve
~~~

- **Web 控制台**：浏览器打开 `http://127.0.0.1:8317/`，使用 `AG_WEB_PASSWORD` 登录。顶部支持实时切换 `HTTP` / `ACP` 模式、调度策略（HTTP：`hybrid` / `round_robin` / `priority`；ACP：`round_robin` / `priority`），支持在控制台内直接通过 Google OAuth 链接+回调粘贴或 Refresh Token 添加 HTTP 账号、查看双周期配额、修改出站代理、重置冷却以及查看实时日志。
- **OpenAI SDK 接入**：Base URL `http://127.0.0.1:8317/v1`，API Key 为 `AG_API_KEY`。先请求 `GET /v1/models`，再用返回的基础模型 ID 与 `reasoning_effort` 调用 `POST /v1/chat/completions`。
- **CLI 子命令**：
  - `serve [--host ...] [--port ...] [--config ...] [--accounts ...] [--mode http|acp]`：启动网关（无子命令时默认执行 `serve`）
  - `login [id]`：为指定 ACP 账号执行 `agy acp --login`
  - `account list|add|refresh|reset|remove`：管理 HTTP 账号 JSON、配额与冷却
  - `models [--email ...] [--json]`：查询上游模型目录与配额窗口
  - `config show|set`：查看配置（读取 `config.toml` / `AG_CONFIG` / `DATA_DIR/config.toml`）
  - `test [--model ...] [--url ...] [--api-key ...]`：端到端连通性自检

## 环境变量与存储隔离

- `AG_API_KEY` / `AG_WEB_PASSWORD`：必填且不可相同，各自至少 16 字节。
- `LISTEN`：监听地址（默认 `127.0.0.1:8317`，容器内默认 `0.0.0.0:8317`；CLI `--host` / `--port` 优先级更高）。
- `AG_MODE`：未持久化模式时的默认模式（`http` 或 `acp`，默认 `http`）。
- `DATA_DIR`：状态数据目录（默认 `./data`）。`settings.json` 与 `http-accounts.json`（若当前目录不存在 `antigravity-accounts.json`）存放于此；ACP 账号隔离在 `DATA_DIR/accounts/<id>/`。
- `HTTP_ACCOUNTS_FILE` / `AG_CONFIG`：显式覆盖 HTTP 账号文件与 `config.toml` 路径。
- `ACCOUNTS` / `AGY_BIN`：ACP 模式账号列表与 `agy` 可执行文件路径。

## ACP 模式说明与限制

- ACP 模式下每个账号一次处理一个请求，复用子进程，每轮新建会话。客户端须回传历史；不支持的可选参数（`temperature`、`top_p`、`stop`、`max_tokens`、`response_format`、`logprobs`、`n`、工具 `strict`）静默忽略。
- `stream=true` 时等待首个事件超过 5 秒会先发送角色帧，之后每 15 秒空闲发送 `: ping` 心跳；下游断开时自动取消正在进行的 ACP 回合。
- 工具通过提示词约定与文本标签模拟，客户端必须独立校验权限、参数与执行风险。

[Docker 与发布操作手册](docs/DEPLOYMENT.md) · [ACP 迁移备忘](docs/ACP-MIGRATION.md) · [许可证](LICENSE)

参考 [ACP-Ant](https://github.com/czg86389-hub/ACP-Ant) 的 ACP 适配思路；HTTP 直连实现参考 [Antigravity-Proxy](https://github.com/Kazuki-0147/Antigravity-Proxy)。
