#!/usr/bin/env sh

set -eu

usage() {
    cat <<'EOF'
vbox installer

Usage:
  ./install.sh [--prefix DIR] [--no-path] [--skip-build] [--no-autostart]

Options:
  --prefix DIR  Install under DIR/bin. Default: $HOME/.local/bin
  --no-path     Do not print a PATH reminder.
  --skip-build  Reuse an existing target/release/vbox binary.
  --no-autostart Do not install the hidden user startup service.
  -h, --help    Show this help.
EOF
}

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -n "${VBOX_INSTALL_PREFIX:-}" ]; then
    prefix=$VBOX_INSTALL_PREFIX
elif [ -n "${HOME:-}" ]; then
    prefix=$HOME/.local
else
    prefix=
fi
no_path=0
skip_build=0
no_autostart=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --prefix)
            [ "$#" -ge 2 ] || { echo 'error: --prefix needs a directory' >&2; exit 2; }
            prefix=$2
            shift 2
            ;;
        --no-path)
            no_path=1
            shift
            ;;
        --skip-build)
            skip_build=1
            shift
            ;;
        --no-autostart)
            no_autostart=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

[ -n "$prefix" ] || { echo 'error: HOME is not set; pass --prefix DIR' >&2; exit 1; }
[ -f "$script_dir/Cargo.toml" ] || { echo "error: Cargo.toml not found in $script_dir" >&2; exit 1; }
command -v cargo >/dev/null 2>&1 || {
    echo 'error: cargo not found; install Rust from https://rustup.rs/' >&2
    exit 1
}

if [ "$skip_build" -eq 0 ]; then
    if [ -f "$script_dir/Cargo.lock" ]; then
        (cd "$script_dir" && cargo build --release --manifest-path "$script_dir/Cargo.toml" --locked)
    else
        (cd "$script_dir" && cargo build --release --manifest-path "$script_dir/Cargo.toml")
    fi
fi

if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    case "$CARGO_TARGET_DIR" in
        /*) target_dir=$CARGO_TARGET_DIR ;;
        *) target_dir=$script_dir/$CARGO_TARGET_DIR ;;
    esac
else
    target_dir=$script_dir/target
fi

source="$target_dir/release/vbox"
bin_dir=$prefix/bin
destination=$bin_dir/vbox
[ -f "$source" ] || { echo "error: build artifact not found: $source" >&2; exit 1; }

mkdir -p "$bin_dir"
cp "$source" "$destination"
chmod 755 "$destination"
echo "Installed vbox: $destination"

if [ "$no_path" -eq 0 ]; then
    case ":${PATH:-}:" in
        *":$bin_dir:"*) ;;
        *)
            echo "PATH reminder: add $bin_dir to PATH, for example:"
            echo "  export PATH=\"$bin_dir:\$PATH\""
            ;;
    esac
fi

if [ "$no_path" -eq 0 ]; then
    path_start='# >>> vbox managed PATH >>>'
    path_end='# <<< vbox managed PATH <<<'
    for profile in "$HOME/.profile" "$HOME/.bashrc"; do
        touch "$profile"
        if ! grep -Fq "$path_start" "$profile"; then
            printf '\n%s\nexport PATH="%s:$PATH"\n%s\n' \
                "$path_start" "$bin_dir" "$path_end" >> "$profile"
        fi
    done
    case ":$PATH:" in
        *":$bin_dir:"*) ;;
        *) PATH="$bin_dir:$PATH"; export PATH ;;
    esac
fi

if [ "$no_autostart" -eq 0 ]; then
    service_dir="$HOME/.config/systemd/user"
    service_file="$service_dir/vbox.service"
    mkdir -p "$service_dir"
    cat > "$service_file" <<EOF
[Unit]
Description=vbox local container runtime
After=default.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=$destination startup
Environment=PATH=$bin_dir:/usr/local/bin:/usr/bin:/bin

[Install]
WantedBy=default.target
EOF
    if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
        systemctl --user daemon-reload
        systemctl --user enable --now vbox.service
        echo "Registered hidden systemd user service: vbox.service"
    else
        autostart_dir="$HOME/.config/autostart"
        mkdir -p "$autostart_dir"
        cat > "$autostart_dir/vbox.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=vbox
Exec=$destination startup
Terminal=false
X-GNOME-Autostart-enabled=true
EOF
        echo "Registered hidden desktop startup entry: $autostart_dir/vbox.desktop"
    fi
fi

echo "PATH is active for this shell and persisted for new login shells."
