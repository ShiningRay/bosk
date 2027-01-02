#!/usr/bin/env bash
# macOS CI 临时 Keychain 管理（配合 macos.sh 使用，兼容 bash 3.2）。
#
# 用法：
#   scripts/package/macos-keychain.sh prepare   # 从 APPLE_CERTIFICATE(base64 p12) 导入临时 keychain
#   scripts/package/macos-keychain.sh cleanup   # 恢复 keychain 搜索列表并删除临时 keychain（幂等）
#
# 环境变量：
#   APPLE_CERTIFICATE           base64 编码的 .p12/.pfx（必需，prepare）
#   APPLE_CERTIFICATE_PASSWORD  p12 导出密码（默认空）
#   MACOS_SIGN_IDENTITY         可选显式签名身份；未设置时自动取 Developer ID Application

set -uo pipefail

ACTION="${1:-}"
case "$ACTION" in
  prepare | cleanup) ;;
  *)
    echo "用法: $0 prepare|cleanup" >&2
    exit 2
    ;;
esac

if ! command -v security >/dev/null 2>&1; then
  echo "错误：security 命令仅在 macOS 可用。" >&2
  exit 1
fi

RUNNER_TMP="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
POINTER_FILE="$RUNNER_TMP/bosk-keychain-pointer.txt"

decode_base64_file() {
  in_text="$1"
  out_file="$2"
  clean="$(printf '%s' "$in_text" | tr -d '[:space:]')"
  if printf '%s' "$clean" | base64 --decode > "$out_file" 2>/dev/null && [ -s "$out_file" ]; then
    return 0
  fi
  if printf '%s' "$clean" | base64 -D > "$out_file" 2>/dev/null && [ -s "$out_file" ]; then
    return 0
  fi
  printf '%s' "$clean" | openssl base64 -d -A > "$out_file"
  [ -s "$out_file" ]
}

if [ "$ACTION" = "cleanup" ]; then
  set +e
  if [ -f "$POINTER_FILE" ]; then
    kc_dir="$(sed -n '1p' "$POINTER_FILE")"
    if [ -n "$kc_dir" ] && [ -f "$kc_dir/original-keychains.txt" ]; then
      set +u
      orig=()
      while IFS= read -r line; do
        [ -n "$line" ] && orig+=("$line")
      done < "$kc_dir/original-keychains.txt"
      if [ "${#orig[@]}" -gt 0 ]; then
        security list-keychains -d user -s "${orig[@]}" >/dev/null 2>&1 || true
      fi
      set -u
    fi
    if [ -n "$kc_dir" ] && [ -d "$kc_dir" ]; then
      security delete-keychain "$kc_dir/signing.keychain-db" >/dev/null 2>&1 || true
      rm -rf "$kc_dir"
    fi
    rm -f "$POINTER_FILE"
  fi
  echo "[macos-keychain] 临时 keychain 已清理（若存在）。"
  exit 0
fi

# prepare
if [ -z "${APPLE_CERTIFICATE:-}" ]; then
  echo "[macos-keychain] 未设置 APPLE_CERTIFICATE，跳过签名证书导入（macos.sh 将保持未签名模式）。"
  exit 0
fi

# 若已有残留 pointer（例如重入 prepare），先清理旧临时 keychain。
if [ -f "$POINTER_FILE" ]; then
  "$0" cleanup >/dev/null 2>&1 || true
fi

kc_dir="$(mktemp -d "$RUNNER_TMP/bosk-kc.XXXXXX")"
chmod 700 "$kc_dir"
kc_path="$kc_dir/signing.keychain-db"
p12_file="$kc_dir/cert.p12"
printf '%s\n' "$kc_dir" > "$POINTER_FILE"
chmod 600 "$POINTER_FILE"

cleanup_on_error() {
  echo "错误：导入 macOS 签名证书失败，正在回滚临时 keychain。" >&2
  "$0" cleanup >/dev/null 2>&1 || true
  exit 1
}

if ! decode_base64_file "$APPLE_CERTIFICATE" "$p12_file"; then
  cleanup_on_error
fi

if [ -n "${OPENSSL:-}" ]; then
  OPENSSL_BIN="$OPENSSL"
else
  OPENSSL_BIN="openssl"
fi
kc_password="$($OPENSSL_BIN rand -hex 24 2>/dev/null || true)"
if [ -z "$kc_password" ]; then
  # 兜底：用 /dev/urandom 生成临时 keychain 密码（不落盘到持久位置）。
  kc_password="$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')"
fi
if [ -z "$kc_password" ]; then
  cleanup_on_error
fi

security create-keychain -p "$kc_password" "$kc_path" || cleanup_on_error
security set-keychain-settings -lut 21600 "$kc_path" || cleanup_on_error
security unlock-keychain -p "$kc_password" "$kc_path" || cleanup_on_error

security list-keychains -d user | sed -e 's/^[[:space:]]*"//' -e 's/"[[:space:]]*$//' > "$kc_dir/original-keychains.txt"

args=("$kc_path")
while IFS= read -r line; do
  [ -n "$line" ] || continue
  if [ "$line" != "$kc_path" ]; then
    args+=("$line")
  fi
done < "$kc_dir/original-keychains.txt"
security list-keychains -d user -s "${args[@]}" || cleanup_on_error

security import "$p12_file" -k "$kc_path" -P "${APPLE_CERTIFICATE_PASSWORD:-}" \
  -T /usr/bin/codesign -T /usr/bin/productbuild -T /usr/bin/security || cleanup_on_error
security set-key-partition-list -S apple-tool:,apple: -s -k "$kc_password" "$kc_path" >/dev/null || cleanup_on_error

# 证书已进 keychain，立即删除磁盘上的 p12 副本。
rm -f "$p12_file"

identity="${MACOS_SIGN_IDENTITY:-}"
if [ -z "$identity" ]; then
  identity="$(security find-identity -v -p codesigning "$kc_path" | grep 'Developer ID Application' | head -n 1 | awk '{print $2}' || true)"
fi
if [ -z "$identity" ]; then
  identity="$(security find-identity -v -p codesigning "$kc_path" | grep -E '[0-9A-Fa-f]{40}' | head -n 1 | awk '{print $2}' || true)"
fi
if [ -z "$identity" ]; then
  cleanup_on_error
fi

if [ -n "${GITHUB_ENV:-}" ]; then
  {
    printf 'MACOS_SIGN_IDENTITY=%s\n' "$identity"
    printf 'MACOS_KEYCHAIN_PATH=%s\n' "$kc_path"
  } >> "$GITHUB_ENV"
fi

echo "[macos-keychain] 证书已导入临时 keychain；签名身份（SHA-1）：$identity"
