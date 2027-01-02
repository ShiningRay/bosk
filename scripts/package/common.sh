#!/usr/bin/env bash
# scripts/package 公共函数（兼容 macOS 自带 bash 3.2；由 macos.sh / linux.sh source）。
# 不单独作为打包入口执行。

PACKAGE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
BOSK_REPO_ROOT="$(cd "$PACKAGE_DIR/../.." && pwd -P)"

bosk_version() {
  if [ -n "${BOSK_VERSION:-}" ]; then
    printf '%s\n' "$BOSK_VERSION"
    return 0
  fi
  awk '
    /^\[workspace\.package\]/ { in_wp = 1; next }
    /^\[/ { in_wp = 0 }
    in_wp && /^[[:space:]]*version[[:space:]]*=/ {
      gsub(/\r/, "", $3); gsub(/"/, "", $3); print $3; exit
    }
  ' "$BOSK_REPO_ROOT/Cargo.toml"
}

# 取数值 x.y.z（CFBundleVersion / MSI Version 使用）。
numeric_version() {
  v="$(printf '%s' "$1" | sed 's/[^0-9.].*$//' | sed 's/\.*$//')"
  if [ -z "$v" ]; then
    v="0.1.0"
  fi
  printf '%s\n' "$v"
}

# 环境布尔开关：true / 1 / yes（大小写不敏感）视为真。
is_truthy() {
  case "$(printf '%s' "${1:-}" | tr '[:upper:]' '[:lower:]')" in
    true | 1 | yes) return 0 ;;
    *) return 1 ;;
  esac
}

bosk_unsigned_requested() {
  is_truthy "${BOSK_UNSIGNED:-}"
}

# Windows Git Bash 可能把 python3 解析到 WindowsApps 占位 stub（退出码非 0）；探测可用性后再用。
have_working_python3() {
  command -v python3 >/dev/null 2>&1 && python3 -c 'import sys' >/dev/null 2>&1
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "错误：需要 sha256sum 或 shasum 计算 SHA-256" >&2
    return 1
  fi
}

file_size() {
  wc -c < "$1" | tr -d '[:space:]'
}

json_escape() {
  printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

git_commit() {
  git -C "$BOSK_REPO_ROOT" rev-parse HEAD 2>/dev/null || printf 'unknown\n'
}

rustc_version() {
  rustc --version 2>/dev/null || printf 'unknown\n'
}

write_sha256_file() {
  f="$1"
  printf '%s  %s\n' "$(sha256_file "$f")" "$(basename "$f")" > "$f.sha256"
}

# 汇总目录内所有可分发包文件到 SHA256SUMS（不含 *.sha256 与 SHA256SUMS 自身）。
write_sha256sums() {
  out_dir="$1"
  sums_file="$out_dir/SHA256SUMS"
  tmp_sums="$out_dir/.SHA256SUMS.tmp.$$"
  : > "$tmp_sums"
  for p in "$out_dir"/*; do
    [ -f "$p" ] || continue
    case "$(basename "$p")" in
      *.zip | *.tar.gz | *.dmg | *.deb | *.AppImage | *.msi | *-setup.exe)
        printf '%s  %s\n' "$(sha256_file "$p")" "$(basename "$p")" >> "$tmp_sums"
        ;;
    esac
  done
  LC_ALL=C sort "$tmp_sums" > "$sums_file"
  rm -f "$tmp_sums"
}

copy_readme_license_docs() {
  dest="$1"
  mkdir -p "$dest"
  cp "$BOSK_REPO_ROOT/README.md" "$dest/README.md"
  cp "$BOSK_REPO_ROOT/LICENSE" "$dest/LICENSE"
  rm -rf "$dest/docs"
  cp -R "$BOSK_REPO_ROOT/docs" "$dest/docs"
}

# 写出 tar.gz（顶层目录名为 bundle_name），并生成 .sha256。
make_tar_gz() {
  src_dir="$1"
  bundle_name="$2"
  tarball="$3"
  rm -f "$tarball"
  tar -czf "$tarball" -C "$src_dir" "$bundle_name"
  test -s "$tarball"
  write_sha256_file "$tarball"
}
