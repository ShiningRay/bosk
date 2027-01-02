#!/usr/bin/env bash
# Bosk macOS 打包脚本（issue #40 / docs/plan.md §7 Phase 3）。
#
# 组装 Bosk.app（bundle id dev.bosk.app）→ 可选 codesign（hardened runtime）→
# 可选 xcrun notarytool 公证 + stapler 装订 → 生成 zip / dmg + SHA-256 + version.json。
#
# 用法：
#   scripts/package/macos.sh [选项]                 # 全流程（无证书时自动跳过签名/公证并注明）
#   scripts/package/macos.sh --assemble-only        # 只组装 Bosk.app
#   scripts/package/macos.sh --sign                 # 只对已组装 Bosk.app 签名（要求 MACOS_SIGN_IDENTITY）
#   scripts/package/macos.sh --notarize             # 只对已签名 Bosk.app 公证并 staple（要求公证凭据）
#   scripts/package/macos.sh --archive              # 只为现有 Bosk.app 生成 zip/dmg/SHA-256/version.json
#
# 兼容 macOS 自带 bash 3.2。

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
# shellcheck source=common.sh
. "$SCRIPT_DIR/common.sh"

usage() {
  sed -n '2,16p' "$0"
}

VERSION="$(bosk_version)"
OUT_DIR="$BOSK_REPO_ROOT/dist"
APP_PATH=""
BINARY_OVERRIDE="${BOSK_BINARY:-}"
TARGET=""
TARGET_EXPLICIT=0
ICON_PATH="${BOSK_ICON_ICNS:-}"
MODE="all"
KEEP_STAGE=0

while [ $# -gt 0 ]; do
  case "$1" in
    --skip-build)
      SKIP_BUILD=1
      ;;
    --unsigned)
      BOSK_UNSIGNED=1
      export BOSK_UNSIGNED
      ;;
    --out-dir)
      OUT_DIR="$2"; shift
      ;;
    --target)
      TARGET="$2"; TARGET_EXPLICIT=1; shift
      ;;
    --binary)
      BINARY_OVERRIDE="$2"; shift
      ;;
    --icon)
      ICON_PATH="$2"; shift
      ;;
    --app-path)
      APP_PATH="$2"; shift
      ;;
    --assemble-only)
      MODE="assemble"
      ;;
    --sign)
      MODE="sign"
      ;;
    --notarize)
      MODE="notarize"
      ;;
    --archive)
      MODE="archive"
      ;;
    --keep-stage)
      KEEP_STAGE=1
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "未知参数: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

case "$(uname -m)" in
  arm64 | aarch64) DEFAULT_TARGET="aarch64-apple-darwin" ;;
  *) DEFAULT_TARGET="x86_64-apple-darwin" ;;
esac
if [ -z "$TARGET" ]; then
  TARGET="$DEFAULT_TARGET"
fi

case "$TARGET" in
  *aarch64* | *arm64*) ARCH_LABEL="arm64" ;;
  *) ARCH_LABEL="x86_64" ;;
esac

ASSET_BASE="bosk-${VERSION}-macos-${ARCH_LABEL}"
mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd -P)"
if [ -z "$APP_PATH" ]; then
  APP_PATH="$OUT_DIR/$ASSET_BASE/Bosk.app"
fi

if [ -n "$BINARY_OVERRIDE" ]; then
  BINARY_PATH="$BINARY_OVERRIDE"
elif [ "$TARGET_EXPLICIT" -eq 1 ]; then
  BINARY_PATH="$BOSK_REPO_ROOT/target/$TARGET/release/ui-workbench"
else
  BINARY_PATH="$BOSK_REPO_ROOT/target/release/ui-workbench"
fi

# 临时公证 zip / DMG staging 放原生临时目录（退出自动清理）；跨阶段共享状态均在 OUT_DIR 下的 Bosk.app 内。
WORK_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/bosk-macos-pkg.XXXXXX")"
trap 'rm -rf "$WORK_ROOT"' EXIT

note() {
  printf '[package:macos] %s\n' "$*"
}

if bosk_unsigned_requested; then
  BOSK_UNSIGNED=1
  note "unsigned 模式已启用（BOSK_UNSIGNED/--unsigned）：跳过签名与公证。"
fi

decode_base64_to_file() {
  raw="$1"
  dest="$2"
  clean="$(printf '%s' "$raw" | tr -d '[:space:]')"
  if printf '%s' "$clean" | base64 --decode > "$dest" 2>/dev/null && [ -s "$dest" ]; then
    return 0
  fi
  if printf '%s' "$clean" | base64 -D > "$dest" 2>/dev/null && [ -s "$dest" ]; then
    return 0
  fi
  printf '%s' "$clean" | openssl base64 -d -A > "$dest"
  [ -s "$dest" ]
}

# 返回 apikey / appleid / none；若同一组凭据只配了一部分则报错返回 2（不静默漏签/漏公证）。
notary_mode() {
  n_key="${APPLE_NOTARY_KEY:-${APPLE_API_KEY:-}}"
  n_key_id="${APPLE_NOTARY_KEY_ID:-${APPLE_API_KEY_ID:-}}"
  n_issuer="${APPLE_NOTARY_ISSUER_ID:-${APPLE_API_ISSUER_ID:-${APPLE_API_ISSUER:-}}}"
  n_uid="${APPLE_NOTARY_APPLE_ID:-}"
  n_pass="${APPLE_NOTARY_APP_PASSWORD:-${APPLE_NOTARY_PASSWORD:-}}"
  n_team="${APPLE_NOTARY_TEAM_ID:-}"

  if [ -n "$n_key$n_key_id$n_issuer" ]; then
    if [ -z "$n_key" ] || [ -z "$n_key_id" ] || [ -z "$n_issuer" ]; then
      echo "错误：App Store Connect API 公证凭据只配置了一部分（需要 APPLE_NOTARY_KEY + APPLE_NOTARY_KEY_ID + APPLE_NOTARY_ISSUER_ID）。" >&2
      return 2
    fi
    printf 'apikey\n'
    return 0
  fi
  if [ -n "$n_uid$n_pass$n_team" ]; then
    if [ -z "$n_uid" ] || [ -z "$n_pass" ] || [ -z "$n_team" ]; then
      echo "错误：Apple ID 公证凭据只配置了一部分（需要 APPLE_NOTARY_APPLE_ID + APPLE_NOTARY_APP_PASSWORD + APPLE_NOTARY_TEAM_ID）。" >&2
      return 2
    fi
    printf 'appleid\n'
    return 0
  fi
  printf 'none\n'
}

# 子 shell 内执行 notarytool 提交，trap EXIT 保证临时 key / zip 无论成败都会删除。
notary_submit() {
  target_file="$1"
  (
    set -euo pipefail
    tmp_dir="$(mktemp -d "$WORK_ROOT/notary.XXXXXX")"
    trap 'rm -rf "$tmp_dir"' EXIT
    mode="$(notary_mode)"
    auth_args=()
    if [ "$mode" = "apikey" ]; then
      key_in="${APPLE_NOTARY_KEY:-${APPLE_API_KEY:-}}"
      if [ -f "$key_in" ]; then
        key_path="$key_in"
      else
        key_path="$tmp_dir/AuthKey.p8"
        decode_base64_to_file "$key_in" "$key_path"
      fi
      chmod 600 "$key_path"
      auth_args+=(--key "$key_path" --key-id "${APPLE_NOTARY_KEY_ID:-${APPLE_API_KEY_ID:-}}" --issuer "${APPLE_NOTARY_ISSUER_ID:-${APPLE_API_ISSUER_ID:-${APPLE_API_ISSUER:-}}}")
    elif [ "$mode" = "appleid" ]; then
      auth_args+=(--apple-id "$APPLE_NOTARY_APPLE_ID" --password "${APPLE_NOTARY_APP_PASSWORD:-${APPLE_NOTARY_PASSWORD:-}}" --team-id "$APPLE_NOTARY_TEAM_ID")
    else
      echo "错误：未配置公证凭据。" >&2
      exit 1
    fi
    note "提交 Apple 公证：$(basename "$target_file")（xcrun notarytool submit --wait）"
    xcrun notarytool submit "$target_file" ${auth_args[@]+"${auth_args[@]}"} --wait
  )
}

# 跨平台 zip 兜底：优先 macOS ditto，其次 zip，再次 python3 zipfile（便于在非 macOS 做结构自测）。
make_app_zip() {
  dest_zip="$1"
  rm -f "$dest_zip"
  if command -v ditto >/dev/null 2>&1; then
    # ditto 保留 codesign 签名与 stapler 票据元数据。
    ditto -c -k --keepParent "$APP_PATH" "$dest_zip"
  elif command -v zip >/dev/null 2>&1; then
    (cd "$(dirname "$APP_PATH")" && zip -qry "$dest_zip" "$(basename "$APP_PATH")")
  elif have_working_python3; then
    python3 - "$APP_PATH" "$dest_zip" <<'PY'
import os
import sys
import zipfile

app_path = os.path.abspath(sys.argv[1])
parent = os.path.dirname(app_path)
with zipfile.ZipFile(sys.argv[2], "w", zipfile.ZIP_DEFLATED) as zf:
    for root, dirs, files in os.walk(app_path):
        for name in files:
            full = os.path.join(root, name)
            rel = os.path.relpath(full, parent)
            mode = (os.stat(full).st_mode & 0o777) | 0o100000
            info = zipfile.ZipInfo(rel)
            info.external_attr = mode << 16
            with open(full, "rb") as fh:
                zf.writestr(info, fh.read(), compress_type=zipfile.ZIP_DEFLATED)
PY
  else
    echo "错误：需要 ditto、zip 或 python3 之一来生成 zip。" >&2
    exit 1
  fi
}

validate_plist() {
  plist="$1"
  if command -v plutil >/dev/null 2>&1; then
    plutil -lint "$plist"
  elif have_working_python3; then
    python3 -c 'import plistlib, sys; d = plistlib.load(open(sys.argv[1], "rb")); assert d["CFBundleIdentifier"] == "dev.bosk.app"' "$plist"
  else
    note "提示：无 plutil / python3，跳过 Info.plist 解析校验（XML 仍已按模板生成）。"
  fi
}

signature_kind() {
  if [ "$(uname -s)" = "Darwin" ] && command -v codesign >/dev/null 2>&1 && [ -d "$APP_PATH" ]; then
    if codesign -dv "$APP_PATH" >/dev/null 2>&1; then
      info="$(codesign -dv "$APP_PATH" 2>&1 || true)"
      case "$info" in
        *"Authority=Developer ID"*) printf 'developer-id\n' ;;
        *) printf 'adhoc\n' ;;
      esac
      return 0
    fi
  fi
  printf 'none\n'
}

is_notarized() {
  if [ "$(uname -s)" = "Darwin" ] && command -v xcrun >/dev/null 2>&1 && [ -d "$APP_PATH" ]; then
    xcrun stapler validate "$APP_PATH" >/dev/null 2>&1 && return 0
  fi
  return 1
}

write_macos_version_json() {
  dest="$1"
  with_artifacts="${2:-0}"
  kind="$(signature_kind)"
  signed_flag="false"
  if [ "$kind" = "developer-id" ]; then
    signed_flag="true"
  fi
  notarized_flag="false"
  if is_notarized; then
    notarized_flag="true"
  fi
  bin_sha=""
  if [ -f "$APP_PATH/Contents/MacOS/ui-workbench" ]; then
    bin_sha="$(sha256_file "$APP_PATH/Contents/MacOS/ui-workbench")"
  fi

  {
    printf '{\n'
    printf '  "schemaVersion": 1,\n'
    printf '  "product": "bosk",\n'
    printf '  "packageName": "ui-workbench",\n'
    printf '  "version": "%s",\n' "$(json_escape "$VERSION")"
    printf '  "platform": "macos",\n'
    printf '  "arch": "%s",\n' "$ARCH_LABEL"
    printf '  "targetTriple": "%s",\n' "$(json_escape "$TARGET")"
    printf '  "bundleId": "dev.bosk.app",\n'
    printf '  "license": "LicenseRef-MITNC-1.0",\n'
    printf '  "gitCommit": "%s",\n' "$(git_commit)"
    printf '  "buildTimeUtc": "%s",\n' "$(date -u +'%Y-%m-%dT%H:%M:%SZ')"
    printf '  "toolchain": "%s",\n' "$(json_escape "$(rustc_version)")"
    printf '  "signed": %s,\n' "$signed_flag"
    printf '  "signatureKind": "%s",\n' "$kind"
    printf '  "notarized": %s,\n' "$notarized_flag"
    printf '  "binarySha256": "%s"' "$bin_sha"
    if [ "$with_artifacts" = "1" ]; then
      printf ',\n  "artifacts": [\n'
      first=1
      for af in "$ZIP_PATH" "$DMG_PATH"; do
        [ -f "$af" ] || continue
        if [ "$first" -eq 0 ]; then
          printf ',\n'
        fi
        first=0
        printf '    {"name": "%s", "bytes": %s, "sha256": "%s"}' \
          "$(json_escape "$(basename "$af")")" "$(file_size "$af")" "$(sha256_file "$af")"
      done
      printf '\n  ]\n'
    else
      printf '\n'
    fi
    printf '}\n'
  } > "$dest"
}

ZIP_PATH="$OUT_DIR/${ASSET_BASE}.zip"
DMG_PATH="$OUT_DIR/${ASSET_BASE}.dmg"

do_build_and_assemble() {
  if [ "${SKIP_BUILD:-0}" != "1" ]; then
    note "构建 ui-workbench release（cargo build --release -p ui-workbench）"
    (cd "$BOSK_REPO_ROOT" && cargo build --release -p ui-workbench)
  fi
  if [ ! -f "$BINARY_PATH" ]; then
    echo "错误：找不到二进制 ${BINARY_PATH}（先构建或传 --binary）。" >&2
    exit 1
  fi

  note "组装 $APP_PATH"
  rm -rf "$APP_PATH"
  mkdir -p "$APP_PATH/Contents/MacOS" "$APP_PATH/Contents/Resources"
  cp "$BINARY_PATH" "$APP_PATH/Contents/MacOS/ui-workbench"
  chmod 755 "$APP_PATH/Contents/MacOS/ui-workbench"

  cf_version="$(numeric_version "$VERSION")"
  icon_key=""
  icon_src="$ICON_PATH"
  if [ -z "$icon_src" ]; then
    icon_src="$SCRIPT_DIR/assets/icon-256.png"
  fi
  if [ -n "$icon_src" ] && [ ! -f "$icon_src" ]; then
    echo "错误：指定的图标文件不存在：$icon_src" >&2
    exit 1
  fi
  if [ -n "$icon_src" ]; then
    case "$icon_src" in
      *.icns | *.ICNS)
        cp "$icon_src" "$APP_PATH/Contents/Resources/Bosk.icns"
        icon_key="  <key>CFBundleIconFile</key>
  <string>Bosk</string>
"
        ;;
      *)
        if command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
          iconset="$WORK_ROOT/Bosk.iconset"
          rm -rf "$iconset"
          mkdir -p "$iconset"
          for spec in "icon_16x16.png:16" "icon_16x16@2x.png:32" "icon_32x32.png:32" "icon_32x32@2x.png:64" "icon_128x128.png:128" "icon_128x128@2x.png:256" "icon_256x256.png:256" "icon_256x256@2x.png:512" "icon_512x512.png:512"; do
            fname="${spec%%:*}"
            px="${spec##*:}"
            sips -z "$px" "$px" "$icon_src" --out "$iconset/$fname" >/dev/null
          done
          iconutil -c icns "$iconset" -o "$WORK_ROOT/Bosk.icns"
          rm -rf "$iconset"
          cp "$WORK_ROOT/Bosk.icns" "$APP_PATH/Contents/Resources/Bosk.icns"
          icon_key="  <key>CFBundleIconFile</key>
  <string>Bosk</string>
"
        else
          note "提示：当前平台无 sips/iconutil（非 macOS dry-run），暂不生成 .icns；在 macOS 上会自动由 PNG 生成 Bosk.icns。"
        fi
        ;;
    esac
  fi

  cat > "$APP_PATH/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>Bosk</string>
  <key>CFBundleExecutable</key>
  <string>ui-workbench</string>
  <key>CFBundleIdentifier</key>
  <string>dev.bosk.app</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Bosk</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>$VERSION</string>
  <key>CFBundleVersion</key>
  <string>$cf_version</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
${icon_key}</dict>
</plist>
PLIST
  printf 'APPL????' > "$APP_PATH/Contents/PkgInfo"

  copy_readme_license_docs "$APP_PATH/Contents/Resources"
  write_macos_version_json "$APP_PATH/Contents/Resources/version.json" 0
  validate_plist "$APP_PATH/Contents/Info.plist"
  note "Bosk.app 组装完成：${APP_PATH}（CFBundleIdentifier=dev.bosk.app，CFBundleShortVersionString=${VERSION}）"
}

sign_app_now() {
  if bosk_unsigned_requested; then
    note "unsigned 模式：跳过 codesign（未签名产物）。"
    return 0
  fi
  identity="${MACOS_SIGN_IDENTITY:-}"
  if [ -z "$identity" ]; then
    if [ "$MODE" = "sign" ]; then
      echo "错误：--sign 模式要求设置 MACOS_SIGN_IDENTITY。" >&2
      exit 1
    fi
    note "跳过 macOS 代码签名：未设置 MACOS_SIGN_IDENTITY（无证书；本次为未签名产物，macOS Gatekeeper 会拦截首次直接打开）。"
    return 0
  fi
  if [ ! -d "$APP_PATH" ]; then
    echo "错误：Bosk.app 不存在：$APP_PATH" >&2
    exit 1
  fi
  if ! command -v codesign >/dev/null 2>&1; then
    echo "错误：未找到 codesign（签名必须在 macOS 上执行）。" >&2
    exit 1
  fi
  extra_args=()
  if [ -n "${MACOS_ENTITLEMENTS:-}" ]; then
    extra_args+=(--entitlements "$MACOS_ENTITLEMENTS")
  fi
  if [ -n "${MACOS_KEYCHAIN_PATH:-}" ]; then
    extra_args+=(--keychain "$MACOS_KEYCHAIN_PATH")
  fi
  note "codesign --force --deep --options runtime（identity=${identity}）"
  codesign --force --deep --options runtime --timestamp --sign "$identity" ${extra_args[@]+"${extra_args[@]}"} "$APP_PATH"
  codesign --verify --deep --strict --verbose=2 "$APP_PATH"
  note "codesign 签名与校验通过。"
}

do_notarize_app() {
  if bosk_unsigned_requested; then
    note "unsigned 模式：跳过公证。"
    return 0
  fi
  mode="$(notary_mode)" || exit 1
  if [ "$mode" = "none" ]; then
    if [ "$MODE" = "notarize" ]; then
      echo "错误：--notarize 模式要求完整公证凭据（API key 三件套或 Apple ID 三件套）。" >&2
      exit 1
    fi
    note "跳过 Apple 公证：未配置公证凭据（notarytool 未运行，产物未 staple）。"
    return 0
  fi
  if [ "$(uname -s)" != "Darwin" ] || ! command -v xcrun >/dev/null 2>&1; then
    echo "错误：公证只能在安装 Xcode Command Line Tools 的 macOS 上执行。" >&2
    exit 1
  fi

  # 公证包必须是 zip 且已签名；staple 必须先完成再进入最终分发 zip/dmg。
  notary_zip="$WORK_ROOT/${ASSET_BASE}-for-notarization.zip"
  make_app_zip "$notary_zip"
  notary_submit "$notary_zip"
  note "装订公证票据：xcrun stapler staple"
  xcrun stapler staple "$APP_PATH"
  xcrun stapler validate "$APP_PATH"
  if command -v spctl >/dev/null 2>&1; then
    spctl -a -t exec -vv "$APP_PATH"
  fi
  rm -f "$notary_zip"
  note "macOS 公证、staple 与 Gatekeeper（spctl）校验通过。"
}

do_archive() {
  if [ ! -f "$APP_PATH/Contents/MacOS/ui-workbench" ]; then
    echo "错误：未找到已组装的 Bosk.app（${APP_PATH}），请先运行 --assemble-only 或无参数全流程。" >&2
    exit 1
  fi
  kind="$(signature_kind)"
  if [ "$kind" != "developer-id" ]; then
    note "注意：本次归档的 Bosk.app 未做 Developer ID 签名（signatureKind=${kind}），属于未签名产物。"
  fi
  if ! is_notarized; then
    note "注意：本次归档的 Bosk.app 未完成 Apple 公证/staple（无公证凭据或已跳过）。"
  fi

  note "生成应用 zip：$ZIP_PATH"
  make_app_zip "$ZIP_PATH"
  test -s "$ZIP_PATH"
  write_sha256_file "$ZIP_PATH"

  if [ "$(uname -s)" = "Darwin" ] && command -v hdiutil >/dev/null 2>&1; then
    dmg_stage="$WORK_ROOT/dmg-stage"
    rm -rf "$dmg_stage"
    mkdir -p "$dmg_stage"
    # 拷贝已签名/已 staple 的 .app（stapler 票据在包内），并提供拖入 Applications 的快捷方式。
    cp -R "$APP_PATH" "$dmg_stage/Bosk.app"
    ln -s /Applications "$dmg_stage/Applications"
    note "生成 DMG：$DMG_PATH"
    rm -f "$DMG_PATH"
    hdiutil create -volname "Bosk" -srcfolder "$dmg_stage" -ov -format UDZO "$DMG_PATH" >/dev/null
    rm -rf "$dmg_stage"
    hdiutil verify "$DMG_PATH" >/dev/null

    if [ "$kind" = "developer-id" ] && [ -n "${MACOS_SIGN_IDENTITY:-}" ] && ! bosk_unsigned_requested; then
      codesign --force --sign "$MACOS_SIGN_IDENTITY" --timestamp "$DMG_PATH"
      mode="$(notary_mode)" || exit 1
      if [ "$mode" != "none" ] && ! bosk_unsigned_requested; then
        notary_submit "$DMG_PATH"
        xcrun stapler staple "$DMG_PATH"
        xcrun stapler validate "$DMG_PATH"
      else
        note "提示：DMG 已签名，但未配置公证凭据，跳过 DMG 公证。"
      fi
    else
      note "注意：DMG 未签名/未公证（与 Bosk.app 签名状态一致）。"
    fi
    write_sha256_file "$DMG_PATH"
  else
    rm -f "$DMG_PATH" "$DMG_PATH.sha256"
    note "跳过 DMG：需要 macOS 自带 hdiutil（当前 uname=$(uname -s)）；仅产出 Bosk.app 与 zip。"
  fi

  write_macos_version_json "$OUT_DIR/version.json" 1
  write_sha256sums "$OUT_DIR"

  note "产物汇总："
  for p in "$ZIP_PATH" "$ZIP_PATH.sha256" "$DMG_PATH" "$DMG_PATH.sha256" "$OUT_DIR/version.json" "$OUT_DIR/SHA256SUMS"; do
    if [ -f "$p" ]; then
      printf '  %s  (%s bytes)' "$p" "$(file_size "$p")"
      case "$p" in
        *.sha256 | *SHA256SUMS | *.json) printf '\n' ;;
        *) printf '  sha256=%s\n' "$(sha256_file "$p")" ;;
      esac
    fi
  done
}

case "$MODE" in
  all)
    do_build_and_assemble
    sign_app_now
    do_notarize_app
    do_archive
    ;;
  assemble)
    do_build_and_assemble
    ;;
  sign)
    sign_app_now
    ;;
  notarize)
    do_notarize_app
    ;;
  archive)
    do_archive
    ;;
esac
