#!/bin/sh
# Install Wyrtloom, or update an install, apart from this checkout. Usage:
#   scripts/install.sh [folder]        the default folder is ~/.wyrtloom
# The folder holds the programs, the config and all data. An existing config and
# data are never changed. Stop the server before updating.
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
home=${1:-$HOME/.wyrtloom}
mkdir -p "$home"
home=$(cd "$home" && pwd)
if [ -e "$home/Cargo.toml" ] || [ -e "$home/.git" ]; then
    echo "$home is a checkout; install into a folder of its own" >&2
    exit 1
fi
if [ -e "$home/kanban.db.worker.lock" ] && ! flock -n "$home/kanban.db.worker.lock" true; then
    echo "Wyrtloom is running from $home. Stop it first." >&2
    exit 1
fi
command -v cargo >/dev/null || { echo "cargo is not on PATH" >&2; exit 1; }

# The plugin that picks models needs a newer Rust than the rest.
features=
rust=$(cd "$repo" && rustc --version | cut -d' ' -f2)
if [ "$(printf '%s\n' 1.96.1 "$rust" | sort -V | head -n 1)" = 1.96.1 ]; then
    features="--features switchyard"
else
    echo "Leaving out wyrtloom-router-switchyard: it needs Rust 1.96.1, and this is $rust."
fi
(cd "$repo" && cargo build --release --locked $features)
(cd "$repo/../wyrtloom-dashboard-api" && cargo build --release --locked)

# Keys, password hashes and prompts are kept here.
chmod 700 "$home"
mkdir -p "$home/bin" "$home/dashboard-data"

install -m 755 "$repo/target/release/wyrtloom" "$home/bin/wyrtloom-host"
install -m 755 "$repo/../wyrtloom-dashboard-api/target/release/wyrtloom-dashboard-api" \
    "$home/bin/wyrtloom-admin"
install -m 755 "$repo/scripts/wyrtloom" "$home/bin/wyrtloom"
if [ -e "$repo/../wyrtloom-chat/Cargo.toml" ]; then
    (cd "$repo/../wyrtloom-chat" && cargo build --release)
    install -m 755 "$repo/../wyrtloom-chat/target/release/wyrtloom-chat" "$home/bin/wyrtloom-chat"
fi

if [ -e "$home/wyrtloom.toml" ]; then
    # A new version may need new entries; boot says what does not match.
    install -m 644 "$repo/wyrtloom.toml" "$home/wyrtloom.toml.default"
    echo "Kept your wyrtloom.toml. The current defaults are in wyrtloom.toml.default."
else
    install -m 600 "$repo/wyrtloom.toml" "$home/wyrtloom.toml"
fi
echo "Installed in $home. Start it with: $home/bin/wyrtloom serve"
