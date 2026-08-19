#!/usr/bin/env sh

set -eu

usage() {
    cat <<'EOF'
vbox installer

Usage:
  ./install.sh [--prefix DIR] [--no-path] [--skip-build]

Options:
  --prefix DIR  Install under DIR/bin. Default: $HOME/.local/bin
  --no-path     Do not print a PATH reminder.
  --skip-build  Reuse an existing target/release/vbox binary.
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
if [ "$skip_build" -eq 0 ]; then
    command -v cargo >/dev/null 2>&1 || {
        echo 'error: cargo not found; install Rust from https://rustup.rs/' >&2
        exit 1
    }
    (cd "$script_dir" && cargo build --release --locked --manifest-path "$script_dir/Cargo.toml")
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
temporary="$bin_dir/.vbox.$$.tmp"
trap 'rm -f "$temporary"' EXIT HUP INT TERM
cp "$source" "$temporary"
chmod 755 "$temporary"
mv -f "$temporary" "$destination"
trap - EXIT HUP INT TERM
echo "Installed vbox: $destination"
"$destination" --version

if [ "$no_path" -eq 0 ]; then
    case ":${PATH:-}:" in
        *":$bin_dir:"*) ;;
        *)
            echo "PATH reminder: add $bin_dir to PATH, for example:"
            echo "  export PATH=\"$bin_dir:\$PATH\""
            ;;
    esac
fi
