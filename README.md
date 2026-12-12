# Antigravity Proxy

Rust / Axum 网关，仅使用官方 agy ACP 子进程。下游提供 OpenAI Chat Completions 的文本子集和内置中文控制台。当前是本地迁移版本，不代表已发布或已通过真实账号、容器、Windows 登录及生产验证。

## 本地运行

安装 Rust stable 和支持 ACP 的 [Antigravity CLI](https://antigravity.google/docs/cli/acp/)。在项目根目录的 Bash 中：

~~~bash
cargo build --release --locked
export AG_API_KEY="$(openssl rand -hex 32)"
export AG_WEB_PASSWORD="$(openssl rand -hex 32)"
export ACCOUNTS=default
./target/release/antigravity-proxy login default
./target/release/antigravity-proxy serve
~~~

登录由 agy acp --login 交互完成。发布的 Windows 可执行文件不会内置 agy。服务默认监听 127.0.0.1:8317，用 LISTEN 覆盖；AGY_BIN 可设为 CLI 绝对路径。ACCOUNTS 为逗号分隔的唯一账号名，仅用英文字母、数字、下划线和连字符。DATA_DIR 默认 ./data，每账号使用独立 accounts/名称 子目录。请使用专用目录，限制访问，不要提交账号或授权文件。上述临时密钥随 shell 退出丢失，长期使用请交给凭据管理器。两项凭据必须不同且各至少 16 字节。

- 浏览器打开 http://127.0.0.1:8317/ ，用 AG_WEB_PASSWORD 登录，管理账号、调度和超时，查看模型目录、进程内累计统计与脱敏事件。添加账号后按面板提示在服务器执行官方登录，再点击刷新。刷新只处理空闲账号，配额来自 agy /usage；未报告时显示 —。移除只取消面板注册，不删除登录目录。环境变量账号请修改 ACCOUNTS。
- SDK 使用 Base URL http://127.0.0.1:8317/v1 和 AG_API_KEY。先 GET /v1/models，再用返回的模型 ID 请求 POST /v1/chat/completions。两者都需要 Authorization: Bearer 认证。启动时异步探测，列表可能暂时为空。
- GET /healthz 只表示网关存活，不代表登录有效或能推理。公网访问必须另设 HTTPS、访问控制与请求限制。不要向不受信任的租户开放。

## 迁移与限制

不再读取旧 config.toml、antigravity-accounts.json，也不转换 OAuth 凭据。旧 Gemini Native 路由已移除，不提供 Anthropic Messages 或 Responses。每个账号一次处理一个请求，复用子进程，每轮新建会话。客户端须回传历史；角色和历史被序列化为文本，系统指令为追加而非替换。

- 只支持文本和单个候选。不支持的可选参数静默忽略，包括 temperature、top_p、stop、输出长度限制、response_format、logprobs、n 和工具 strict。客户端不能依赖这些约束。未提供的 reasoning_effort 档位沿用 CLI 默认值，当前不转发推理正文。
- stream=true 返回 SSE。首个可交付事件之前没有心跳，反向代理应关闭缓冲并放宽读取超时。正常结束发送 finish_reason、可选 usage 和 [DONE]；中途失败不补成功尾帧。
- stream_options.include_usage=true 请求回合末统计。根据总量和可选明细识别唯一可行的输入、输出组合，无法确定时省略。未返回不代表零。缓存读取不是缓存写入；不从上下文窗口估算消耗。计数语义待实测，不用于计费。
- 工具通过提示词约定和解析文本模拟，不是原生函数流；只做部分参数校验，不支持 strict。客户端必须独立校验权限、参数和执行风险。拒绝本地工具请求不能替代操作系统沙箱。

[Docker 与发布操作手册](docs/DEPLOYMENT.md) · [设计与待验收项](docs/ACP-MIGRATION.md) · [许可证](LICENSE)

参考 [ACP-Ant](https://github.com/czg86389-hub/ACP-Ant) 的 ACP 适配思路；早期实现参考 [Antigravity-Proxy](https://github.com/Kazuki-0147/Antigravity-Proxy)。
