#!/usr/bin/env bash
# 构建本仓的 GPUI 渲染后端 cdylib（Rust 侧）。
#
# 产物：target/release/libgox_backend_gpui.so
# Go 侧封装在同仓 go/（module github.com/gox-projects/gox-backend-gpui/go），
# cgo 直接链接本产物；运行宿主程序时用 LD_LIBRARY_PATH 指向 target/release。
set -euo pipefail
cd "$(dirname "$0")/.."
echo "== cargo build --release (官方 gpui 全栈，需 stable Rust >= 1.100，首次约 5-8 分钟) =="
cargo build --release
echo ""
echo "产物: $(pwd)/target/release/libgox_backend_gpui.so"
