#!/bin/sh
# Build Pumpkin from source. Used by the "Build this fork on your laptop" section of the README.
set -eu

REPO="${PUMPKIN_REPO:-https://github.com/SSIT2051/Pumpkin-123.git}"
BRANCH="${1:-master}"
DIR="${PUMPKIN_DIR:-$HOME/pumpkin-123}"

if ! command -v cargo >/dev/null 2>&1; then
    echo "Pumpkin builds with Cargo. Install Rust first:" >&2
    echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" >&2
    echo "  . \"\$HOME/.cargo/env\"" >&2
    exit 1
fi

if [ -d "$DIR/.git" ]; then
    echo "Updating $DIR"
    git -C "$DIR" fetch --depth 1 origin "$BRANCH"
    git -C "$DIR" checkout -B "$BRANCH" "origin/$BRANCH"
else
    echo "Cloning $REPO ($BRANCH) into $DIR"
    git clone --depth 1 --branch "$BRANCH" "$REPO" "$DIR"
fi

echo "Building. The first build takes several minutes."
cargo build --manifest-path "$DIR/Cargo.toml" -p pumpkin

cat <<EOF

Built. Start the server from an empty directory so it writes its world there:

  mkdir -p ~/pumpkin-server && cd ~/pumpkin-server
  $DIR/target/debug/pumpkin

Type stop in that terminal to shut it down.
EOF
