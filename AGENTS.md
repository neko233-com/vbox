# vbox repository rules

This is the GitHub repository `neko233-com/vbox`, checked out locally at
`C:\Users\14170\Desktop\Code\neko233-Projects\vbox`.

## Runtime and storage invariants

- Keep Docker-compatible commands and persisted container/image metadata
  backward compatible. Add fields with serde(default) and preserve existing
  data roots, named volumes, and container IDs.
- Detached Linux containers must use hidden Windows process creation flags.
  They must not inherit terminal handles or create a visible console window.
- Restart-policy supervision must be idempotent. A failed container must use
  bounded exponential backoff and a rapid-failure circuit breaker; never issue
  tight WSL restart loops.
- Successful Dockerfile builds must remove their temporary build root. Use
  vbox system prune --force to remove completed build caches and stopped
  disposable containers. Named volumes and restart-policy containers are
  preserved by default.
- Tests must use stable names and cleanup traps. Do not create a new permanent
  volume, WSL distro, browser profile, or build cache for every verification.
  Prefer one temporary directory per test run and remove it on success or
  failure.
- Do not run long-lived WSL, terminal, Docker, or supervisor commands in the
  foreground. Background services must redirect all standard handles and
  have an explicit stop/status path.

## Installation and startup

- install.ps1 and install.sh must be repeatable: re-running them updates the
  same binary, PATH entry, and startup registration without duplicates.
- Installers persist the user PATH and activate it for the installer process.
  Windows uses the hidden vbox-management logon task; Linux uses a user
  systemd service or a non-terminal desktop autostart fallback.
- -NoAutoStart / --no-autostart are the explicit opt-out switches.
- Never modify GitHub Actions workflows from this repository.

## Local gates

Run before handoff:

    cargo fmt -- --check
    cargo test --manifest-path Cargo.toml
    .\install.ps1 -SkipWslSetup
    vbox doctor --json
    vbox system prune

When changing Go or TypeScript in another repository, follow that repository's
own AGENTS.md rules instead of copying them here.
