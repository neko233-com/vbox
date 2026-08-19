# vbox

Rust 实现的 Docker-compatible MVP。面向本地开发、实验、教学；不是 Docker Engine 替代品。

Rust Docker-compatible MVP. Intended for local development, experiments, and learning; not a replacement for Docker Engine.

## 项目定位 / Positioning

“Docker-compatible”仅表示复用部分 Docker 风格的命令、镜像/容器概念或参数形状，具体以当前二进制的 `--help` 和源码实现为准。它不表示支持完整 Docker CLI、Docker API、OCI 生态或 Docker Desktop。

“Docker-compatible” means only that vbox may reuse selected Docker-like commands, image/container concepts, or argument shapes. Treat `--help` and the source implementation as the contract. It does not mean full Docker CLI, Docker API, OCI ecosystem, or Docker Desktop compatibility.

## 当前实现能力 / Current MVP capability

| 范围 / Area | 现状 / Current scope |
| --- | --- |
| 构建 / Build | Rust stable + Cargo 构建本地 release 二进制。 |
| 安装 / Install | `install.ps1` 支持 Windows 用户目录安装；`install.sh` 支持 Linux/macOS 用户目录安装。 |
| 镜像 / Images | 从 Docker Registry v2 / OCI registry 拉取 manifest、config、layer；校验 layer SHA-256，解压 tar/gzip/zstd，生成本地 rootfs。 |
| CLI / CLI | `info`、`pull`、`images`、`rmi`、`create`、`run`、`ps`、`inspect`、`start`、`stop`、`exec`、`logs`、`rm`。 |
| 运行时 / Runtime | 单机、本地原生进程 runner；Linux host + Linux image 使用 `chroot`（通常需要 root），Windows 仅运行 Windows-native image/process。 |
| 兼容性 / Compatibility | 仅覆盖上述 Docker-like 子集；参数、错误码、输出格式、镜像格式不承诺完全一致。 |
| 安全边界 / Security boundary | 无 namespaces/cgroups/seccomp 等强隔离；不要运行不可信镜像、脚本或用户输入。 |

安装脚本只负责构建和复制 CLI，不创建虚拟机、WSL 环境、网络、卷或容器运行时。运行时能力随版本演进；先执行 `vbox --help`，不要依据 Docker 命令名推断 vbox 已支持同等行为。

The installer only builds and copies the CLI. It does not create a VM, WSL environment, network, volume, or container runtime. Runtime features evolve with the source. Run `vbox --help` first; a Docker-shaped command name does not imply identical behavior.

## 安装 / Installation

### 前置条件 / Prerequisites

- Rust stable and Cargo: <https://rustup.rs/>
- Windows: PowerShell 5.1+ or PowerShell 7. 管理员权限通常不需要 / Administrator rights are normally not required.
- Linux/macOS: POSIX shell and `cp`/`mkdir`/`chmod`.

安装脚本从仓库根目录构建 `cargo build --release`，然后安装 `target/release/vbox`（Windows 为 `target/release/vbox.exe`）。仓库根目录必须包含 `Cargo.toml`，并生成名为 `vbox` 的可执行目标。

Scripts build with `cargo build --release`, then install `target/release/vbox` (`target/release/vbox.exe` on Windows). Repository root must contain `Cargo.toml` and produce an executable target named `vbox`.

### Windows（重点） / Windows (重点)

在仓库根目录打开 PowerShell：

From repository root, open PowerShell:

```powershell
# 仅当前 PowerShell 进程放宽脚本执行策略（如组织策略允许）
Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass
.\install.ps1
```

默认安装到 `$env:LOCALAPPDATA\vbox\bin`，并写入当前用户的 PATH；不要求管理员权限。安装完成后打开新的 PowerShell/终端窗口，再执行：

Default destination is `$env:LOCALAPPDATA\vbox\bin`; the installer adds it to the current user's PATH and normally needs no administrator rights. Open a new PowerShell/terminal after installation:

```powershell
vbox --help
vbox --version
```

自定义目录或不修改 PATH：

Custom destination or no PATH update:

```powershell
.\install.ps1 -InstallDir 'D:\Tools\vbox\bin'
.\install.ps1 -NoPathUpdate
```

如果当前窗口仍提示“找不到 vbox”，使用新窗口，或直接调用完整路径：

If the current window still says that `vbox` is not recognized, use a new window or call the full path:

```powershell
& "$env:LOCALAPPDATA\vbox\bin\vbox.exe" --help
```

`install.ps1` 只安装 CLI。Windows 能否运行 Linux 镜像、是否需要 WSL2/Hyper-V/虚拟机，取决于 vbox 当前运行时实现；脚本不会自动配置这些组件。

`install.ps1` installs only the CLI. Whether Linux images can run on Windows, and whether WSL2/Hyper-V/a VM is needed, depends on the current vbox runtime. The script does not configure those components.

### Linux / macOS

```sh
chmod +x ./install.sh
./install.sh
export PATH="$HOME/.local/bin:$PATH"
vbox --help
```

自定义前缀或复用已有 release 构建：

Custom prefix or reuse an existing release build:

```sh
./install.sh --prefix "$HOME/.local"
./install.sh --skip-build --prefix "$HOME/.local"
```

脚本不会修改父 shell 的 PATH；请将 `$HOME/.local/bin` 加入 shell 配置文件，或每次按上例导出。`VBOX_INSTALL_PREFIX` 也可设置默认前缀。

The script cannot modify its parent shell's PATH. Add `$HOME/.local/bin` to your shell profile or export it as above. `VBOX_INSTALL_PREFIX` can set the default prefix.

## 命令示例 / Command examples

先查看当前版本实际暴露的命令：

Inspect the commands exposed by the current build first:

```sh
vbox --help
vbox --version
vbox <subcommand> --help
```

当前 CLI 已实现以下 Docker-like MVP 工作流：拉取镜像、查看/删除镜像、创建/运行/查看/启动/停止/执行/查看日志/删除容器、查看本地信息。

Current CLI implements the following Docker-like MVP workflow: pull, inspect/list/remove images; create/run/list/start/stop/exec/log/remove containers; and show local info.

```sh
# 拉取镜像 / Pull an image
vbox pull alpine:latest

# 运行镜像 / Run an image
vbox run IMAGE [COMMAND ...]

# 查看容器 / List containers
vbox ps
vbox ps --all

# 查看本地镜像 / List local images
vbox images

# 后台运行、查看日志、停止、删除 / Run detached, inspect logs, stop, remove
vbox run --detach --name demo alpine:latest
vbox logs demo
vbox stop demo
vbox rm demo
```

当前版本不提供 `docker build` 等 Dockerfile 构建命令；`vbox pull` 需要 registry 中已有镜像。示例中的 `IMAGE`、选项名不代表 Docker 端到端兼容；以 `vbox <subcommand> --help` 为准。

This version does not provide `docker build` or other Dockerfile build commands; `vbox pull` expects an image already present in a registry. The `IMAGE` and option names above do not promise end-to-end Docker compatibility. Use `vbox <subcommand> --help` as the source of truth.

## 明确边界 / Explicit boundaries

当前 vbox 是单机 MVP，不等价于 Docker 全生态：

Current vbox is a single-host MVP and is not equivalent to the Docker ecosystem:

- 不承诺完整 Docker CLI/API、Compose、Swarm、Kubernetes、Docker Desktop、registry 登录/凭据流程。
- 不承诺完整 OCI/Docker 镜像格式、layer/cache、私有 registry、签名/供应链验证。
- 不承诺 Docker 的网络、DNS、端口发布、卷/挂载、资源限制、日志、健康检查、rootless 行为。
- 不承诺 Linux namespaces、cgroups、seccomp、AppArmor、Capabilities、用户/文件系统隔离等安全语义。
- 不承诺跨平台镜像可直接运行；Windows 原生进程和 Linux 容器是不同运行时问题。

- No promise of full Docker CLI/API, Compose, Swarm, Kubernetes, Docker Desktop, or registry login/credential flows.
- No promise of complete OCI/Docker image formats, layers/cache, private registries, signing, or supply-chain verification.
- No promise of Docker-equivalent networking, DNS, port publishing, volumes/mounts, resource limits, logs, health checks, or rootless behavior.
- No promise of Linux namespace, cgroup, seccomp, AppArmor, capability, user, or filesystem isolation semantics.
- No promise that an image runs unchanged across platforms; Windows-native processes and Linux containers are different runtime problems.

Linux 镜像运行目前依赖宿主机 `chroot`，需要相应权限；macOS/Windows 不执行 Linux ELF 镜像。Windows 重点是 CLI、Registry、镜像存储和 Windows-native 进程路径，不是隐式安装 WSL2/Hyper-V。

Running Linux images currently depends on host `chroot` and suitable permissions; macOS/Windows do not execute Linux ELF images. Windows focus is the CLI, registry client, image store, and Windows-native process path—not implicit WSL2/Hyper-V installation.

安全提示 / Security note: vbox 不是安全沙箱。除非你已审计当前版本的隔离实现，否则不要把它用于不可信代码、生产多租户或需要宿主机安全保证的场景。主机路径挂载、环境变量、子进程权限、网络访问均应视为潜在宿主机暴露面。

vbox is not a security sandbox. Unless you have audited the current isolation implementation, do not use it for untrusted code, production multi-tenancy, or workloads requiring host-security guarantees. Host mounts, environment variables, child-process permissions, and network access may expose the host.

## 构建与发布 / Build and release

本地验证 / Local verification:

```sh
cargo fmt --check
cargo test
cargo build --release
./target/release/vbox --help
```

Windows 对应 / Windows equivalent:

```powershell
cargo fmt --check
cargo test
cargo build --release
.\target\release\vbox.exe --help
```

发布建议流程 / Recommended release flow:

1. 更新版本号，确认 `cargo fmt --check`、`cargo test`、`cargo build --release` 通过。
2. 在干净 checkout 上构建 Linux、macOS、Windows 目标；按目标平台打包 `vbox`/`vbox.exe`。
3. 为每个 artifact 生成 SHA-256 校验值，必要时签名；同时发布版本说明和兼容性边界。
4. 创建并推送版本 tag，例如 `v0.1.0`，将二进制、校验文件、README、许可证放入 release。
5. 发布后用干净环境执行 `vbox --version`、`vbox --help` 和最小 smoke test。

1. Bump the version and pass `cargo fmt --check`, `cargo test`, and `cargo build --release`.
2. Build on clean checkouts for Linux, macOS, and Windows; package `vbox`/`vbox.exe` per target.
3. Generate SHA-256 checksums for every artifact and sign when required; publish release notes and compatibility boundaries.
4. Create and push a version tag such as `v0.1.0`; attach binaries, checksums, README, and license.
5. After publishing, run `vbox --version`, `vbox --help`, and a minimal smoke test in a clean environment.

安装脚本面向“从源码 checkout 安装”。它不下载远端 release，也不替代 CI/CD；如需 release 安装器，应另行提供按平台校验 checksum/签名的下载流程。

Installers are for installing from a source checkout. They do not download remote releases or replace CI/CD. A release installer should be a separate, platform-aware flow that verifies checksums/signatures.

## 卸载 / Uninstall

脚本当前不执行卸载，以避免误删用户目录。手动删除安装目录中的二进制，并从用户 PATH 中移除对应目录：

The scripts do not uninstall, avoiding accidental deletion of user directories. Remove the binary from the install directory and remove that directory from the user PATH:

```powershell
Remove-Item "$env:LOCALAPPDATA\vbox\bin\vbox.exe"
```

```sh
rm "$HOME/.local/bin/vbox"
```

## License / 许可证

以仓库许可证文件为准。 / See the repository license file.
