# Bosk 打包与分发基建（`scripts/package`）

对应 GitHub issue **#40** 与 `docs/plan.md` §7 Phase 3「三大平台安装包 / 签名 / 公证 / 自动更新」中的**打包、代码签名、公证与发布流水线**部分。

- **打包入口二进制**：`ui-workbench`（`crates/ui-workbench` 的 `[[bin]]`，多仓库工作台正式入口）。`crates/app`（包名 `bosk-app`）只是 Phase 0 IME 冒烟壳，**不打包**。本目录脚本只读取/构建 `ui-workbench`，**不修改 `crates/ui-workbench` 源码**。
- **版本来源**：默认读取根 `Cargo.toml` `[workspace.package] version`（当前 `0.1.0`）；也可用环境变量 `BOSK_VERSION` 或命令行 `--version` / `-Version` 覆盖。CI 在 tag `v*` 推送时自动取 tag 去掉前缀 `v` 后的部分作为 `BOSK_VERSION`。
- **输出目录**：默认 `<仓库根>/dist/`（`.gitignore` 仅忽略 `/target`，因此 `dist/` **不会自动被 git 忽略**——请只在本地产物核对使用，**不要提交 `dist/` 或任何安装包/签名产物**；如想长期忽略可在本机 `.git/info/exclude` 添加 `/dist/`）。Windows staging 放在已忽略的 `target/package-work/` 下；`linux.sh` / `macos.sh` 的临时 staging 放在原生 POSIX 文件系统临时目录（`mktemp -d` + `EXIT trap` 清理），避免 WSL `/mnt/c`（drvfs）上 `chmod` 无效导致 `dpkg-deb` 报 `control directory permissions 777` 或 tar 内可执行位丢失。版本解析也会去除 CRLF 的 `\r`，在 Windows `core.autocrlf=true` 检出下解析 `Cargo.toml` 同样得到干净的 `0.1.0`。
- **运行依赖**：Bosk 读写 Git 依赖**系统 `git` CLI 在 `PATH` 上**（写路径 100% 调 `git`）。所有产物都不内置 `git`。
- **自动更新**：应用内自动更新器（检查 / 下载 / SHA-256 与签名 / 替换安装 / 重启回滚 / stable·beta 通道）由 `crates/updater`（issue #41）实现，消费本目录产出的 `version.json`、`SHA256SUMS`、`.zip` / `.tar.gz` 产物；签名字段约定与签名脚本见本文第 6 节。UI 面板接入不在 `crates/updater` 内。

## 目录与文件

```text
scripts/package/
├── README.md                     # 本文档
├── common.sh                     # bash 公共函数（兼容 bash 3.2：版本、sha256、SHA256SUMS、文档拷贝等）
├── windows.ps1                   # Windows 打包（zip / sha256 / version.json / signtool / 可选 MSI·NSIS）
├── windows/
│   ├── Bosk.wxs                  # WiX v4/v5 MSI 定义（per-user 安装到 %LOCALAPPDATA%\Bosk）
│   └── installer.nsi             # NSIS 安装脚本（per-user 安装到 %LOCALAPPDATA%\Bosk）
├── macos.sh                      # macOS Bosk.app 组装 + codesign + notarytool/stapler + zip/DMG
├── macos-keychain.sh             # CI 临时 keychain 导入/清理（配合 APPLE_CERTIFICATE p12）
├── linux.sh                      # Linux tar.gz + .desktop/metainfo + deb + AppDir/AppImage + Flatpak manifest
├── assets/
│   └── icon-256.png              # 默认打包图标（自绘几何「小树林」256x256 PNG，随仓库 MITNC-1.0 许可）
└── flatpak/
    └── dev.bosk.app.json         # Flatpak manifest 静态模板（linux.sh 另生成带实际 sha256 的可离线构建版本）
```

> 图标说明：仓库尚无正式品牌图标文件，`scripts/package/assets/icon-256.png` 是本任务新增的自绘几何图标（许可证同根 `LICENSE`：`LicenseRef-MITNC-1.0`）。后续正式图标产出后可直接替换该 PNG，或用 `--icon` / `--icon-png` 参数覆盖。Windows 二进制本身的 Win32 图标资源未内嵌（受不改 `ui-workbench` / `build.rs` 边界约束），Windows 快捷方式暂用 exe 默认图标。

所有 shell 脚本均按 **macOS 自带 bash 3.2** 兼容编写（不使用关联数组、`mapfile`、`${var,,}`，并对 `set -u` 下空数组展开做了防护）。

---

## 1. Windows（本机可直接运行）

### 命令

在仓库根目录用 PowerShell 7（`pwsh`）或 Windows PowerShell 5.1（`powershell`）执行（脚本正文为纯 ASCII，避免 PS 5.1 无 BOM 编码歧义）：

```powershell
# 完整流程：cargo build --release -p ui-workbench → 签名（有证书时）→ zip + sha256 + version.json + 自动探测 MSI/NSIS
pwsh -File scripts/package/windows.ps1

# 已构建好时跳过构建（CI 与本地增量重打包常用）
pwsh -File scripts/package/windows.ps1 -SkipBuild

# 强制未签名 + 只打 zip（不打 MSI/NSIS）
pwsh -File scripts/package/windows.ps1 -SkipBuild -Unsigned -Installer none

# 保留解压态便携目录到 dist/portable/<asset>/
pwsh -File scripts/package/windows.ps1 -SkipBuild -KeepPortableDir

# 单独对二进制执行代码签名（供 CI 条件步骤调用）
pwsh -File scripts/package/windows.ps1 -SkipBuild -SignOnly

# 指定产物目录 / 版本 / 二进制路径 / 安装包类型（auto | none | wix | nsis）
pwsh -File scripts/package/windows.ps1 -SkipBuild -OutDir D:\out -Version 0.1.0 -Installer auto
```

其他参数：`-ArchLabel`（默认 `x86_64`）、`-TimestampUrl`（默认 `http://timestamp.digicert.com`）。也可设置环境变量 `BOSK_UNSIGNED=1` 强制不签名。

### 产物与目录布局

默认文件名（`<arch>` 默认 `x86_64`）：

| 文件 | 说明 |
| --- | --- |
| `dist/bosk-<version>-windows-x86_64.zip` | 便携压缩包 |
| `dist/bosk-<version>-windows-x86_64.zip.sha256` | `<sha256>  <文件名>` 单行文本（UTF-8 无 BOM、LF，兼容 `sha256sum -c`） |
| `dist/bosk-<version>-windows-x86_64.msi` | 可选：WiX v4+ 构建的 MSI 安装包（有 `wix` 或 `-Installer wix` 时） |
| `dist/bosk-<version>-windows-x86_64-setup.exe` | 可选：NSIS 安装包（有 `makensis` 或 `-Installer nsis` 时） |
| `dist/SHA256SUMS` | 本目录所有已产出的 zip / msi / setup exe 的汇总校验文件 |
| `dist/version.json` | 机器可读清单：版本、平台、git commit、构建时间、工具链、`signed`/`binarySigned`/`binarySha256`、安装器跳过原因 `installerNotes`、`artifacts`（名称/字节数/SHA-256） |

zip 内顶层目录为 `bosk-<version>-windows-x86_64/`：

```text
bosk-<version>-windows-x86_64/
├── ui-workbench.exe
├── README.md
├── LICENSE
├── docs/               # 仓库 docs/*.md 完整拷贝
└── version.json        # 包内清单（含 binarySha256、docsFileCount、signed 状态）
```

`windows.ps1` 生成 zip 后会用 `ZipFile.OpenRead` **自检**上述关键条目齐全；解压后双击或在终端运行 `ui-workbench.exe` 即可（建议首次显式传入仓库路径，如 `ui-workbench.exe C:\path\to\repo`）。

### WiX / NSIS 可选安装包

- **默认 `auto`**：检测到 `wix`（WiX v4/v5 CLI）就构建 MSI；检测到 `makensis`（NSIS 3）就构建 NSIS `setup.exe`；两者都没有时打印跳过原因并**正常完成 zip 打包**。
- **显式指定**：`-Installer wix` 或 `-Installer nsis` 在缺少对应工具时会报错退出（明确指定不静默跳过）。`-Installer none` 只打 zip。
- 安装 WiX v4+ CLI：`dotnet tool install --global wix`（确保 `%USERPROFILE%\.dotnet\tools` 在 `PATH`）。注意 `Bosk.wxs` 使用 WiX v4 命名空间，**不能用 WiX v3 的 `candle`/`light` 编译**。
- 安装 NSIS 3：从 <https://nsis.sourceforge.io/Download> 安装并把 `makensis.exe` 所在目录加入 `PATH`（或 `winget install NSIS.NSIS`）。
- 两者都安装到 `%LOCALAPPDATA%\Bosk`（per-user，不弹 UAC 管理员提示），创建开始菜单快捷方式 `Bosk`；NSIS 另写标准卸载注册表项。**卸载均不删除 `%APPDATA%\bosk` 下的用户设置与布局**。
- 若打包时配置了代码签名证书且未开 unsigned，脚本会在生成 MSI / NSIS 后继续对安装包本身调用 `signtool` 签名并校验。

### Windows 代码签名（`signtool`）

签名工具查找顺序：`PATH` 中的 `signtool.exe` → `%ProgramFiles(x86)%\Windows Kits\10\bin\<最新版本>\x64\signtool.exe` → `bin\x64\signtool.exe`。找不到时若要求签名会报错（不会假称已签）。

环境变量：

| 变量 | 说明 |
| --- | --- |
| `WINDOWS_CERT_PFX` | `.pfx` 证书文件路径，**或** base64 编码的 `.pfx` 内容（自动识别：长度 <250 且文件存在则按路径，否则按 base64 解码到临时文件） |
| `WINDOWS_CERT_PASSWORD` | PFX 密码（兼容别名 `WINDOWS_CERT_PFX_PASSWORD`；可为空则不加 `/p`） |
| `WINDOWS_TIMESTAMP_URL` | RFC3161 时间戳服务地址，默认 `http://timestamp.digicert.com` |
| `WINDOWS_VERIFY_CHAIN` | 默认执行 `signtool verify /pa` 验证链信任；**仅自签测试证书**可设 `WINDOWS_VERIFY_CHAIN=0`（实测 `signtool verify` 不带 `/pa` 也会查链信任，故此模式跳过 `signtool verify`，改用 `Get-AuthenticodeSignature` 确认存在签名证书且状态非 `HashMismatch`——只验签名存在与完整性，不验信任链） |

行为约定：

- 未设置 `WINDOWS_CERT_PFX`（或 `-Unsigned` / `BOSK_UNSIGNED=1`）：打印明确跳过说明，继续产出未签名包，`version.json` 记 `signed: false`。
- 设置了 `WINDOWS_CERT_PFX`：使用 `signtool sign /fd SHA256 /td SHA256 /tr <ts>` 签名（命令走参数数组，**不打印密码**）；签名或 `verify` 失败会**直接报错退出**，绝不把签名失败的文件当成功产物交付。临时解码的 `.pfx` 在 `finally` 中带重试删除（防杀毒/索引瞬时句柄占用残留）。
- **已本机实测（自签测试证书路径）**：用临时生成的自签 `CodeSigningCert` PFX（文件路径与 base64 两种传入方式、`WINDOWS_VERIFY_CHAIN=0`）对未签名 PE 执行 `-SignOnly` 与整包 zip 打包，确认 `signtool` 输出 `Successfully signed`、解压出的 `ui-workbench.exe` 签名者证书指纹匹配测试证书、签名后程序可正常运行、`version.json` 记 `signed=true`、默认链校验模式正确拒绝不受信根证书（退出码非零）、垃圾 PFX 失败且零临时 `.pfx` 残留；测试证书已从证书库删除。**仍未验证**受信 CA 证书的真实发布签名与 SmartScreen 放行。
- 二进制若已有 `Get-AuthenticodeSignature` 判定为 `Valid` 的有效签名，打包阶段自动复用不重复签；若检测到签名但链不受信，会重新走 `signtool` 流程。

---

## 2. macOS（`Bosk.app` / zip / DMG / 公证）

脚本兼容 macOS 自带 bash 3.2。本机非 macOS 时只能做 `--assemble-only` / `--archive`（不带 `--icon` 且走非 `ditto` 回退时）结构 dry-run 与 `bash -n` 语法检查；`codesign` / `hdiutil` / `xcrun notarytool` 只能在 macOS 上运行。

### 命令

```bash
# 全流程：构建 → 组装 Bosk.app → （有身份时）签名 → （有公证凭据时）公证+staple → zip + DMG + sha256 + version.json
bash scripts/package/macos.sh

# 已构建 release 时跳过 cargo build
bash scripts/package/macos.sh --skip-build

# 强制未签名/不公证
bash scripts/package/macos.sh --unsigned

# 分阶段调用（CI 用这套模式做条件门控）：
bash scripts/package/macos.sh --skip-build --assemble-only   # 只组装 Bosk.app
bash scripts/package/macos.sh --sign                         # codesign（显式 --sign 时缺 MACOS_SIGN_IDENTITY 会报错）
bash scripts/package/macos.sh --notarize                     # notarytool + stapler（显式 --notarize 时缺凭据会报错）
bash scripts/package/macos.sh --archive                      # 基于现有 Bosk.app 生成 zip/DMG/SHA256/version.json

# 其他选项：--target aarch64-apple-darwin | x86_64-apple-darwin、--binary PATH、--icon AppIcon.icns（或 .png）、--out-dir DIR、--app-path PATH
```

### `Bosk.app` 结构与产物

`Bosk.app` 默认生成在 `dist/bosk-<version>-macos-<arch>/Bosk.app`（`arm64` 对应 `aarch64`，Intel 对应 `x86_64`）：

```text
Bosk.app/
├── Contents/
│   ├── Info.plist          # CFBundleIdentifier=dev.bosk.app，CFBundleExecutable=ui-workbench，
│   │                       # CFBundleName/DisplayName=Bosk，版本 CFBundleShortVersionString/CFBundleVersion，
│   │                       # LSMinimumSystemVersion=13.0，NSHighResolutionCapable=true；macOS 构建时含 CFBundleIconFile=Bosk
│   ├── PkgInfo             # APPL????
│   ├── MacOS/
│   │   └── ui-workbench    # 0755 可执行文件
│   └── Resources/
│       ├── Bosk.icns       # macOS 上由 --icon（或默认内置 icon-256.png）经 sips + iconutil 生成；--icon 传 .icns 则直接拷贝
│       ├── README.md
│       ├── LICENSE
│       ├── docs/
│       └── version.json
```

产物（`dist/`）：

- `bosk-<version>-macos-<arch>.zip`：优先用 `ditto -c -k --keepParent` 打包（顶层为 `Bosk.app`，保留签名与 stapler 票据元数据；非 macOS 无 `ditto` 时用 `zip` / `python3 zipfile` 回退并保留可执行位）。
- `bosk-<version>-macos-<arch>.dmg`：`hdiutil create -format UDZO` 生成，含 `Bosk.app` 和指向 `/Applications` 的软链，生成后 `hdiutil verify` 校验；非 macOS 或无 `hdiutil` 时打印跳过说明。
- 每个包对应的 `*.sha256`、`SHA256SUMS`、`version.json`（含 `signed`、`signatureKind`（`none`/`adhoc`/`developer-id`）、`notarized` 实测状态、`artifacts` 列表）。签名/公证状态在 `--archive` 时通过 `codesign -dv` 与 `xcrun stapler validate` 现场探测，而不是靠猜测。

### 代码签名与公证环境变量

| 用途 | 环境变量 | 说明 |
| --- | --- | --- |
| 代码签名身份 | `MACOS_SIGN_IDENTITY` | `Developer ID Application: ...` 名称或证书 SHA-1；未设置则全流程模式跳过签名并注明 |
| 可选 entitlements | `MACOS_ENTITLEMENTS` | entitlements plist 路径（默认不强制 entitlements） |
| 可选指定 keychain | `MACOS_KEYCHAIN_PATH` | 传给 `codesign --keychain`（CI 临时 keychain 由导入脚本自动写入） |
| 公证方式 A：API Key | `APPLE_NOTARY_KEY` / `APPLE_NOTARY_KEY_ID` / `APPLE_NOTARY_ISSUER_ID` | `APPLE_NOTARY_KEY` 为 `.p8` 文件路径或 base64 内容；兼容 `APPLE_API_KEY` / `APPLE_API_KEY_ID` / `APPLE_API_ISSUER` 别名 |
| 公证方式 B：Apple ID | `APPLE_NOTARY_APPLE_ID` / `APPLE_NOTARY_APP_PASSWORD` / `APPLE_NOTARY_TEAM_ID` | App-specific password（非账号主密码）；密码别名兼容 `APPLE_NOTARY_PASSWORD` |

签名与公证顺序（严格保证票据在归档前装订）：

1. `codesign --force --deep --options runtime --timestamp --sign <identity>`（可选 entitlements / keychain），随后 `codesign --verify --deep --strict --verbose=2`。
2. `ditto -c -k --keepParent Bosk.app` 生成临时公证 zip → `xcrun notarytool submit <zip> --wait`（带 `--key/--key-id/--issuer` 或 `--apple-id/--password/--team-id`；临时 `.p8` 用完即删）。
3. `xcrun stapler staple Bosk.app` → `xcrun stapler validate Bosk.app` → `spctl -a -t exec -vv Bosk.app`（Gatekeeper 校验）。
4. `--archive` 再生成最终分发 zip 与 DMG。若 `Bosk.app` 已是 Developer ID 签名且配置了 `MACOS_SIGN_IDENTITY`，DMG 也会 `codesign` 签名，并在公证凭据完整时再对 DMG 走一次 `notarytool` + `stapler staple`。

凭据异常策略：

- **完全没配证书/凭据**：全流程模式跳过对应步骤并在日志与 `--archive` 提示中明确写明「未签名 / 未公证」；`--sign` / `--notarize` 被显式单独调用而缺必需参数时返回非零。
- **同一组凭据只配了一半**（例如只给 `APPLE_NOTARY_KEY_ID` 没给 key/issuer）：`notary_mode` 直接报错退出（非零），避免操作者以为配了公证结果 CI 静默漏公证。
- `BOSK_UNSIGNED=1` 或 `--unsigned`：最高优先级，强制跳过签名与公证。

### CI 临时 keychain（`macos-keychain.sh`）

```bash
# CI 中：APPLE_CERTIFICATE（base64 p12）存在时导入临时 keychain，并把身份写入 $GITHUB_ENV
scripts/package/macos-keychain.sh prepare

# 总是清理（workflow 用 if: always()）：恢复原 keychain 搜索列表、删除临时 keychain 与目录
scripts/package/macos-keychain.sh cleanup
```

安全细节：临时 keychain 密码由 `openssl rand -hex 24`（兜底 `/dev/urandom`）随机生成、不落盘；设置 `set-key-partition-list -S apple-tool:,apple:` 避免 codesign 弹窗卡死；`security import` 成功后立即删除解码出的 `.p12` 文件；签名身份优先取 secret 指定的 `MACOS_SIGN_IDENTITY`，未指定时从临时 keychain 中找 `Developer ID Application`（找不到再取首个 codesigning 身份）。本机手动签名只需把证书装进登录钥匙串后 `export MACOS_SIGN_IDENTITY='Developer ID Application: ...'` 运行 `macos.sh` 即可，无需走 `macos-keychain.sh`。

> 为什么必须公证：从 GitHub Releases / 官网直接分发（非 App Store）的 Developer ID 应用仍需 Apple 公证，否则 Gatekeeper 首次打开拦截；macOS 15 Sequoia 起不能再用 Control+点击绕过，只能去「系统设置 → 隐私与安全性」手动放行单个 App。

---

## 3. Linux（tar.gz / deb / AppImage / Flatpak）

### 命令

在 Linux（或装有 `dpkg-deb` 的 WSL / Debian 容器）执行：

```bash
# 全流程：cargo build --release -p ui-workbench → tar.gz + deb + AppDir/AppImage + Flatpak manifest
bash scripts/package/linux.sh

# 已构建好或指定二进制（例如只验证打包逻辑）：
bash scripts/package/linux.sh --skip-build
bash scripts/package/linux.sh --skip-build --binary /path/to/ui-workbench

# 常用选项
bash scripts/package/linux.sh --skip-build \
  --out-dir ./dist \
  --arch x86_64 \
  --formats tar,deb,appimage,flatpak

# 显式指定 appimagetool（也可用环境变量 APPIMAGETOOL 或 PATH 中的 appimagetool）
bash scripts/package/linux.sh --skip-build --appimage-tool /path/to/appimagetool

# 显式请求运行 flatpak-builder（需已安装 flatpak-builder 且本机已有 org.freedesktop.Platform//24.08 运行时）
bash scripts/package/linux.sh --skip-build --flatpak-build

# 可选自定义 256x256 PNG 图标（默认用内置 assets/icon-256.png；显式传不存在路径会报错退出）
bash scripts/package/linux.sh --skip-build --icon-png /path/to/icon-256.png
```

- `--arch` 支持 `x86_64`/`amd64`（→ 资产标签 `x86_64`、deb 架构 `amd64`）与 `arm64`/`aarch64`（→ `arm64`、`arm64`），默认取 `uname -m`。
- `--formats` 默认 `tar,deb,appimage,flatpak`，可按需删减子集。

### 各格式细节与缺工具行为

- **便携 tar.gz**：`bosk-<version>-linux-<arch>.tar.gz`，内含顶层目录 `bosk-<version>-linux-<arch>/`：`ui-workbench`（0755）、`bosk` 软链、`share/applications/dev.bosk.app.desktop`、`share/metainfo/dev.bosk.app.metainfo.xml`（可选图标目录）、`README.md`、`LICENSE`、`docs/`、`version.json`。解压后 `./ui-workbench <repo>` 直接运行（系统需有 git 及 GPUI 运行库）。
- **`.desktop` 与 metainfo**：`Type=Application`、`Exec=ui-workbench %F`、`TryExec=ui-workbench`、`Terminal=false`、`Categories=Development;RevisionControl;`；app id 统一 `dev.bosk.app`。默认使用内置 `assets/icon-256.png` 写入 `Icon=dev.bosk.app` 并把 PNG 安装到 `usr/share/icons/hicolor/256x256/apps/dev.bosk.app.png`（AppDir 根目录也会放 `dev.bosk.app.png` 与 `.DirIcon`）——这是 **`appimagetool` 强制要求的图标校验**（实测 appimagetool 在缺图标时会报错拒绝打包）。
- **`.deb`**：直接用 **`dpkg-deb`** 构建（不依赖修改 `crates/ui-workbench/Cargo.toml` 加 `package.metadata.deb`，因此不会与 `crates/ui-workbench` 并行开发冲突）。包名 `bosk`，安装：
  - `/usr/bin/ui-workbench` 与 `/usr/bin/bosk`（指向 `ui-workbench` 的相对软链）
  - `/usr/share/applications/dev.bosk.app.desktop`
  - `/usr/share/metainfo/dev.bosk.app.metainfo.xml`
  - `/usr/share/doc/bosk/{LICENSE,README.md,copyright,docs/}`（`copyright` 为 DEP-5 格式并注明 MITNC-1.0 非 OSI 限制）
  - `Depends`：优先在隔离临时 cwd 中运行 `dpkg-shlibdeps -O` 解析真实 ELF 动态库依赖再追加 `git`；工具缺失或非 ELF 输入时回退到显式列表（`libc6, libgcc-s1, libstdc++6, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libxcb1, libx11-6, libegl1, libgl1, libfontconfig1, libfreetype6, git`）。
  - 版本号中 prerelease 的 `-` 转为 Debian 的 `~`（如 `0.1.0~beta.1`，保证排在正式版 `0.1.0` 之前）。
  - 构建后自动执行 `dpkg-deb --info` 与 `dpkg-deb --contents` 打印到日志自检。无 `dpkg-deb` 时跳过 `.deb` 并在日志和 `version.json` 的 `debStatus` 注明 `skipped-no-dpkg-deb`。
  - 关于 `cargo-deb`：它是可选替代方案，但需要在 crate 清单或命令行参数维护资产映射；当前默认 `dpkg-deb` 路径零 Cargo 清单改动、CI `ubuntu-latest` 自带 `dpkg-deb`/`dpkg-shlibdeps`，最稳。
- **AppImage / AppDir**：
  - 总是组装标准 `AppDir`（`AppRun` 脚本 + `usr/bin/ui-workbench` + 根目录 `dev.bosk.app.desktop` + `usr/share/...` + `LICENSE`），并额外产出 `bosk-<version>-linux-<arch>-appdir.tar.gz`。
  - 查找 `appimagetool` 的顺序：`--appimage-tool` 参数 → `APPIMAGETOOL` 环境变量 → `PATH` 中的 `appimagetool`。调用时设置 `ARCH` 与 `APPIMAGE_EXTRACT_AND_RUN=1`（避免 GitHub CI runner 无 FUSE 时 AppImage 自身无法启动）。
  - 找不到工具或 `appimagetool` 执行失败：明确打印原因（`.AppImage` 未生成），不伪造文件、不报错中断 zip/tar 等其他产物交付，并在 `version.json` 的 `appImageStatus` 记为 `skipped-no-appimagetool` 或 `skipped-tool-failed`；成功时为 `built`。
  - 手动准备 `appimagetool`（Linux x86_64）：
    ```bash
    curl -fL -o appimagetool https://github.com/AppImage/AppImageKit/releases/download/continuous/appimagetool-x86_64.AppImage
    chmod +x appimagetool
    APPIMAGETOOL="$PWD/appimagetool" bash scripts/package/linux.sh --skip-build
    ```
- **Flatpak**：
  - 静态模板：`scripts/package/flatpak/dev.bosk.app.json`（`app-id: dev.bosk.app`，runtime `org.freedesktop.Platform` `24.08`，sdk `org.freedesktop.Sdk`，`command: ui-workbench`，`buildsystem: simple`）。
  - `linux.sh` 每次运行还会生成**可直接离线执行**的 `dist/flatpak/` 目录：内含 `ui-workbench`、`dev.bosk.app.desktop`、`dev.bosk.app.metainfo.xml`、`LICENSE`、`dev.bosk.app.png`，以及给这些本地 `type: file` source 写入真实 `sha256` 的 `dist/flatpak/dev.bosk.app.json`。在有 `flatpak-builder` 和对应 runtime 的机器上可直接：
    ```bash
    flatpak-builder --force-clean --install-deps-from=flathub build-dir dist/flatpak/dev.bosk.app.json
    # 如需单文件 .flatpak 包（先建本地 ostree repo）：
    # flatpak-builder --force-clean --repo=flatpak-repo build-dir dist/flatpak/dev.bosk.app.json
    # flatpak build-bundle flatpak-repo dev.bosk.app.flatpak dev.bosk.app
    ```
  - `flatpak-builder` **默认不自动执行**：只有显式传 `--flatpak-build`（或 `BOSK_FLATPAK_BUILD=1`）且系统存在 `flatpak-builder` 时才运行；否则日志注明跳过原因，只交付 manifest 和配套文件。
  - 权限（`finish-args`）：Wayland + fallback X11、`--device=dri`、`--share=ipc`、`--share=network`、`--filesystem=host`（Git GUI 需打开用户任意位置仓库）、`--talk-name=org.freedesktop.secrets`（密钥环）、`--talk-name=org.freedesktop.Flatpak`（预留 `flatpak-spawn`）。

### Flatpak 已知限制（重要，未验证项）

1. **沙箱内 `git` CLI 来源未解决**：`org.freedesktop.Platform` 运行时本身**不包含 `git`**，而 Bosk 的读写路径强依赖 `git` 子进程。当前 Flatpak manifest 打包的是 `ui-workbench` 二进制与桌面文件，**没有内嵌 git 模块**。若直接在沙箱里运行，`ui-workbench` 会找不到 `git`。正式对外分发 Flatpak 前需选择并实测一种方案：
   - 在 manifest 中增加上游 `git` 源码构建模块（固定 git 版本 tarball URL + 已核实的 `sha256` + build 依赖，安装到 `/app/bin/git`）；或
   - 增加启动 wrapper，用 `flatpak-spawn --host git "$@"` 桥接宿主机 git（需要相应路径映射与测试；`--talk-name=org.freedesktop.Flatpak` 权限已预留但未实测）。
2. **许可限制渠道准入**：Bosk 使用 `LicenseRef-MITNC-1.0`（MIT + NO CLAUDE，非 OSI 标准许可，明确排除 Anthropic, PBC 及其关联方/代理，见根 `LICENSE`）。**Flathub、Debian 官方仓库等强调 OSI/自由软件准则的渠道可能拒绝收录**。建议直接通过 GitHub Releases 或自建 Flatpak 仓库分发 `.deb` / `.AppImage` / `.flatpak` bundle。
3. Flatpak 构建、沙箱内启动、host git 桥接均属**未验证（本机无 flatpak-builder / Flatpak 运行时）**；本次只交付并校验了 manifest JSON 语法与离线 source 文件 sha256 一致性。

---

## 4. GitHub Actions 发布工作流（`.github/workflows/release.yml`）

`ci.yml` 保持不动；发布打包在独立的 `.github/workflows/release.yml`（workflow 名 `Release Packages`）。

### 触发方式与行为

| 触发 | 行为 |
| --- | --- |
| `push` tag `v*` | 三平台（`ubuntu-latest`、`windows-latest`、`macos-latest`）矩阵执行 `cargo build --release -p ui-workbench` → 条件签名/公证（有 secrets 才跑）→ 各平台打包脚本 → `actions/upload-artifact@v4` 上传 `bosk-packages-<os>` → `publish-draft-release` 任务汇总所有安装包/压缩包、生成合并 `SHA256SUMS`、创建 **draft GitHub Release** 并上传资产（草稿不会自动公开，需在 GitHub Releases 页面人工检查后 Publish） |
| `workflow_dispatch` | 手动试跑。输入 `unsigned`（boolean，默认 `false`）：为 `true` 时强制跳过所有签名/公证；在 main 合并后也可在 Actions 页手动触发验证签名/公证（不触发 draft release） |
| `pull_request`（仅 `scripts/package/**`、`.github/workflows/release.yml`、`Cargo.toml`、`Cargo.lock`、`crates/ui-workbench/**` 变更） | 三平台真实构建 + unsigned 打包演练，验证 `windows.ps1` / `macos.sh` / `linux.sh` 在各平台 runner 上实际可跑并上传 `dist/` artifacts；**签名/公证步骤在 PR 事件上强制不运行**（防不可信代码使用证书） |

签名/公证步骤的条件门控使用 step 级 `if:`（从 job `env` 引用 secrets 映射值，避免在 `if:` 中直接引用 `secrets` 上下文导致 workflow 校验失败）：

- Windows 签名：`runner.os == 'Windows' && github.event_name != 'pull_request' && env.BOSK_UNSIGNED != 'true' && env.WINDOWS_CERT_PFX != ''`
- macOS keychain 导入：`... && env.APPLE_CERTIFICATE != ''`
- macOS `codesign` 签名：`... && env.MACOS_SIGN_IDENTITY != ''`
- macOS `notarytool` 公证：`... && env.MACOS_SIGN_IDENTITY != '' && (env.APPLE_NOTARY_KEY_ID != '' || env.APPLE_NOTARY_APPLE_ID != '')`

另外每个 job 会写 GitHub Step Summary（文件列表与 `version.json`），`macos-keychain.sh cleanup` 用 `if: always()` 保证临时 keychain 清理。`ubuntu-latest` 会尝试下载 `appimagetool`（下载失败只告警，回退 `AppDir.tar.gz`，不让网络波动拖垮 Linux 打包）。

### 需要配置的 GitHub Secrets

在仓库 **Settings → Secrets and variables → Actions** 配置（以下值目前仓库为空，配置前 tag 构建自动走全 unsigned 路径）：

| Secret | 用途 | 格式 |
| --- | --- | --- |
| `WINDOWS_CERT_PFX` | Windows 代码签名证书（PFX/P12） | **base64 字符串**（或 runner 上已存在的 `.pfx` 绝对路径，不推荐把证书预放 runner） |
| `WINDOWS_CERT_PASSWORD` | PFX 密码 | 纯文本密码（存 Secret，绝不写 workflow） |
| `APPLE_CERTIFICATE` | macOS Developer ID Application 证书 + 私钥 | `.p12` 的 **base64 字符串** |
| `APPLE_CERTIFICATE_PASSWORD` | `.p12` 导出密码 | 纯文本密码 |
| `MACOS_SIGN_IDENTITY` | 可选：显式指定签名身份 | 例如 `Developer ID Application: Name (TEAMID)` 或证书 SHA-1；不配时由 `macos-keychain.sh` 自动识别 |
| `APPLE_NOTARY_KEY` | Apple 公证方式 A：App Store Connect API Key（`.p8`） | `.p8` 内容或 `.p8` 的 **base64**（脚本先按文件路径判断，再按 base64 解码） |
| `APPLE_NOTARY_KEY_ID` | API Key ID | 字符串（10 位） |
| `APPLE_NOTARY_ISSUER_ID` | Issuer ID | UUID 字符串 |
| `APPLE_NOTARY_APPLE_ID` | 可选公证方式 B：Apple ID | 邮箱 |
| `APPLE_NOTARY_APP_PASSWORD` | 可选公证方式 B：App 专用密码 | App-specific password |
| `APPLE_NOTARY_TEAM_ID` | 可选公证方式 B：Team ID | 10 位 Team ID |

也可以用 **Repository variable** `WINDOWS_TIMESTAMP_URL`（Settings → Variables）覆盖默认时间戳服务器。

生成 base64（任选一种，输出粘贴为单个 Secret 值；脚本解码前会去除空白/换行）：

```bash
# macOS / Linux / Git Bash（macOS 上用 base64 -i infile 或 openssl base64 -A）
openssl base64 -A -in AuthKey_XXXX.p8
openssl base64 -A -in developer-id.p12
```

```powershell
# PowerShell
[Convert]::ToBase64String([IO.File]::ReadAllBytes("$HOME\path\to\bosk-sign.pfx"))
```

### 密钥管理与安全铁律

1. **绝不入库**：`.pfx`、`.p12`、`.p8`、证书密码、Apple ID 密码、私钥、keychain 密码一律不进 git 仓库、不写进脚本/文档示例真实值、不进 `version.json` 或日志。`.gitignore` 未忽略 `*.pfx` 等后缀，因此更不能把证书文件放进工作区目录（放仓库外的密码库/密钥管理器）。
2. **只用 Secrets（或后续 OIDC/KMS）**：脚本只通过环境变量引用，Windows 临时解码 `.pfx` 用随机文件名并在 `finally` 删除；macOS 临时 `.p8`/`.p12` 随 `trap` / 导入后立即删除；CI 临时 keychain 密码随机生成且任务结束 `always()` 清理。
3. **PR 永不执行签名**：`pull_request` 事件一律 unsigned，避免恶意 PR 修改构建脚本窃取证书或滥用签名身份签署未审计二进制。正式签名只在 tag push 或受信任分支的 `workflow_dispatch` 上发生。
4. **权限最小化**：workflow 默认 `permissions: contents: read`；只有 `publish-draft-release`（仅 tag 触发）单独声明 `contents: write` 用于创建草稿 Release。
5. 需要更高管控时，可把签名相关 secrets 移到 GitHub **Environment**（如 `release`）并配置 required reviewers，再把 `package` job 关联 `environment: release`（当前未绑定 environment，便于先跑通 unsigned 基线）。
6. 泄露应急：立即在 CA / Apple Developer 后台吊销证书或 API key，更换 GitHub Secrets。

---

## 5. 未签名产物说明与本地验证

没有配置证书/密钥时产出的都是**未签名（macOS 亦未公证）**产物，这是预期行为而非打包失败：

- `version.json` 中明确记录 `"signed": false`（macOS 另有 `signatureKind` 和 `notarized` 字段；Linux 包不签名，记录 `"signed": false` 并提示用 SHA-256 校验）。
- 各平台打包脚本日志会明确打印跳过签名/公证的原因。
- 用户侧影响：
  - **Windows**：SmartScreen 可能提示「Windows 已保护你的电脑」（未签名/信誉不足）；可在核对 SHA-256 后选择「仍要运行」。用 `signtool verify /pa ui-workbench.exe` 检查会发现无签名（预期）。
  - **macOS**：Gatekeeper 会提示「无法打开，因为无法验证开发者」；macOS 15 需右键打开无效时去「系统设置 → 隐私与安全性 → 仍要打开」。用 `codesign -dv --verbose=4 Bosk.app`（无签名时报 `code object is not signed at all`）和 `spctl -a -vv Bosk.app` 可确认未签名/未公证状态。
  - **Linux**：`.deb` 未做仓库 GPG 签名，直接下载安装不经过 apt 仓库签名校验；请核对 `SHA256SUMS`。

本地校验命令：

```bash
# Linux / Git Bash（校验文件列表里列出的所有包）
cd dist && sha256sum -c SHA256SUMS

# 单个文件校验（格式 <sha256>  <filename>）
sha256sum -c bosk-0.1.0-linux-x86_64.tar.gz.sha256

# macOS
cd dist && shasum -a 256 -c SHA256SUMS
codesign --verify --deep --strict --verbose=2 Bosk.app     # 有签名时
xcrun stapler validate Bosk.app && spctl -a -t exec -vv Bosk.app  # 已公证时
```

```powershell
# Windows PowerShell
Get-FileHash -Algorithm SHA256 dist\bosk-0.1.0-windows-x86_64.zip
Get-Content dist\bosk-0.1.0-windows-x86_64.zip.sha256
# 对解压后的 exe（或安装器）查 Authenticode 签名状态（zip 容器本身不做 Authenticode）：
Get-AuthenticodeSignature 'C:\path\to\extracted\ui-workbench.exe'
# 安装 Windows SDK 后还可用 signtool 验签：
# signtool verify /pa 'C:\path\to\extracted\ui-workbench.exe'
```

> 关于 `--help` smoke 的注意：`ui-workbench` 当前 CLI 解析（`crates/ui-workbench/src/main.rs`）只识别 `--state-dir`、`--bench` 等既有开关，**未知参数（包括 `--help`）会被当作仓库路径参数并继续打开 GUI 窗口**，不会像 clap 程序那样打印帮助后退出。验证解压后的可执行文件时建议用「检查 PE/ELF/Mach-O 存在与非零大小 + 启动进程观察数秒内不崩溃退出再正常终止进程树」的 smoke，不要指望 `--help` 自动退出。

---

## 6. 更新清单 `signature` 字段、签名脚本与应用内更新器约定（issue #41 / #47）

`crates/updater`（crate 包名 `updater`，CLI/助手二进制 `bosk-updater`）支持三类清单来源（自动识别）：

1. **本目录生成的 `version.json`**（或任意静态 HTTP 托管的同名清单）：
   - 顶层 `version`、`notes`（可选，或用 `body`）、`platform`（`windows` / `macos` / `linux`）、`arch`（`x86_64` / `arm64`，兼容 `amd64` / `aarch64`）；
   - `artifacts` 数组项：`name`、`kind`（优先选择便携包：Windows `zip-portable` / `.zip`，Linux `.tar.gz` 优于 AppImage；`.msi` / `.dmg` / `.deb` / `-setup.exe` / `.minisig` / `.sha256` 不会作为自替换载荷被选中）、`bytes`（或 `size`）、`sha256`、`url`（可选：缺省时按 `version.json` 所在目录解析 `name`；相对路径按 manifest URL 解析）、`signature`（可选）、`signature_url`（可选）；
   - 也支持 `artifacts` 为 map（`{"windows-x86_64": {"url": ..., "sha256": ...}}`）或 `platforms` map 的多平台单文件清单。
2. **GitHub Releases API**（默认端点 `https://api.github.com/repos/ShiningRay/bosk/releases` 列表）：
   - `tag_name`（支持 `v` 前缀）解析为 semver；`draft=true` 永远跳过；`stable` 通道跳过 `prerelease=true`、带 `-beta` 等 semver 预发布后缀以及 `channel: "beta"` 的版本，`beta` 通道接受 prerelease；
   - 产物 SHA-256 解析顺序：asset `sha256` / `digest`（`sha256:...`）→ release 中 `version.json` 资产 → `<asset>.sha256` sidecar 资产 → `SHA256SUMS` 资产（#40 `publish-draft-release` 默认上传 `SHA256SUMS`）→ `<artifact_url>.sha256` sidecar。**sha256 缺失一律拒绝（`MissingSha256`），绝不跳过完整性校验**。

### `signature` / `signature_url` 字段格式

支持两类签名格式（公钥统一为 Ed25519 公钥）：

| 格式 | 签名内容 | 公钥格式 | 说明 |
| --- | --- | --- | --- |
| 原始 detached Ed25519（推荐默认） | 对**产物原始字节**做纯 Ed25519 签名（64 字节） | 32 字节原始公钥的 base64 或 hex | `signature` 写 base64 单行字符串（或 hex）；或写 `<artifact>.sig` sidecar 并用 `signature_url` 指向它 |
| minisign Ed25519 `.minisig`（`minisign -G -E` 密钥） | `ED`（默认 BLAKE2b-512 预哈希后 Ed25519）与 `Ed`（`-l` legacy 直接对字节签名），并校验 key id 与全局签名（`sig \|\| trusted_comment`） | minisign 42 字节公钥（`Ed`+key id+公钥）的 base64 单行，或 `.pub` 两行全文 | `signature` 可直接内联 `.minisig` 多行文本；未给 `signature` 且配置了公钥时会依次探测 `<artifact_url>.minisig`、`<artifact_url>.sig` sidecar（404 忽略） |

- 不支持 minisign 0.13+ 默认的 **SLH-DSA** 密钥（`.minisig2`，`SL` 算法头），遇到会明确报 `SignatureUnsupported`，绝不跳过验签。
- 显式给出的签名**不匹配 / 被篡改**时，即使 `require_signature=false` 也会拒绝并清理（`SignatureInvalid`）。
- 未配置公钥时：无签名记录为 `unsigned`（「未签名」，仅校验 SHA-256）不阻塞；有签名记录为 `unverified_no_key`（无法验证）。
- 开启 `update.require_signature=true`（或 `UpdaterConfig.require_signature=true`）：**必须配置公钥**（否则配置直接报错），且产物必须带有效签名（内联、`signature_url` 或隐式 sidecar），否则拒绝并清理下载文件。
- `update.public_key` 存放的是**公钥**（非机密），不触发 secret 守卫；发布私钥绝不能写入任何设置 JSON、`version.json` 或仓库。

### 签名辅助脚本 `scripts/package/sign-updates.py`

纯 Python 标准库 + 系统 `openssl` CLI（OpenSSL 3.x `pkeyutl -rawin` 纯 Ed25519 签名），签名后立即用公钥自验通过才写出：

```bash
# 1) 离线生成 Ed25519 密钥对（私钥放仓库外安全位置，绝不提交；.gitignore 不忽略 *.pem）
openssl genpkey -algorithm Ed25519 -out /secure/path/bosk-update-ed25519.pem

# 2) 对打包产物签名，写 <artifact>.sig sidecar，并把 base64 signature 写进 dist/version.json
python scripts/package/sign-updates.py \
  --key /secure/path/bosk-update-ed25519.pem \
  --artifacts dist/bosk-0.2.0-windows-x86_64.zip \
  --version-json dist/version.json \
  --write-sidecars --update-manifest
# 输出末尾打印 UPDATE_PUBLIC_KEY_BASE64=<公钥 base64>，即为客户端 update.public_key 的值
```

> 若使用 minisign CLI 而非上述脚本，可用 `minisign -G -E` 生成 Ed25519 密钥，`minisign -S -m <artifact>` 得到 `<artifact>.minisig` 与 `.pub` 公钥，同样可被本更新器原生验证。

### `update.*` 设置键（存于 `<state-dir>/settings.json` 扁平键 map）

`crates/updater` 的 `UpdaterSettings` / `UpdaterConfig` 直接读写与 `ui-workbench` `SettingsStore` 相同格式的扁平 `settings.json`（`BTreeMap<String, Value>`），只增改下列 `update.*` 键，不改动其他既有键，并沿用同一 secret 键守卫：

| 键 | 类型与默认值 | 说明 |
| --- | --- | --- |
| `update.channel` | string，`"stable"` | `"stable"` 或 `"beta"` |
| `update.endpoint` | string，`https://api.github.com/repos/ShiningRay/bosk/releases` | manifest URL 或 GitHub Releases API URL（也接受 `owner/repo` 或 `https://github.com/owner/repo` 简写）；非回环地址强制 HTTPS（本机 `127.0.0.1` / `localhost` 回环 HTTP 允许用于本地测试） |
| `update.auto_check` | bool，`true` | 是否允许应用调用定时检查器；定时检查**只提示有新版本，绝不自动下载/安装/重启** |
| `update.require_signature` | bool，`false` | 是否强制要求有效签名 |
| `update.check_interval_hours` | int，`24` | 定时检查间隔小时数 |
| `update.public_key` | string 或 null，null | 更新验证公钥（base64/hex 原始 Ed25519 或 minisign 公钥） |
| `update.rollout_cohort` | string 或 null，null | 可选灰度分组名，匹配 manifest `rollout.cohorts` 白名单；不破坏既有六键，同样不触发 secret 守卫 |

### 灰度分批、版本冻结、撤版与回滚策略（issue #47）

更新清单（`version.json` / 静态清单 / `{"releases": [...]}` 外层或各 release 对象）可附带以下可选策略字段；`crates/updater` 在 `check` / `download` / `apply` 各阶段都会复核，未通过时不下载、不安装。完整字段与 API 文档见 `crates/updater/README.md`。

| 清单字段 | 取值 | 作用 |
| --- | --- | --- |
| `rollout` | bool 或对象：`percentage`（0–100，默认 100）、`salt`、`cohorts`（分组白名单）、`channels`（`stable`/`beta` 白名单）、`min_version` / `max_version`（当前版本闭区间过滤）、`freeze`（暂停灰度）、`reason` | 安装 ID（首次运行生成并持久化到 `updater-state.json` 的 `install_id`）与 `salt` 做 SHA-256 稳定分桶 0–99，`bucket < percentage` 命中；同一安装 ID 跨检查确定一致。未命中返回 `CheckOutcome::NotInRollout`，不下载不安装 |
| `freeze` | bool 或对象：`all`、`channels`、`versions`（精确版本或 `>=0.2.0 <0.3.0` 比较器范围，字符串/数组）、`reason` | 冻结全部 / 指定通道 / 指定版本区间；检查返回 `CheckOutcome::Frozen` 并给出原因，不下载不安装 |
| `min_supported_version` | semver 字符串 | 最低安全版本：当前版本低于该值时即使冻结也允许升级到不低于该值的最低可用版本（`freeze_reason` 标注安全例外）；当前版本已达到该值时绝不降级 |
| `yanked_versions` | semver 字符串数组（允许 `v` 前缀） | 撤版列表：当前版本命中时返回 `CheckOutcome::RollbackRequired`（拒绝继续该版本，即使清单有更新版本），并附带可用旧版本备份（`RollbackAction::BackupAvailable`）或手动回滚提示（`RollbackAction::ManualRequired`）；被撤回版本也不再作为升级目标 |
| `rollback_to` | semver 字符串 | 推荐回退版本：当前版本被撤回时优先匹配该版本的旧备份；`bosk-updater rollback` 可省略 `--backup` 自动从状态文件恢复该备份并拉起旧版 |

状态文件 `updater-state.json` 追加 `install_id`、`last_check_message` 与 `update_history`（`attempt` / `succeeded` / `failed` / `auto_rolled_back` / `rollback_requested` / `manual_rollback`，含 `from_version` / `to_version` / `backup_path` / `reason`）。健康检查失败（exit 42）触发的自动回滚沿用既有 `bosk-updater --apply-update` 助手流程并写入 `auto_rolled_back` 历史与原因。

### 安装与回滚安全边界

- `check` / `download` / 定时检查都**不会**改动正式安装目录。只有显式调用 `Updater::install_and_restart`（或 CLI `bosk-updater install-and-restart`）才会准备安装并派生独立更新助手 `bosk-updater --apply-update --plan <plan.json>`。
- 助手等待指定旧进程 PID 退出（默认当前调用进程 PID，超时则不碰任何文件直接报错）→ 在目标同卷准备完整副本 → 将旧目标目录/`Bosk.app`/exe `rename` 到同级 `.bosk-backup-*` 备份 → 新副本 `rename` 就位 → 可选 `--verify-arg` 健康检查 → 拉起新进程（`--restart-arg` 传参）。替换失败、健康检查失败或拉起失败都会自动从备份恢复旧版本并重新拉起旧版本，结果写入 `updater-state.json` 与独立 `apply-result.json`。
- Windows 调用方若以子进程方式调用 `bosk-updater install-and-restart`，请用文件/空句柄重定向其 stdout/stderr 并用进程退出等待（`.status()`），不要用 `.output()` 等孙进程不持有的管道 EOF，避免与等待调用方退出的助手互相等待。

---

## 7. 当前验证边界与未实现清单（如实声明）

脚本支持 ≠ 已在目标平台用真实证书/工具跑通。每次 PR / 报告中的已验证与未验证项以当次实测为准；基线未验证项如下：

- **未验证（无代码签名证书 / Apple 凭据）**：Windows `signtool` 真实签名与链信任验证、macOS `codesign` Developer ID 签名 + `notarytool` 公证 + `stapler` 装订 + `spctl` Gatekeeper 放行。脚本路径与命令已实现，无凭据时走明确的跳过逻辑。
- **未验证（本机无 WiX / NSIS 工具）**：`Bosk.wxs` 的 `wix build` 实际编译与 MSI 安装/卸载、`installer.nsi` 的 `makensis` 实际编译与安装/卸载。脚本已提供 `auto` 跳过与显式参数报错逻辑，XML 做语法检查。CI 的 `windows-latest` 若自带相应工具会自动构建对应安装器并上传（以当次 CI 产物清单为准）。
- **未验证（无 Flatpak 工具/运行时）**：`flatpak-builder` 构建、`org.freedesktop.Platform//24.08` 运行时拉取、Flatpak 沙箱内启动与沙箱内 git 桥接。已交付并校验 JSON 语法和离线 source sha256 的 manifest。
- **Linux 安装与桌面运行**：本机 WSL 无显示合成器/GPUI 运行库完整环境时只做 `dpkg-deb` 包结构、控制字段、解包文件与 `.desktop`/manifest 校验；安装（`apt install`/`dpkg -i`）与 GUI 启动需在目标 Linux 桌面环境实测（CI 只验证构建与打包，不跑 GUI 安装）。
- **macOS GUI 启动**：若只在 CI 跑 `macos.sh`，CI 验证了 `.app` 组装、`Info.plist` 校验、`codesign`/`hdiutil`（如执行）与压缩打包，不等于已在真实 macOS 桌面点击启动测试过 UI（Linux/macOS 的 UI 真机验证现状见根 `README.md`）。
- **自动更新**：应用内更新器核心（`crates/updater`）已实现（见第 6 节），含 #47 灰度分批、版本冻结、最低安全版本、yanked 撤版回滚与更新历史（`check` / `download` / `apply` 全阶段门禁；本地真实跨进程/HTTP 演练见 `crates/updater/tests/rollout_policy.rs` 与 `rollout_e2e.rs`）；差分增量更新与 UI 更新提示面板接入不在本期核心 crate 范围内。macOS/Linux 真机 GUI 安装目录替换与真实受信代码签名证书链未在本机验证（Windows 真进程替换/重启/回滚已在 `crates/updater` 端到端测试实跑）。
