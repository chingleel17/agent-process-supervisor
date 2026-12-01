#!/bin/sh
# 專案品質檢查的單一入口，本機、git hook 與 CI 共用。
#
# 用法：scripts/check.sh [fast|lint|all]
#   fast：格式與 Clippy，供 pre-commit hook 使用。
#   lint：文件、拼字、相依套件與未使用相依檢查，與作業系統無關。
#   all ：預設，依序執行 fast、測試與 lint；實作完成與提交前必須通過。
set -eu

mode="${1:-all}"
cd "$(dirname "$0")/.."

run() {
    echo "==> $*"
    "$@"
}

require() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "缺少 $1，請先執行：cargo install --locked $2" >&2
        exit 1
    fi
}

fast() {
    run cargo fmt --all -- --check
    run cargo clippy --workspace --all-targets -- -D warnings
}

lint() {
    require typos typos-cli
    require cargo-deny cargo-deny
    require cargo-machete cargo-machete
    RUSTDOCFLAGS="-D warnings"
    export RUSTDOCFLAGS
    run cargo doc --workspace --no-deps
    run typos
    run cargo deny check
    run cargo machete
}

case "$mode" in
    fast) fast ;;
    lint) lint ;;
    all)
        fast
        run cargo test --workspace
        lint
        ;;
    *)
        echo "未知模式：$mode（可用 fast、lint、all）" >&2
        exit 2
        ;;
esac

echo "==> 檢查通過（$mode）"
