# vbox

这是 GitHub `neko233-com/vbox` 项目。本机 Windows 验证使用的检出路径是
`C:\Users\14170\Desktop\Code\neko233-Projects\vbox`。

**轻量级 Docker Desktop 平替，专注本地开发。**

vbox 是一个基于 Rust 的单机 OCI 容器运行器和管理界面，面向希望拉取、运行容器，却不想安装完整桌面容器套件的开发者：更少的附加功能、没有广告、没有账号流程，也不需要常驻的桌面应用。

vbox 采用更小的功能范围和原生进程运行方式，目标是相较于完整的桌面容器栈减少启动时间与资源开销。当前仍处于 MVP 阶段，性能基准和兼容性会持续演进。

[English documentation / 英文文档](README.md)

## 为什么是 vbox？

- **更轻量：** 一个原生二进制；浏览器界面和管理 API 只在需要时启动。
- **性能导向：** 本地镜像和容器直接使用进程运行器，不依赖大型桌面应用层，目标是在聚焦的本地工作负载中降低启动延迟和资源占用。
- **功能聚焦：** 专注 OCI 镜像拉取、容器运行和本地状态管理。
- **本地优先：** 默认将数据和管理能力留在本机，管理服务默认只监听回环地址。
- **Docker 兼容命令面：** vbox 可以替代本机 `docker` 命令，不启动也不依赖 Docker Desktop 或 Docker daemon。

## 当前状态

Windows Linux 容器 helper 使用隐藏进程标志。重启监督会退避，并在快速
连续失败后熔断，不会无限闪烁终端。修复服务后执行 vbox start NAME
即可手动重试。

vbox 是一个面向单机本地开发的 Docker 兼容运行时。现有 Dockerfile 可以不改直接使用 `vbox build` 构建；Windows 安装脚本默认还会在同一目录安装指向 vbox 的 `docker.exe` 别名。Swarm 等多机编排平台不在范围内。

使用相同 tag 重建镜像时，vbox 会把镜像 layer digest 纳入 Windows WSL2 rootfs
缓存键；重新创建容器会使用新的文件系统，不会复用旧 tag 的过期展开目录。
`vbox exec` 会直接共享运行中容器的 rootfs，不会重复挂载设备或 volume 路径。
Windows WSL2 runtime 还会按容器 rootfs 清理脱离主进程的 daemon 子进程，
因此 `svnserve -d` 这类服务不会在 auto-remove 容器退出后继续占用主机端口。
带有 `--restart` 的后台容器由独立的 vbox 监督进程托管，因此短生命周期的
`vbox run` 命令退出后，重启策略仍然有效。手动执行 `vbox stop` 会记录为主动
停止，不会被 `unless-stopped` 策略重新拉起。

## 功能

- 从 Docker Registry v2 和 OCI registry 拉取镜像。
- 下载并校验镜像 manifest、config 和 layer 的 SHA-256 digest。
- 将 gzip 或 zstd 压缩的 tar layer 解压为本地 root filesystem。
- 创建、运行、查看、启动、停止、进入、查看日志和删除容器。
- 使用 `HOST:CONTAINER` 映射发布主机端口。
- 使用 `HOST:CONTAINER[:ro]` 将主机目录绑定到容器，并支持只读挂载。
- 设置容器环境变量，并覆盖镜像 entrypoint。
- 支持 Dockerfile `USER`、`WORKDIR`、`RUN --mount`、`.dockerignore`、多阶段 `COPY` 和常用 build arg。
- 支持常用 Compose 项目；不修改 Compose 文件即可使用 `docker compose` 或 `vbox compose`。
- 支持常见自动化参数，例如 `docker ps -q --filter ... --format ...`，以及带环境变量、工作目录和用户覆盖的 `docker compose exec`。
- 提供常用镜像、构建、容器、volume、network、exec 的 Docker Engine 兼容 API。
- 在 Windows 上运行 Windows 原生进程。
- 在 Windows 上通过 vbox 管理的独立 WSL2 runtime 运行 Linux 镜像。
- 在 Linux 上通过主机原生进程/chroot 路径运行匹配的 Linux 镜像。
- 提供本地浏览器管理界面、HTTP API、OpenAPI schema 和 agent tool schema。
- 为脚本及 AI/agent 集成提供 JSON 诊断信息。

## 环境要求

- Rust stable 和 Cargo：<https://rustup.rs/>
- Windows：PowerShell 5.1+ 或 PowerShell 7。运行 Linux 镜像需要 WSL2。
- Linux/macOS：POSIX shell，以及 `cp`、`mkdir`、`chmod`。

## 安装

安装脚本会从当前 checkout 构建 vbox，不会下载远程 release，也不会安装 Docker Desktop。

### Windows

在仓库根目录打开 PowerShell，执行：

```powershell
Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass
.\install.ps1
```

默认安装到 `$env:LOCALAPPDATA\vbox\bin`，并添加到当前用户的 `PATH`。安装 vbox 本身通常不需要管理员权限。安装完成后请打开新的终端窗口：

```powershell
vbox --help
vbox --version
```

Windows 安装脚本默认会在 `vbox.exe` 旁边安装 `docker.exe`，因此现有脚本可以继续调用 `docker`，实际由 vbox 运行。若不需要别名，使用 `-NoDockerAlias`。

常用选项：

```powershell
.\install.ps1 -InstallDir 'D:\Tools\vbox\bin'
.\install.ps1 -NoPathUpdate
.\install.ps1 -SkipBuild
.\install.ps1 -SkipWslSetup
```

如果 WSL2 尚未就绪，`install.ps1` 会请求 Windows 标准 WSL 安装流程，Windows 可能要求重启。使用 `-SkipWslSetup` 可以跳过检查。第一次运行 Linux 镜像时，vbox 会导入小型的 `vbox-runtime` 管理 distro；它不会使用 `docker-desktop` distro。

### Linux 和 macOS

```sh
chmod +x ./install.sh
./install.sh
export PATH="$HOME/.local/bin:$PATH"
vbox --help
```

安装到自定义前缀，或复用已有的 release 构建：

```sh
./install.sh --prefix "$HOME/.local"
./install.sh --skip-build --prefix "$HOME/.local"
```

脚本无法修改父 shell 的 `PATH`。如果希望每次打开终端都能使用 `vbox`，请把 `$HOME/.local/bin` 加入 shell profile。也可以使用 `VBOX_INSTALL_PREFIX` 设置默认前缀。

## 快速开始

先查看当前构建实际暴露的命令：

```sh
vbox --help
vbox --version
vbox <subcommand> --help
```

拉取并运行镜像：

```sh
vbox pull alpine:latest
vbox run alpine:latest echo "hello from vbox"
```

如果 registry 暂时不可用，可以直接导入 Docker `save` 生成的离线归档：

```powershell
vbox load --input .\gitsss-image.tar
vbox run --volume 'C:\gitsss-data:/data' gitsss/gitsss:latest
```

不改 Dockerfile，直接构建：

```sh
vbox build --tag example/app:local .
# 主机与镜像平台不同时，显式选择 Docker/OCI manifest 平台。
vbox build --platform linux/amd64 --tag example/app:local .
```

不改 Compose 文件，直接运行：

```sh
vbox compose -f compose.yaml up -d
vbox compose -f compose.yaml ps
vbox compose -f compose.yaml logs --tail=50
vbox compose -f compose.yaml down
```

Windows 安装器提供的 `docker.exe` 别名也接受同样的命令：

```powershell
docker compose -f compose.yaml up -d
```

如果镜像位于私有 registry，vbox 会读取 `VBOX_REGISTRY_USERNAME` 和
`VBOX_REGISTRY_PASSWORD`，或者读取 `$HOME/.docker/config.json` 中匹配 registry
的 `auths` 项。vbox 不会调用 Docker credential helper。

后台运行一个命名容器，查看并清理：

```sh
vbox run --detach --name demo alpine:latest
vbox ps
vbox inspect demo
vbox logs demo
vbox stop demo
vbox rm demo
```

查看或删除本地镜像：

```sh
vbox images
vbox rmi alpine:latest
```

设置环境变量并发布端口：

```sh
vbox run --detach \
  --name web \
  --env APP_ENV=local \
  --publish 8080:80 \
  nginx:latest
```

在 PowerShell 中可以写成一行，或使用 PowerShell 的反引号换行。

将主机目录持久化挂载到 Linux 容器：

```powershell
vbox run --detach --name gitsss `
  --volume 'C:\gitsss-data:/data' `
  --publish 3000:3000 `
  --entrypoint /usr/local/bin/gitsss `
  gitsss/gitsss:latest web --port 3000
```

Windows 上的 Linux 容器通过 `vbox-runtime` WSL2 distro 运行；vbox 会把
Windows 主机路径转换为 WSL 路径，执行 bind mount，并在容器进程退出时卸载。
`:ro` 会将绑定挂载重新挂载为只读。

## GitSSS 集成

GitSSS 的 Docker-free 本机验证使用本 checkout：
`C:\Users\14170\Desktop\Code\neko233-Projects\vbox`，对应 GitHub
仓库 `github.com/neko233-com/vbox`。从 GitSSS 根目录运行
`tools\vbox\gitsss.ps1` 可检查、拉取、安装、验证、查看日志、停止或删除
容器。该集成不会使用 Oracle VirtualBox 或 Vagrant。

## 清理和启动

安装脚本默认会持久化用户 PATH、让当前安装进程立即生效，并注册隐藏的开机
启动项。Windows 使用 vbox-management 登录任务；Linux 优先使用 user
systemd service，否则使用不打开终端的桌面自启动项。使用 NoAutoStart 或
no-autostart 可关闭。vbox startup 是幂等的开机入口，会启动管理服务和带
重启策略的容器。

清理不会触碰命名 volume：

    vbox system prune
    vbox system prune --force
    vbox system prune --force --all

## 浏览器界面和本地 API

启动可选的管理服务：

```sh
vbox server start
```

浏览器打开 <http://127.0.0.1:8765/>。管理服务提供本地界面、容器/镜像操作、日志、诊断和 agent 相关接口：

- OpenAPI schema：<http://127.0.0.1:8765/openapi.json>
- Agent tools：<http://127.0.0.1:8765/api/v1/agent/tools>
- 健康检查：<http://127.0.0.1:8765/api/v1/health>

后台服务管理：

```sh
vbox server status
vbox server stop
```

需要让 Docker 客户端或 Compose 通过 Docker Engine API 连接时：

```sh
vbox server start --docker-api
export DOCKER_HOST=tcp://127.0.0.1:2375
```

PowerShell：

```powershell
vbox server start --docker-api
$env:DOCKER_HOST = 'tcp://127.0.0.1:2375'
```

默认回环服务不需要密码。如果要监听非回环地址，则必须启用认证：

```sh
VBOX_ADMIN_PASSWORD='change-me' \
  vbox server start --bind 0.0.0.0:8765 --auth
```

PowerShell：

```powershell
$env:VBOX_ADMIN_PASSWORD = 'change-me'
vbox server start --bind 0.0.0.0:8765 --auth
```

可以使用 `VBOX_JWT_SECRET` 覆盖 JWT 签名密钥。管理 API 是运维接口，不应直接暴露到公网；请配合防火墙，以及必要时的 TLS 或反向代理使用。

机器可读诊断：

```sh
vbox doctor --json
vbox agent schema
vbox agent doctor
```

## 运行时和平台说明

当前运行时保持小型化，并按平台采用不同路径：

| 平台 | 当前行为 |
| --- | --- |
| Windows + Windows 镜像 | 使用 Windows 原生进程运行，不经过 WSL2。 |
| Windows + Linux 镜像 | 使用 vbox 管理的 `vbox-runtime` WSL2 distro。 |
| Linux + 匹配的 Linux 镜像 | 使用原生进程路径，并在权限允许时使用 `chroot`。 |
| macOS + Linux 镜像 | 当前尚不能运行 Linux ELF 镜像。 |

Windows 上运行 Linux 镜像时，端口发布使用一个小型主机侧 proxy，将 Windows 主机连接到 WSL2 runtime。随着 MVP 演进，运行时和命令行为可能变化；请以 `vbox doctor` 和当前版本的 `--help` 输出为准。

## 兼容性边界

Dockerfile、镜像、volume、容器、常用 Compose 操作和常用 Docker Engine API 是 vbox 的兼容契约。vbox 不提供 Docker Desktop、Swarm、Kubernetes 或多机控制面；资源限制隔离、其他 network driver、rootless 安全配置以及编排平台专用的 Compose 扩展仍取决于平台和实现。

`vbox build --platform OS/ARCH[/VARIANT]` 会选择匹配的 OCI manifest 并校验镜像配置。请求的平台必须能被当前运行时执行；Windows 上的 Linux 镜像使用 vbox 管理的 WSL2 运行时。

将命令用于自动化前，请先执行 `vbox <subcommand> --help`。

## 安全提示

vbox 不是安全沙箱。除非已经针对你的环境审计当前实现，否则不要将这个 MVP 用于不可信代码、生产多租户或需要强主机隔离保证的工作负载。主机路径、环境变量、子进程权限和网络访问都可能暴露主机。

管理 API 默认只监听回环地址，并拒绝未认证的非回环监听。如果启用外部访问，请使用强密码、网络访问控制，并审查 API 的暴露范围。

## 构建与验证

```sh
cargo fmt --check
cargo test
cargo build --release
./target/release/vbox --help
```

Windows：

```powershell
cargo fmt --check
cargo test
cargo build --release
.\target\release\vbox.exe --help
```

## 卸载

安装脚本有意不提供自动卸载命令。请删除安装目录中的二进制文件；如果安装时修改了当前用户的 `PATH`，也请手动移除对应目录。

Windows：

```powershell
Remove-Item "$env:LOCALAPPDATA\vbox\bin\vbox.exe"
```

Linux/macOS：

```sh
rm "$HOME/.local/bin/vbox"
```

## License

请参阅 [LICENSE](LICENSE)。
