#!/usr/bin/env bash
set -euo pipefail

# One-command pre-PR verification for Solion (native Linux or macOS -> remote Linux host).
# Usage:
#   ./scripts/pr_check.sh
#   SOLION_REMOTE_HOST=luwen@192.168.0.60 ./scripts/pr_check.sh

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REMOTE_HOST="${SOLION_REMOTE_HOST:-}"
REMOTE_DIR="${SOLION_REMOTE_DIR:-/home/luwen/build/solion}"
SKIP_BENCH="${SOLION_SKIP_BENCH:-0}"

if [[ -n "$REMOTE_HOST" ]]; then
  echo "==> Syncing $ROOT to $REMOTE_HOST:$REMOTE_DIR"
  rsync -az --delete \
    --exclude '.git' --exclude 'target' --exclude '.arc' --exclude '.ai-code-index' \
    "$ROOT/" "$REMOTE_HOST:$REMOTE_DIR/"
  ssh "$REMOTE_HOST" "SOLION_SKIP_BENCH=$SKIP_BENCH bash -lc '
    set -euo pipefail
    unset https_proxy http_proxy all_proxy HTTPS_PROXY HTTP_PROXY ALL_PROXY
    if command -v mise >/dev/null 2>&1; then eval \"\$(mise activate bash)\"; elif [[ -x \"\$HOME/.local/bin/mise\" ]]; then eval \"\$(\"\$HOME/.local/bin/mise\" activate bash)\"; fi
    cd \"$REMOTE_DIR\"
    ./scripts/pr_check.sh
  '"
  exit 0
fi

cd "$ROOT"

echo "=== 1/6 Formatting ==="
cargo fmt --all -- --check
if command -v gofmt >/dev/null 2>&1; then
  UNFMT="$(gofmt -l bindings/mygo/*.go)"
  if [[ -n "$UNFMT" ]]; then
    echo "Unformatted Go files:" >&2
    echo "$UNFMT" >&2
    exit 1
  fi
fi

echo "=== 2/6 Clippy (-D warnings) ==="
cargo clippy --no-default-features --lib -- -D warnings
cargo clippy -p solion-capi --all-targets -- -D warnings
cargo clippy --workspace --all-targets --all-features -- -D warnings

echo "=== 3/6 Tests & Upgrade Contract Gates ==="
cargo test --no-default-features --lib
cargo test -p solion-capi
cargo test --workspace --all-targets --all-features

echo "=== 4/6 Doctor & Synthetic 60Hz Budget Check ==="
cargo run --no-default-features --features capi --example solion_doctor -- --budget-check

echo "=== 5/6 Multi-Arch Cross-Checks ==="
cargo check --target armv7-unknown-linux-musleabihf --no-default-features
cargo check --target armv7-unknown-linux-musleabihf
cargo check -p solion-capi --target armv7-unknown-linux-musleabihf
cargo check --target aarch64-unknown-linux-musl
cargo check -p solion-capi --target aarch64-unknown-linux-musl
cargo check --target x86_64-unknown-linux-musl
if cargo zigbuild --help >/dev/null 2>&1; then
  cargo zigbuild --release -p solion-capi --target aarch64-unknown-linux-gnu
fi

echo "=== 6/6 Release C-ABI & Mygo Go purego E2E ==="
cargo build --release -p solion-capi
(
  cd bindings/mygo
  SOLION_REQUIRE_NATIVE=1 CGO_ENABLED=0 go vet ./...
  SOLION_REQUIRE_NATIVE=1 CGO_ENABLED=0 go test -v ./...
  GOOS=linux GOARCH=arm GOARM=7 CGO_ENABLED=0 go test -c -o /tmp/solion-mygo-armv7.test ./...
  GOOS=linux GOARCH=arm64 CGO_ENABLED=0 go test -c -o /tmp/solion-mygo-arm64.test ./...
)

if [[ "$SKIP_BENCH" != "1" ]]; then
  echo "=== Benchmarks ==="
  cargo run --release --example t113_bench -- --bench
  cargo run --release --no-default-features --features capi --example universal_mygo_demo -- --bench
fi

echo "PR_CHECK_OK"
