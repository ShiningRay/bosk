#!/usr/bin/env bash
# Bosk CI：R6 源码引用扫描（docs/plan.md §8 R6 / issue #21）。
#
# 目标：阻止把 zed-industries/zed（Zed 编辑器本体，GPL-3.0）的 crate 源码
# 复制进本仓库，或在清单/锁文件里引入该仓库。
# 允许：zed-industries/gpui（Apache-2.0）、gpui-kit（Apache-2.0），以及根
# Cargo.toml 中记录的 calloop / khronos-egl 两个 fork 补丁。
# 范围：只扫描受版本控制的清单与 crates/、tools/ 下的源码；docs/ 允许在
# 风险登记册中引用 zed-industries/zed 说明许可边界。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

status=0

fail() {
  local rule="$1"
  shift
  printf 'R6 scan FAILED: %s\n' "$rule" >&2
  if [ "$#" -gt 0 ] && [ -n "$1" ]; then
    printf '%s\n' "$1" >&2
  fi
  status=1
}

# 1) Cargo 清单与锁文件不得引用 Zed 编辑器本体仓库（gpui 等其他仓库不匹配）。
out="$(git grep -nE 'github\.com/zed-industries/zed(["?#/]|\.git|$)' -- \
  Cargo.toml ':(glob)**/Cargo.toml' Cargo.lock || true)"
if [ -n "$out" ]; then
  fail "Cargo manifests/lock must not reference github.com/zed-industries/zed" "$out"
fi

# 2) Cargo.lock 不得包含名为 zed / zed-editor 的依赖包。
out="$(git grep -nE '^name = "(zed|zed-editor)"' -- Cargo.lock ':(glob)**/Cargo.toml' || true)"
if [ -n "$out" ]; then
  fail "Cargo.lock/manifests must not depend on the Zed editor crate" "$out"
fi

# 3) crates/ 与 tools/ 下不得出现 GPL/AGPL/LGPL SPDX 头、Zed Industries 版权头
#    或指向 zed-industries/zed 的引用（例如「取自 zed 某 crate」的复制痕迹）。
out="$(git grep -nEi 'SPDX-License-Identifier:[[:space:]]*(A?GPL|LGPL)|Copyright.*Zed Industries|github\.com/zed-industries/zed(["?#/]|\.git|$)' -- \
  crates tools || true)"
if [ -n "$out" ]; then
  fail "GPL/Zed editor source markers found under crates/ or tools/" "$out"
fi

# 4) Rust 源码不得 import Zed 编辑器各 crate 的模块路径（editor::/project::/git:: 等）。
out="$(git grep -nE '^[[:space:]]*(pub[[:space:]]+)?(use|extern[[:space:]]+crate)[[:space:]]+(editor|project|git|workspace|collab|language|lsp|vim|terminal|assistant|agent|zed)::' -- \
  ':(glob)**/*.rs' || true)"
if [ -n "$out" ]; then
  fail "Rust sources import Zed editor crate modules (copied source smell)" "$out"
fi

# 5) 不得新建与 Zed 编辑器 crate 同名的顶层目录（crates/editor、crates/workspace…）。
out="$(git ls-files | grep -E '^crates/(editor|project|git|workspace|collab|language|lsp|vim|terminal|assistant|agent|zed)/' || true)"
if [ -n "$out" ]; then
  fail "Zed editor crate directory names copied under crates/" "$out"
fi

if [ "$status" -ne 0 ]; then
  exit 1
fi

echo "R6 source-reference scan passed: no copied Zed editor (GPL) sources or dependencies detected."
