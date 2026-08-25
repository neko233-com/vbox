# vbox

**A lightweight Docker Desktop alternative for local development.**

vbox is a small, Rust-based, single-host OCI container runner and management UI. It is designed for developers who want to pull and run containers without installing a full desktop suite: fewer bundled features, no advertising, no account flow, and no always-on desktop application.

The smaller scope and native process-based runtime are intended to reduce startup and resource overhead compared with a full desktop container stack. vbox is an early MVP, so benchmark results and compatibility are still evolving.

[中文文档 / Chinese documentation](README.zh-CN.md)

This is the `neko233-com/vbox` repository. The local Windows checkout used for
gitsss validation is `C:\Users\14170\Desktop\Code\neko233-Projects\vbox`.

## Why vbox?

- **Lightweight:** one native binary, with the browser UI and management API started only when needed.
- **Performance-oriented:** local images and containers use a direct process runner instead of a large desktop application layer, targeting lower startup latency and resource usage for focused local workloads.
- **Focused:** the project concentrates on pulling OCI images, running containers, and inspecting local state.
- **Local-first:** data and management stay on the local machine by default; the management server binds to loopback by default.
- **Docker-compatible command surface:** vbox replaces the local `docker` executable without starting or depending on Docker Desktop or a Docker daemon.

## Current status

Windows Linux-container helpers use hidden process creation flags. Restart
supervision backs off and trips a rapid-failure circuit breaker instead of
flashing a terminal forever. After fixing a failed service, run vbox start NAME
to retry it manually.

vbox is an active local Docker-compatible runtime. Existing Dockerfiles can be built without edits with `vbox build`, and the Windows installer also installs a `docker.exe` alias that points to the same binary. The runtime is intentionally single-host; orchestration platforms remain outside its scope.

Rebuilding a tag with changed layer contents invalidates the managed WSL2 rootfs
cache using the image's layer digests, so a container recreated from the same tag
uses the new filesystem instead of a stale extracted rootfs. `vbox exec` also
shares the live container rootfs without remounting device or volume paths.
The Windows WSL2 runtime also cleans up daemonized child processes by their
container rootfs, so services such as `svnserve -d` cannot leak a host port
after an auto-removed container exits.
Transient WSL service-socket disconnects during large Dockerfile builds are
retried with exponential backoff before the build is reported as failed.
Detached containers with `--restart` are supervised by an independent vbox
process, so the restart policy survives the short-lived `vbox run` command.
Manual `vbox stop` records an intentional stop and will not be undone by an
`unless-stopped` policy.

## Features

- Pull images from Docker Registry v2 and OCI registries.
- Download and verify image manifests, configs, and layers with SHA-256 digests.
- Extract tar layers compressed with gzip or zstd into a local root filesystem.
- Create, run, inspect, start, stop, exec into, view logs for, and remove containers.
- Publish host ports with `HOST:CONTAINER` mappings.
- Bind persistent host directories with `HOST:CONTAINER[:ro]` volume mappings.
- Set container environment variables and override the image entrypoint.
- Honor Dockerfile `USER`, `WORKDIR`, `RUN --mount`, `.dockerignore`, multi-stage `COPY`, and common build arguments.
- Run common Compose projects with `docker compose` or `vbox compose` without changing the Compose file.
- Support common Docker automation flags such as `docker ps -q --filter ... --format ...` and `docker compose exec` with environment, workdir, and user overrides.
- Expose a Docker Engine-compatible API for common image, build, container, volume, network, and exec workflows.
- Run Windows-native processes on Windows.
- Run Linux images on Windows through a separate, vbox-managed WSL2 runtime.
- Run matching Linux images on Linux through the host's native process/chroot path.
- Expose a local browser management UI, HTTP API, OpenAPI schema, and agent tool schema.
- Provide JSON diagnostics for scripts and AI/agent integrations.

## Requirements

- Rust stable and Cargo: <https://rustup.rs/>
- Windows: PowerShell 5.1+ or PowerShell 7. Linux image execution requires WSL2.
- Linux/macOS: a POSIX shell plus `cp`, `mkdir`, and `chmod`.

## Installation

The installers build vbox from the current checkout. They do not download remote release artifacts or install Docker Desktop.

### Windows

From the repository root, open PowerShell and run:

```powershell
Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass
.\install.ps1
```

The default destination is `$env:LOCALAPPDATA\vbox\bin`. The installer adds it to the current user's `PATH`; administrator rights are normally not required for the vbox installation itself. Open a new terminal after installation:

```powershell
vbox --help
vbox --version
```

The Windows installer also places `docker.exe` beside `vbox.exe` by default, so
existing scripts can keep invoking `docker` while the vbox runtime handles the
request. Use `-NoDockerAlias` only when that alias is not wanted.

Useful options:

```powershell
.\install.ps1 -InstallDir 'D:\Tools\vbox\bin'
.\install.ps1 -NoPathUpdate
.\install.ps1 -SkipBuild
.\install.ps1 -SkipWslSetup
```

When WSL2 is not ready, `install.ps1` requests the standard Windows WSL installation and Windows may ask for a reboot. Use `-SkipWslSetup` to skip that check. The first Linux-image run imports the small managed `vbox-runtime` distro; it does not use the `docker-desktop` distro.

### Linux and macOS

```sh
chmod +x ./install.sh
./install.sh
export PATH="$HOME/.local/bin:$PATH"
vbox --help
```

Install into a custom prefix or reuse an existing release build:

```sh
./install.sh --prefix "$HOME/.local"
./install.sh --skip-build --prefix "$HOME/.local"
```

The script cannot change the parent shell's `PATH`. Add `$HOME/.local/bin` to your shell profile if you want the command available in every new terminal. `VBOX_INSTALL_PREFIX` can set the default prefix.

## Quick start

Inspect the commands exposed by the current build first:

```sh
vbox --help
vbox --version
vbox <subcommand> --help
```

Pull and run an image:

```sh
vbox pull alpine:latest
vbox run alpine:latest echo "hello from vbox"
```

When a registry is unavailable, import a Docker `save` archive directly:

```powershell
vbox load --input .\gitsss-image.tar
vbox run --volume 'C:\gitsss-data:/data' gitsss/gitsss:latest
```

Build an unchanged Dockerfile without Docker:

```sh
vbox build --tag example/app:local .
# Select a Docker/OCI manifest platform when the host differs from the image.
vbox build --platform linux/amd64 --tag example/app:local .
```

Run an unchanged Compose project without Docker:

```sh
vbox compose -f compose.yaml up -d
vbox compose -f compose.yaml ps
vbox compose -f compose.yaml logs --tail=50
vbox compose -f compose.yaml down
```

On Windows, the installed `docker.exe` alias accepts the same command:

```powershell
docker compose -f compose.yaml up -d
```

For a private registry, vbox reads `VBOX_REGISTRY_USERNAME` and
`VBOX_REGISTRY_PASSWORD`, or the matching `auths` entry in
`$HOME/.docker/config.json`. Docker credential helpers are not invoked.

Run a named container in the background, inspect it, and clean it up:

```sh
vbox run --detach --name demo alpine:latest
vbox ps
vbox inspect demo
vbox logs demo
vbox stop demo
vbox rm demo
```

List or remove local images:

```sh
vbox images
vbox rmi alpine:latest
```

Run with an environment variable and a published port:

```sh
vbox run --detach \
  --name web \
  --env APP_ENV=local \
  --publish 8080:80 \
  nginx:latest
```

On PowerShell, use the same command on one line or PowerShell's backtick for line continuation.

Bind a persistent host directory into a Linux container:

```powershell
vbox run --detach --name gitsss `
  --volume 'C:\gitsss-data:/data' `
  --publish 3000:3000 `
  --entrypoint /usr/local/bin/gitsss `
  gitsss/gitsss:latest web --port 3000
```

On Windows, Linux containers use the managed `vbox-runtime` WSL2 distro. The
volume source is converted to its WSL-mounted host path, bind-mounted into the
container root, and unmounted when the process exits. `:ro` remounts the bind
mount read-only.

## GitSSS integration

The GitSSS repository uses this project as its Docker-free local validation
provider. From `C:\Users\14170\Desktop\Code\neko233-Projects\gitsss`, run
`tools\vbox\gitsss.ps1` to check, pull, install, verify, inspect logs, stop,
or remove a GitSSS container. The helper identifies this provider as
`github.com/neko233-com/vbox` and stores GitSSS data in a host directory so
restarts do not reset the application state.

## Cleanup and startup

Installers persist the user PATH, activate it for the installer process, and
register a hidden startup entry by default. Windows uses the vbox-management
logon task. Linux uses a user systemd service when available, otherwise a
non-terminal desktop autostart entry. Use NoAutoStart or no-autostart to opt
out. vbox startup is the idempotent boot entry point for the management server
and restart-policy containers.

Clean disposable state without touching named volumes:

    vbox system prune
    vbox system prune --force
    vbox system prune --force --all

## Browser UI and local API

Start the optional management server:

```sh
vbox server start
```

Open <http://127.0.0.1:8765/> in a browser. The server provides the local UI, container/image operations, logs, diagnostics, and agent-oriented endpoints:

- OpenAPI schema: <http://127.0.0.1:8765/openapi.json>
- Agent tools: <http://127.0.0.1:8765/api/v1/agent/tools>
- Health check: <http://127.0.0.1:8765/api/v1/health>

Manage the background server with:

```sh
vbox server status
vbox server stop
```

For Docker clients or Compose implementations that speak the Docker Engine
API, start the local compatibility endpoint and point the client at it:

```sh
vbox server start --docker-api
export DOCKER_HOST=tcp://127.0.0.1:2375
```

PowerShell:

```powershell
vbox server start --docker-api
$env:DOCKER_HOST = 'tcp://127.0.0.1:2375'
```

The default loopback server does not require a password. To listen on a non-loopback address, authentication is required:

```sh
VBOX_ADMIN_PASSWORD='change-me' \
  vbox server start --bind 0.0.0.0:8765 --auth
```

PowerShell:

```powershell
$env:VBOX_ADMIN_PASSWORD = 'change-me'
vbox server start --bind 0.0.0.0:8765 --auth
```

`VBOX_JWT_SECRET` can override the JWT signing secret. The management API is an operational interface; do not expose it directly to the public internet. Use a firewall and, where appropriate, TLS or a reverse proxy.

For machine-readable diagnostics:

```sh
vbox doctor --json
vbox agent schema
vbox agent doctor
```

## Runtime and platform notes

The current runtime is intentionally small and platform-specific:

| Platform | Current behavior |
| --- | --- |
| Windows + Windows image | Runs a Windows-native process without WSL2. |
| Windows + Linux image | Uses the managed `vbox-runtime` WSL2 distro. |
| Linux + matching Linux image | Uses the native process path and `chroot` where permissions allow. |
| macOS + Linux image | Linux ELF images are not currently executed. |

On Windows, port publishing for Linux images uses a small host-side proxy to connect the Windows host to the WSL2 runtime. The runtime and command behavior can change as the MVP develops; use `vbox doctor` and the current `--help` output as the source of truth.

## Compatibility boundaries

The Dockerfile, image, volume, container, common Compose actions, and common
Docker Engine API paths are the compatibility contract. vbox does not provide
Docker Desktop, Swarm, Kubernetes, or a multi-host control plane. Advanced
Docker features such as resource-limit isolation, alternate network drivers,
rootless security profiles, and orchestration-specific Compose extensions are
still platform-dependent.
- Linux namespace, cgroup, seccomp, AppArmor, capability, user, or filesystem isolation semantics.
- That an image will run unchanged across operating systems.
- Advanced Docker build features outside the supported Dockerfile parser/runtime
  remain platform-dependent. `vbox pull` still expects an image already
  available in a registry when a build is not requested.

`vbox build --platform OS/ARCH[/VARIANT]` selects the matching OCI manifest and
validates the pulled image config. The requested platform must be executable by
the current runtime; on Windows, Linux images use the managed WSL2 runtime.

Use `vbox <subcommand> --help` before relying on a command in automation.

## Security note

vbox is not a security sandbox. Do not use the current MVP for untrusted code, production multi-tenancy, or workloads that require strong host-isolation guarantees unless you have audited the implementation for your environment. Host paths, environment variables, child-process permissions, and network access may expose the host.

The management API defaults to loopback and refuses unauthenticated non-loopback binds. If you enable external access, set a strong password, protect the endpoint with network controls, and review the generated API exposure.

## Build and verify

```sh
cargo fmt --check
cargo test
cargo build --release
./target/release/vbox --help
```

Windows:

```powershell
cargo fmt --check
cargo test
cargo build --release
.\target\release\vbox.exe --help
```

## Uninstall

The installers intentionally do not provide an automatic uninstall command. Remove the binary from the install directory and remove that directory from the current user's `PATH` if it was added by the installer.

Windows:

```powershell
Remove-Item "$env:LOCALAPPDATA\vbox\bin\vbox.exe"
```

Linux/macOS:

```sh
rm "$HOME/.local/bin/vbox"
```

## License

See [LICENSE](LICENSE).
