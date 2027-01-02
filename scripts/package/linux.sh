#!/usr/bin/env bash
# Bosk Linux 打包脚本（issue #40 / docs/plan.md §7 Phase 3，兼容 bash 3.2）。
#
# 产物（dist/，缺失可选工具时明确说明并跳过对应格式，不静默伪造成功）：
#   - bosk-<version>-linux-<arch>.tar.gz       便携压缩包（含 ui-workbench、.desktop、metainfo、README/LICENSE/docs、version.json）
#   - bosk-<version>-linux-<arch>.deb          dpkg-deb 直接构建（优先 dpkg-shlibdeps 推导运行库依赖 + git）
#   - bosk-<version>-linux-<arch>.AppImage     需 appimagetool（PATH / APPIMAGETOOL / --appimage-tool）
#   - bosk-<version>-linux-<arch>-appdir.tar.gz AppDir 压缩包（无 appimagetool 时的兜底可运行目录）
#   - flatpak/dev.bosk.app.json                Flatpak manifest（离线本地 file sources，带 sha256）及配套文件
#   - version.json、SHA256SUMS、各包 *.sha256

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
# shellcheck source=common.sh
. "$SCRIPT_DIR/common.sh"

usage() {
  sed -n '2,18p' "$0"
}

VERSION="$(bosk_version)"
OUT_DIR="$BOSK_REPO_ROOT/dist"
BINARY_OVERRIDE="${BOSK_BINARY:-}"
ARCH_INPUT="$(uname -m)"
FORMATS="tar,deb,appimage,flatpak"
APPIMAGETOOL_PATH="${APPIMAGETOOL:-}"
FLATPAK_BUILD=0
SKIP_BUILD=0
ICON_PNG="${BOSK_ICON_PNG:-}"
ICON_PNG_EXPLICIT=0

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
    --binary)
      BINARY_OVERRIDE="$2"; shift
      ;;
    --version)
      VERSION="$2"; shift
      ;;
    --arch)
      ARCH_INPUT="$2"; shift
      ;;
    --formats)
      FORMATS="$2"; shift
      ;;
    --appimage-tool)
      APPIMAGETOOL_PATH="$2"; shift
      ;;
    --flatpak-build)
      FLATPAK_BUILD=1
      ;;
    --icon-png)
      ICON_PNG="$2"; ICON_PNG_EXPLICIT=1; shift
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

case "$ARCH_INPUT" in
  x86_64 | amd64)
    ARCH_LABEL="x86_64"
    DEB_ARCH="amd64"
    APPIMAGE_ARCH="x86_64"
    ;;
  arm64 | aarch64)
    ARCH_LABEL="arm64"
    DEB_ARCH="arm64"
    APPIMAGE_ARCH="aarch64"
    ;;
  *)
    echo "错误：暂不支持的 Linux 架构 ${ARCH_INPUT}（支持 x86_64/amd64 与 arm64/aarch64）。" >&2
    exit 2
    ;;
esac

if [ -n "$BINARY_OVERRIDE" ]; then
  BINARY_PATH="$BINARY_OVERRIDE"
else
  BINARY_PATH="$BOSK_REPO_ROOT/target/release/ui-workbench"
fi

ASSET_BASE="bosk-${VERSION}-linux-${ARCH_LABEL}"
BUNDLE_NAME="$ASSET_BASE"
mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd -P)"
# staging 一律放原生 POSIX 文件系统临时目录：避免仓库位于 WSL /mnt/c (drvfs) 时 chmod 无效、
# dpkg-deb 报 control directory permissions 777 或 tar 内可执行权限变成 0777。退出时自动清理。
WORK_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/bosk-linux-pkg.XXXXXX")"
trap 'rm -rf "$WORK_ROOT"' EXIT
STAGE_PARENT="$WORK_ROOT/stage"
STAGE_DIR="$STAGE_PARENT/$BUNDLE_NAME"
DEB_ROOT="$WORK_ROOT/deb-root"
APPDIR="$WORK_ROOT/AppDir"
ARTIFACTS_LIST="$WORK_ROOT/artifacts.list"

mkdir -p "$WORK_ROOT"
: > "$ARTIFACTS_LIST"

note() {
  printf '[package:linux] %s\n' "$*"
}

has_format() {
  case ",$FORMATS," in
    *",$1,"*) return 0 ;;
    *) return 1 ;;
  esac
}

register_artifact() {
  printf '%s\n' "$1" >> "$ARTIFACTS_LIST"
  write_sha256_file "$1"
}

if [ -z "$ICON_PNG" ]; then
  ICON_PNG="$SCRIPT_DIR/assets/icon-256.png"
fi
if [ -n "$ICON_PNG" ] && [ ! -f "$ICON_PNG" ]; then
  if [ "$ICON_PNG_EXPLICIT" = "1" ]; then
    echo "错误：--icon-png 指定的图标文件不存在：$ICON_PNG" >&2
    exit 1
  fi
fi

ICON_LINE=""
if [ -n "$ICON_PNG" ] && [ -f "$ICON_PNG" ]; then
  ICON_LINE="Icon=dev.bosk.app"
fi

write_desktop() {
  dest="$1"
  mkdir -p "$(dirname "$dest")"
  {
    printf '[Desktop Entry]\n'
    printf 'Type=Application\n'
    printf 'Name=Bosk\n'
    printf 'GenericName=Git Client\n'
    printf 'Comment=High-performance multi-repository Git client\n'
    printf 'Exec=ui-workbench %%F\n'
    printf 'TryExec=ui-workbench\n'
    if [ -n "$ICON_LINE" ]; then
      printf '%s\n' "$ICON_LINE"
    fi
    printf 'Terminal=false\n'
    printf 'Categories=Development;RevisionControl;\n'
    printf 'Keywords=git;repository;diff;commit;\n'
    printf 'StartupNotify=true\n'
  } > "$dest"
  chmod 644 "$dest"
}

write_metainfo() {
  dest="$1"
  mkdir -p "$(dirname "$dest")"
  release_date="$(date -u +'%Y-%m-%d')"
  cat > "$dest" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<component type="desktop-application">
  <id>dev.bosk.app</id>
  <name>Bosk</name>
  <summary>High-performance multi-repository Git client</summary>
  <metadata_license>CC0-1.0</metadata_license>
  <project_license>LicenseRef-MITNC-1.0</project_license>
  <description>
    <p>Bosk is a multi-repository Git client built with Rust, GPUI and GPUI Kit.</p>
  </description>
  <launchable type="desktop-id">dev.bosk.app.desktop</launchable>
  <provides>
    <binary>ui-workbench</binary>
    <binary>bosk</binary>
  </provides>
  <url type="homepage">https://github.com/ShiningRay/bosk</url>
  <releases>
    <release version="$VERSION" date="$release_date" />
  </releases>
</component>
EOF
  chmod 644 "$dest"
}

# 1) 构建 + 便携目录骨架
if [ "$SKIP_BUILD" != "1" ]; then
  note "构建 ui-workbench release（cargo build --release -p ui-workbench）"
  (cd "$BOSK_REPO_ROOT" && cargo build --release -p ui-workbench)
fi
if [ ! -f "$BINARY_PATH" ]; then
  echo "错误：找不到 Linux 二进制 ${BINARY_PATH}（先构建或传 --binary）。" >&2
  exit 1
fi

note "组装便携目录 $STAGE_DIR"
rm -rf "$STAGE_PARENT"
mkdir -p "$STAGE_DIR"
cp "$BINARY_PATH" "$STAGE_DIR/ui-workbench"
chmod 755 "$STAGE_DIR/ui-workbench"
ln -sf ui-workbench "$STAGE_DIR/bosk"
copy_readme_license_docs "$STAGE_DIR"
write_desktop "$STAGE_DIR/share/applications/dev.bosk.app.desktop"
write_metainfo "$STAGE_DIR/share/metainfo/dev.bosk.app.metainfo.xml"
if [ -n "$ICON_LINE" ]; then
  mkdir -p "$STAGE_DIR/share/icons/hicolor/256x256/apps"
  cp "$ICON_PNG" "$STAGE_DIR/share/icons/hicolor/256x256/apps/dev.bosk.app.png"
fi
binary_sha="$(sha256_file "$STAGE_DIR/ui-workbench")"
cat > "$STAGE_DIR/version.json" <<EOF
{
  "schemaVersion": 1,
  "product": "bosk",
  "packageName": "ui-workbench",
  "version": "$(json_escape "$VERSION")",
  "platform": "linux",
  "arch": "$ARCH_LABEL",
  "debArch": "$DEB_ARCH",
  "license": "LicenseRef-MITNC-1.0",
  "gitCommit": "$(git_commit)",
  "buildTimeUtc": "$(date -u +'%Y-%m-%dT%H:%M:%SZ')",
  "toolchain": "$(json_escape "$(rustc_version)")",
  "signed": false,
  "signingNote": "Linux 包未做 GPG/代码签名；请使用随附 SHA256SUMS / *.sha256 校验完整性。",
  "binarySha256": "$binary_sha"
}
EOF

# 2) tar.gz
if has_format tar; then
  TAR_PATH="$OUT_DIR/${ASSET_BASE}.tar.gz"
  note "生成 tar.gz：$TAR_PATH"
  make_tar_gz "$STAGE_PARENT" "$BUNDLE_NAME" "$TAR_PATH"
  register_artifact "$TAR_PATH"
fi

# 3) deb（dpkg-deb）
DEB_STATUS="not-requested"
if has_format deb; then
  if command -v dpkg-deb >/dev/null 2>&1; then
    note "使用 dpkg-deb 生成 .deb（Arch: ${DEB_ARCH}）"
    rm -rf "$DEB_ROOT"
    mkdir -p "$DEB_ROOT/DEBIAN" "$DEB_ROOT/usr/bin" "$DEB_ROOT/usr/share/doc/bosk"
    cp "$STAGE_DIR/ui-workbench" "$DEB_ROOT/usr/bin/ui-workbench"
    chmod 755 "$DEB_ROOT/usr/bin/ui-workbench"
    ln -sf ui-workbench "$DEB_ROOT/usr/bin/bosk"
    mkdir -p "$DEB_ROOT/usr/share/applications" "$DEB_ROOT/usr/share/metainfo"
    cp "$STAGE_DIR/share/applications/dev.bosk.app.desktop" "$DEB_ROOT/usr/share/applications/dev.bosk.app.desktop"
    cp "$STAGE_DIR/share/metainfo/dev.bosk.app.metainfo.xml" "$DEB_ROOT/usr/share/metainfo/dev.bosk.app.metainfo.xml"
    cp "$BOSK_REPO_ROOT/LICENSE" "$DEB_ROOT/usr/share/doc/bosk/LICENSE"
    cp "$BOSK_REPO_ROOT/README.md" "$DEB_ROOT/usr/share/doc/bosk/README.md"
    cp -R "$BOSK_REPO_ROOT/docs" "$DEB_ROOT/usr/share/doc/bosk/docs"
    if [ -n "$ICON_LINE" ]; then
      mkdir -p "$DEB_ROOT/usr/share/icons/hicolor/256x256/apps"
      cp "$ICON_PNG" "$DEB_ROOT/usr/share/icons/hicolor/256x256/apps/dev.bosk.app.png"
    fi

    cat > "$DEB_ROOT/usr/share/doc/bosk/copyright" <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: Bosk
Upstream-Contact: https://github.com/ShiningRay/bosk
Source: https://github.com/ShiningRay/bosk

Files: *
Copyright: 2027 ShiningRay
License: LicenseRef-MITNC-1.0
 See /usr/share/doc/bosk/LICENSE for the full MITNC-1.0 license text.
 Note: MITNC-1.0 is not an OSI-approved license (excludes Anthropic, PBC and
 its affiliates/agents); Debian / Flathub archive policies may restrict it.
EOF

    # dpkg-shlibdeps 优先自动推导动态库依赖；非 ELF 或工具异常时回退到显式运行库列表。
    shlib_deps=""
    if command -v dpkg-shlibdeps >/dev/null 2>&1; then
      mkdir -p "$WORK_ROOT/dpkg-shlibdeps-cwd/debian"
      printf 'Source: bosk\nSection: devel\nPriority: optional\nMaintainer: ShiningRay <9770+ShiningRay@users.noreply.github.com>\nBuild-Depends: debhelper\n\nPackage: bosk\nArchitecture: any\nDescription: Bosk Git client\n' > "$WORK_ROOT/dpkg-shlibdeps-cwd/debian/control"
      shlib_out="$(cd "$WORK_ROOT/dpkg-shlibdeps-cwd" && dpkg-shlibdeps -O -T"$WORK_ROOT/substvars" "$DEB_ROOT/usr/bin/ui-workbench" 2>"$WORK_ROOT/dpkg-shlibdeps.stderr" || true)"
      shlib_deps="$(printf '%s\n' "$shlib_out" | sed -n 's/^shlibs:Depends=//p' | sed -n '1p')"
    fi
    fallback_deps="libc6, libgcc-s1, libstdc++6, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libxcb1, libx11-6, libegl1, libgl1, libfontconfig1, libfreetype6"
    if [ -n "$shlib_deps" ]; then
      deb_depends="${shlib_deps}, git"
      note "Depends 来自 dpkg-shlibdeps：$deb_depends"
    else
      deb_depends="${fallback_deps}, git"
      note "dpkg-shlibdeps 不可用或未返回依赖，使用回退 Depends：$deb_depends"
    fi

    deb_version="$(printf '%s' "$VERSION" | sed 's/-/~/g')"
    installed_size="$(du -sk "$DEB_ROOT/usr" | awk '{print $1}')"
    cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: bosk
Version: $deb_version
Section: devel
Priority: optional
Architecture: $DEB_ARCH
Maintainer: ShiningRay <9770+ShiningRay@users.noreply.github.com>
Installed-Size: $installed_size
Depends: $deb_depends
Homepage: https://github.com/ShiningRay/bosk
Description: Bosk high-performance multi-repository Git client
 Bosk is a desktop Git client built with Rust, GPUI and GPUI Kit.
 This package installs ui-workbench (and a bosk symlink) plus desktop
 integration files. System git must be available on PATH.
EOF
    chmod 755 "$DEB_ROOT/DEBIAN"
    chmod 644 "$DEB_ROOT/DEBIAN/control"
    find "$DEB_ROOT/usr/share" -type f -exec chmod 644 {} +
    find "$DEB_ROOT/usr/share/doc/bosk/docs" -type d -exec chmod 755 {} +

    DEB_PATH="$OUT_DIR/${ASSET_BASE}.deb"
    rm -f "$DEB_PATH"
    if ! dpkg-deb --build --root-owner-group "$DEB_ROOT" "$DEB_PATH" >/dev/null 2>"$WORK_ROOT/dpkg-deb.stderr"; then
      cat "$WORK_ROOT/dpkg-deb.stderr" >&2
      echo "错误：dpkg-deb 构建失败。" >&2
      exit 1
    fi
    test -s "$DEB_PATH"
    note "deb 元数据："
    dpkg-deb --info "$DEB_PATH"
    dpkg-deb --contents "$DEB_PATH" > "$WORK_ROOT/deb-contents.txt"
    sed -n '1,30p' "$WORK_ROOT/deb-contents.txt"
    register_artifact "$DEB_PATH"
    DEB_STATUS="built"
  else
    note "跳过 .deb：当前环境无 dpkg-deb（仅 Debian/Ubuntu 系默认可直接构建；未验证安装）。"
    DEB_STATUS="skipped-no-dpkg-deb"
  fi
fi

# 4) AppDir + 可选 AppImage
APPIMAGE_STATUS="not-requested"
if has_format appimage; then
  note "组装 AppDir：$APPDIR"
  rm -rf "$APPDIR"
  mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications" "$APPDIR/usr/share/metainfo" "$APPDIR/usr/share/doc/bosk"
  cp "$STAGE_DIR/ui-workbench" "$APPDIR/usr/bin/ui-workbench"
  chmod 755 "$APPDIR/usr/bin/ui-workbench"
  ln -sf ui-workbench "$APPDIR/usr/bin/bosk"
  cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/ui-workbench" "$@"
EOF
  chmod 755 "$APPDIR/AppRun"
  write_desktop "$APPDIR/dev.bosk.app.desktop"
  cp "$APPDIR/dev.bosk.app.desktop" "$APPDIR/usr/share/applications/dev.bosk.app.desktop"
  write_metainfo "$APPDIR/usr/share/metainfo/dev.bosk.app.metainfo.xml"
  cp "$BOSK_REPO_ROOT/LICENSE" "$APPDIR/LICENSE"
  cp "$BOSK_REPO_ROOT/LICENSE" "$APPDIR/usr/share/doc/bosk/LICENSE"
  cp "$BOSK_REPO_ROOT/README.md" "$APPDIR/usr/share/doc/bosk/README.md"
  if [ -n "$ICON_LINE" ]; then
    cp "$ICON_PNG" "$APPDIR/dev.bosk.app.png"
    cp "$ICON_PNG" "$APPDIR/.DirIcon"
    mkdir -p "$APPDIR/usr/share/icons/hicolor/256x256/apps"
    cp "$ICON_PNG" "$APPDIR/usr/share/icons/hicolor/256x256/apps/dev.bosk.app.png"
  fi

  APPIMAGE_PATH="$OUT_DIR/${ASSET_BASE}.AppImage"
  rm -f "$APPIMAGE_PATH" "$APPIMAGE_PATH.sha256"

  tool="$APPIMAGETOOL_PATH"
  if [ -z "$tool" ]; then
    tool="$(command -v appimagetool 2>/dev/null || true)"
  fi

  if [ -n "$tool" ] && { [ -f "$tool" ] || command -v "$tool" >/dev/null 2>&1; }; then
    if command -v "$tool" >/dev/null 2>&1; then
      tool_abs="$(command -v "$tool")"
    else
      tool_abs="$(cd "$(dirname "$tool")" && printf '%s/%s' "$(pwd -P)" "$(basename "$tool")")"
    fi
    chmod +x "$tool_abs" 2>/dev/null || true
    note "使用 appimagetool 生成 AppImage：$APPIMAGE_PATH"
    if (cd "$OUT_DIR" && ARCH="$APPIMAGE_ARCH" APPIMAGE_EXTRACT_AND_RUN=1 "$tool_abs" "$APPDIR" "$APPIMAGE_PATH" >"$WORK_ROOT/appimagetool.log" 2>&1) && [ -s "$APPIMAGE_PATH" ]; then
      chmod 755 "$APPIMAGE_PATH"
      register_artifact "$APPIMAGE_PATH"
      APPIMAGE_STATUS="built"
      note "AppImage 构建成功。"
    else
      rm -f "$APPIMAGE_PATH" "$APPIMAGE_PATH.sha256"
      cat "$WORK_ROOT/appimagetool.log" >&2 || true
      APPIMAGE_STATUS="skipped-tool-failed"
      note "警告：appimagetool 执行失败（常见于无 FUSE/架构不匹配），已回退到 AppDir 目录与 appdir.tar.gz；.AppImage 未生成。"
    fi
  else
    APPIMAGE_STATUS="skipped-no-appimagetool"
    note "未检测到 appimagetool（可选工具）：跳过 .AppImage 文件生成，仅产出 AppDir 与 appdir.tar.gz。安装方法见 scripts/package/README.md。"
  fi

  APPDIR_TAR="$OUT_DIR/${ASSET_BASE}-appdir.tar.gz"
  make_tar_gz "$WORK_ROOT" "AppDir" "$APPDIR_TAR"
  register_artifact "$APPDIR_TAR"
fi

# 5) Flatpak manifest（离线 file sources + sha256），可选 flatpak-builder 试构建
FLATPAK_STATUS="not-requested"
if has_format flatpak; then
  FLATPAK_DIR="$OUT_DIR/flatpak"
  rm -rf "$FLATPAK_DIR"
  mkdir -p "$FLATPAK_DIR"
  cp "$STAGE_DIR/ui-workbench" "$FLATPAK_DIR/ui-workbench"
  chmod 755 "$FLATPAK_DIR/ui-workbench"
  cp "$STAGE_DIR/share/applications/dev.bosk.app.desktop" "$FLATPAK_DIR/dev.bosk.app.desktop"
  cp "$STAGE_DIR/share/metainfo/dev.bosk.app.metainfo.xml" "$FLATPAK_DIR/dev.bosk.app.metainfo.xml"
  cp "$BOSK_REPO_ROOT/LICENSE" "$FLATPAK_DIR/LICENSE"
  if [ -n "$ICON_LINE" ]; then
    cp "$ICON_PNG" "$FLATPAK_DIR/dev.bosk.app.png"
  else
    # 无图标时回退使用内置占位图标（Flatpak 模板固定含图标 source）。
    cp "$SCRIPT_DIR/assets/icon-256.png" "$FLATPAK_DIR/dev.bosk.app.png"
  fi

  FP_BIN_SHA="$(sha256_file "$FLATPAK_DIR/ui-workbench")"
  FP_DESKTOP_SHA="$(sha256_file "$FLATPAK_DIR/dev.bosk.app.desktop")"
  FP_META_SHA="$(sha256_file "$FLATPAK_DIR/dev.bosk.app.metainfo.xml")"
  FP_LIC_SHA="$(sha256_file "$FLATPAK_DIR/LICENSE")"
  FP_ICON_SHA="$(sha256_file "$FLATPAK_DIR/dev.bosk.app.png")"

  cat > "$FLATPAK_DIR/dev.bosk.app.json" <<EOF
{
  "app-id": "dev.bosk.app",
  "runtime": "org.freedesktop.Platform",
  "runtime-version": "24.08",
  "sdk": "org.freedesktop.Sdk",
  "command": "ui-workbench",
  "finish-args": [
    "--share=ipc",
    "--share=network",
    "--socket=fallback-x11",
    "--socket=wayland",
    "--device=dri",
    "--filesystem=host",
    "--talk-name=org.freedesktop.secrets",
    "--talk-name=org.freedesktop.Flatpak"
  ],
  "modules": [
    {
      "name": "bosk",
      "buildsystem": "simple",
      "build-commands": [
        "install -Dm755 ui-workbench /app/bin/ui-workbench",
        "ln -sf ui-workbench /app/bin/bosk",
        "install -Dm644 dev.bosk.app.desktop /app/share/applications/dev.bosk.app.desktop",
        "install -Dm644 dev.bosk.app.metainfo.xml /app/share/metainfo/dev.bosk.app.metainfo.xml",
        "install -Dm644 LICENSE /app/share/doc/bosk/LICENSE",
        "install -Dm644 dev.bosk.app.png /app/share/icons/hicolor/256x256/apps/dev.bosk.app.png"
      ],
      "sources": [
        { "type": "file", "path": "ui-workbench", "sha256": "$FP_BIN_SHA" },
        { "type": "file", "path": "dev.bosk.app.desktop", "sha256": "$FP_DESKTOP_SHA" },
        { "type": "file", "path": "dev.bosk.app.metainfo.xml", "sha256": "$FP_META_SHA" },
        { "type": "file", "path": "LICENSE", "sha256": "$FP_LIC_SHA" },
        { "type": "file", "path": "dev.bosk.app.png", "sha256": "$FP_ICON_SHA" }
      ]
    }
  ]
}
EOF

  # 校验生成的 manifest JSON 语法（可用 python3 时校验）。
  if have_working_python3; then
    python3 -m json.tool "$FLATPAK_DIR/dev.bosk.app.json" >/dev/null
  fi
  note "Flatpak manifest 已生成：$FLATPAK_DIR/dev.bosk.app.json（离线本地 sources，含 sha256）"
  note "提示：Flatpak 沙箱内未内嵌系统 git；freedesktop 运行时默认不含 git CLI，真实分发前需解决 git 运行时来源（详见 scripts/package/README.md）。"

  FLATPAK_STATUS="manifest-only"
  if [ "$FLATPAK_BUILD" = "1" ] || is_truthy "${BOSK_FLATPAK_BUILD:-}"; then
    if command -v flatpak-builder >/dev/null 2>&1; then
      note "运行 flatpak-builder 构建 Flatpak 目录（--flatpak-build 已开启）"
      flatpak-builder --force-clean "$WORK_ROOT/flatpak-build" "$FLATPAK_DIR/dev.bosk.app.json"
      FLATPAK_STATUS="built-dir"
    else
      FLATPAK_STATUS="manifest-only-no-flatpak-builder"
      note "跳过 flatpak-builder：未安装 flatpak-builder（或缺少 org.freedesktop.Platform//24.08 运行时）。"
    fi
  else
    note "跳过 flatpak-builder 安装包构建（未开启 --flatpak-build / BOSK_FLATPAK_BUILD=1；默认只交付 manifest 与配套文件）。"
  fi
fi

# 6) SHA256SUMS 与总 version.json
write_sha256sums "$OUT_DIR"

{
  printf '{\n'
  printf '  "schemaVersion": 1,\n'
  printf '  "product": "bosk",\n'
  printf '  "packageName": "ui-workbench",\n'
  printf '  "version": "%s",\n' "$(json_escape "$VERSION")"
  printf '  "platform": "linux",\n'
  printf '  "arch": "%s",\n' "$ARCH_LABEL"
  printf '  "debArch": "%s",\n' "$DEB_ARCH"
  printf '  "license": "LicenseRef-MITNC-1.0",\n'
  printf '  "gitCommit": "%s",\n' "$(git_commit)"
  printf '  "buildTimeUtc": "%s",\n' "$(date -u +'%Y-%m-%dT%H:%M:%SZ')"
  printf '  "toolchain": "%s",\n' "$(json_escape "$(rustc_version)")"
  printf '  "signed": false,\n'
  printf '  "binarySha256": "%s",\n' "$binary_sha"
  printf '  "debStatus": "%s",\n' "$DEB_STATUS"
  printf '  "appImageStatus": "%s",\n' "$APPIMAGE_STATUS"
  printf '  "flatpakStatus": "%s",\n' "$FLATPAK_STATUS"
  printf '  "flatpakManifest": "%s",\n' "flatpak/dev.bosk.app.json"
  printf '  "artifacts": [\n'
  first=1
  while IFS= read -r af; do
    [ -n "$af" ] || continue
    if [ "$first" -eq 0 ]; then
      printf ',\n'
    fi
    first=0
    printf '    {"name": "%s", "bytes": %s, "sha256": "%s"}' \
      "$(json_escape "$(basename "$af")")" "$(file_size "$af")" "$(sha256_file "$af")"
  done < "$ARTIFACTS_LIST"
  printf '\n  ]\n'
  printf '}\n'
} > "$OUT_DIR/version.json"

note "产物汇总（${OUT_DIR}）："
for p in "$OUT_DIR"/*; do
  [ -f "$p" ] || continue
  printf '  %-50s %12s bytes  sha256=%s\n' "$(basename "$p")" "$(file_size "$p")" "$(sha256_file "$p")"
done
note "Flatpak manifest：$OUT_DIR/flatpak/dev.bosk.app.json"
