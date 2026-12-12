# JP-HND-01 部署手册

以下是供运维审批后执行的步骤，并非部署记录。禁止直接替换 codex-proxy。部署目录 /docker/antigravity-proxy，容器 antigravity-proxy，公网 IPv4 端口 0.0.0.0:8317（HTTP 明文；登录请走 TLS 或 SSH 隧道），与 codex-proxy 仅共享外部网络 1panel-network。该网络上的其他容器能直连服务；仅加入可信网络。

## 构建与发布

.github/workflows/ci-release.yml 在 master 推送、PR 或手动触发时检查 Rust 和 Compose，构建 Windows x64/ARM64、Linux x64 (musl)/ARM64 (GNU) 独立程序，以及原生 amd64/arm64 容器并检查 CLI、健康、Web UI 和鉴权。独立程序需另装 agy。仅 master 非 PR 且仓库变量 ENABLE_IMAGE_PUBLISH=true 才发布 GHCR linux/amd64、linux/arm64 和 GitHub Release。需允许 Actions 写入 packages 与 contents。Dockerfile 使用 scripts/install-agy.sh 固定 agy 1.5.30 并校验两种架构的 SHA-512；公开发布前先确认 CLI 再分发许可、目标架构及归档内容。升级时同步更换下载地址与校验值。不要部署 latest。

## 首次安装（人工）

1. 通过可信渠道核对服务器 SSH 主机密钥和主机名 ARTS-JP-HND-01。检查 Docker、Compose v2+、磁盘和内存余量，确认外部网络存在、端口空闲、目录和容器名未被使用。私有镜像需要部署用户预先登录 GHCR。先在隔离环境确认镜像启动、CLI 授权、工具隔离和目标模型可用。
2. 使用已审核发布版本对应的 compose.yaml，复制到新建的 /docker/antigravity-proxy。不要复制开发机账号或旧配置。在该目录用 Bash 准备全新数据目录和密钥：

~~~bash
set -eu
umask 077
test ! -e .env && test ! -e data || exit 1
install -d -m 700 -o 65532 -g 65532 data
read -rp '已核对的 release tag: ' tag
[[ $tag =~ ^v[0-9]+[.][0-9]+[.][0-9]+-b[0-9]+-[a-f0-9]{6}$ ]]
printf 'AG_TAG=%s\nAG_API_KEY=%s\nAG_WEB_PASSWORD=%s\nACCOUNTS=default\n' "$tag" "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" > .env
docker compose config --quiet
docker compose pull
~~~

3. 核对镜像 org.opencontainers.image.revision 与 Release 对应的完整 commit，并核查 GHCR 摘要。确认后运行 docker compose run --rm antigravity-proxy login default。远程无桌面回调和重启后的授权持久化未经验证；若授权失败，停止上线，不复制私人 Token。凭据留在服务器受限目录，不在工单、日志或聊天中粘贴。
4. 运行 docker compose up -d --wait，检查 /healthz、控制台模型列表和经批准的推理验收项后再接入流量。1Panel 反代目标为 http://antigravity-proxy:8317，禁用 SSE 缓冲，设置 TLS 及访问控制，管理端仅向管理员开放。容器限额为 384 MiB、0.75 CPU，实际容量待测。

## 后续更新与回滚

- 在 GitHub production 环境设置必需审核人和仅 master 的部署规则。配置 DEPLOY_HOST、DEPLOY_PORT（默认 22）、DEPLOY_USER、DEPLOY_SSH_KEY、DEPLOY_KNOWN_HOSTS（可信渠道核对的完整 known_hosts 条目）。当前工作流使用直连和独立受限密钥。服务器端须将 scripts/deploy.sh 安装为 /docker/antigravity-proxy/deploy.sh（root:root，0700），在 authorized_keys 中为专用公钥指定 restrict,command="/docker/antigravity-proxy/deploy.sh"。工作流只传递版本和提交，远端脚本变更需管理员审核后手动同步。
- 默认手动触发 Deploy to JP-HND-01，填写已发布标签。仅在完成隔离验收后才考虑设置 ENABLE_AUTO_DEPLOY=true；还需开启镜像发布，且仅 master 推送的成功流水线触发自动更新。
- scripts/deploy.sh 仅更新已运行的独立项目。依赖 bash、flock、curl、Docker Compose；保留原 .env、数据和旧镜像。AG_TAG 必须是唯一一行不带引号的固定版本。不要在 shell 导出覆盖 Compose 的同名变量。服务器 compose.yaml 不自动同步，版本变更需单独审核。
- 部署前核对项目、目录、端口、当前健康状态和镜像提交，隔离运行 agy acp --help。替换容器后检查 Compose 健康与 HTTP 存活；失败尝试切回原版本。可能短暂中断。健康检查不覆盖模型层，主机断电、任务中断或回滚失败需人工核对实际容器与 .env。可用原发布标签手动恢复 AG_TAG 并运行 docker compose up -d --pull never --wait。镜像回滚不恢复数据；更新前另做加密备份。
