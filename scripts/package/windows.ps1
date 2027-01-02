# Bosk Windows packaging script (issue #40 / docs/plan.md section 7 Phase 3).
#
# ASCII-only source so both Windows PowerShell 5.1 (ANSI default without BOM) and
# PowerShell 7 (UTF-8) parse this file identically. User-facing docs live in README.md (Chinese).
#
# Examples:
#   pwsh -File scripts/package/windows.ps1
#   pwsh -File scripts/package/windows.ps1 -SkipBuild -Installer auto
#   pwsh -File scripts/package/windows.ps1 -Unsigned -SkipBuild
#   pwsh -File scripts/package/windows.ps1 -SkipBuild -SignOnly

[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$Unsigned,
    [switch]$SignOnly,
    [ValidateSet('auto', 'none', 'wix', 'nsis')]
    [string]$Installer = 'auto',
    [string]$OutDir = '',
    [string]$BinaryPath = '',
    [string]$Version = '',
    [string]$ArchLabel = 'x86_64',
    [string]$TimestampUrl = '',
    [switch]$KeepPortableDir
)

$ErrorActionPreference = 'Stop'

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RepoRoot 'dist'
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path $OutDir).Path

if ([string]::IsNullOrWhiteSpace($BinaryPath)) {
    $BinaryPath = Join-Path $RepoRoot 'target\release\ui-workbench.exe'
}

function Get-WorkspaceVersion {
    $cargoToml = Join-Path $RepoRoot 'Cargo.toml'
    $inWsPackage = $false
    foreach ($line in [System.IO.File]::ReadAllLines($cargoToml)) {
        if ($line -match '^\[workspace\.package\]') { $inWsPackage = $true; continue }
        if ($line -match '^\[') { $inWsPackage = $false }
        if ($inWsPackage -and $line -match '^\s*version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    throw "Cannot read [workspace.package] version from $cargoToml"
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    if (-not [string]::IsNullOrWhiteSpace($env:BOSK_VERSION)) {
        $Version = $env:BOSK_VERSION
    } else {
        $Version = Get-WorkspaceVersion
    }
}

if ([string]::IsNullOrWhiteSpace($TimestampUrl)) {
    if (-not [string]::IsNullOrWhiteSpace($env:WINDOWS_TIMESTAMP_URL)) {
        $TimestampUrl = $env:WINDOWS_TIMESTAMP_URL
    } else {
        $TimestampUrl = 'http://timestamp.digicert.com'
    }
}

$IsUnsignedMode = $Unsigned -or ($env:BOSK_UNSIGNED -eq '1') -or ($env:BOSK_UNSIGNED -eq 'true')
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$AssetBase = "bosk-$Version-windows-$ArchLabel"

function Write-Utf8Text {
    param([string]$Path, [string]$Text)
    $normalized = $Text -replace "`r`n", "`n"
    [System.IO.File]::WriteAllText($Path, $normalized, $Utf8NoBom)
}

function Write-HashFile {
    param([string]$FilePath)
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $FilePath).Hash.ToLowerInvariant()
    $name = Split-Path $FilePath -Leaf
    Write-Utf8Text -Path "$FilePath.sha256" -Text "$hash  $name`n"
}

function Find-SignTool {
    $cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $kitRoots = @()
    if (${env:ProgramFiles(x86)}) { $kitRoots += (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin') }
    if ($env:ProgramFiles) { $kitRoots += (Join-Path $env:ProgramFiles 'Windows Kits\10\bin') }
    foreach ($kitBin in $kitRoots) {
        $direct = Join-Path $kitBin 'x64\signtool.exe'
        if (Test-Path -LiteralPath $direct) { return $direct }
        if (Test-Path -LiteralPath $kitBin) {
            $versionDirs = Get-ChildItem -LiteralPath $kitBin -Directory -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -match '^\d+\.\d+\.\d+' } |
                Sort-Object -Property Name -Descending
            foreach ($d in $versionDirs) {
                $candidate = Join-Path $d.FullName 'x64\signtool.exe'
                if (Test-Path -LiteralPath $candidate) { return $candidate }
            }
        }
    }
    return $null
}

function Invoke-SignFile {
    param([string]$TargetFile)
    if ($IsUnsignedMode) {
        Write-Host "[package:windows] unsigned mode: skipping code signing for $(Split-Path $TargetFile -Leaf) (unsigned artifact)."
        return $false
    }
    $pfxSetting = $env:WINDOWS_CERT_PFX
    if ([string]::IsNullOrWhiteSpace($pfxSetting)) {
        Write-Host "[package:windows] SKIP code signing: WINDOWS_CERT_PFX is not set. Producing UNSIGNED binary/installer."
        return $false
    }

    $password = $env:WINDOWS_CERT_PASSWORD
    if ([string]::IsNullOrWhiteSpace($password)) {
        $password = $env:WINDOWS_CERT_PFX_PASSWORD
    }

    $signtool = Find-SignTool
    if ([string]::IsNullOrWhiteSpace($signtool)) {
        throw "signtool.exe not found. Install Windows 10/11 SDK (or run on a Developer Command Prompt) to sign $TargetFile."
    }

    $tempPfx = $null
    try {
        $isExistingFile = $false
        if ($pfxSetting.Length -lt 250) {
            $isExistingFile = Test-Path -LiteralPath $pfxSetting -PathType Leaf
        }
        if ($isExistingFile) {
            $pfxPath = (Resolve-Path -LiteralPath $pfxSetting).Path
        } else {
            $cleanB64 = ($pfxSetting -replace '\s', '')
            try {
                $pfxBytes = [Convert]::FromBase64String($cleanB64)
            } catch {
                throw "WINDOWS_CERT_PFX is neither an existing .pfx file path nor valid base64 content."
            }
            $tempPfx = Join-Path ([System.IO.Path]::GetTempPath()) ("bosk-sign-" + [guid]::NewGuid().ToString('N') + ".pfx")
            [System.IO.File]::WriteAllBytes($tempPfx, $pfxBytes)
            $pfxPath = $tempPfx
        }

        $signArgs = @('sign', '/fd', 'SHA256', '/td', 'SHA256', '/tr', $TimestampUrl, '/f', $pfxPath)
        if (-not [string]::IsNullOrWhiteSpace($password)) {
            $signArgs += @('/p', $password)
        }
        $signArgs += $TargetFile

        Write-Host "[package:windows] Signing $TargetFile with signtool ($signtool), digest=SHA256, timestamp=$TimestampUrl"
        & $signtool @signArgs | Out-Host
        if ($LASTEXITCODE -ne 0) {
            throw "signtool sign failed with exit code $LASTEXITCODE for $TargetFile"
        }

        $authSig = Get-AuthenticodeSignature -LiteralPath $TargetFile
        if ($env:WINDOWS_VERIFY_CHAIN -eq '0') {
            # Self-signed / untrusted test certs: chain trust will fail signtool verify (with or without /pa).
            # Verify signature block exists and embedded hash is not tampered (Status -ne HashMismatch) instead.
            if ($null -eq $authSig.SignerCertificate -or $authSig.Status -eq 'HashMismatch') {
                throw "Signature integrity/presence check failed (WINDOWS_VERIFY_CHAIN=0) for $TargetFile (status=$($authSig.Status))"
            }
            Write-Host "[package:windows] Signature presence + integrity verified WITHOUT chain trust (WINDOWS_VERIFY_CHAIN=0, self-signed/test mode): status=$($authSig.Status), Subject=$($authSig.SignerCertificate.Subject)"
        } else {
            & $signtool verify /pa $TargetFile | Out-Host
            if ($LASTEXITCODE -ne 0) {
                throw "signtool verify /pa failed with exit code $LASTEXITCODE for $TargetFile (for self-signed test certs set WINDOWS_VERIFY_CHAIN=0)"
            }
            Write-Host "[package:windows] Signature verified with chain trust: $($authSig.Status), SignerCertificate Subject=$($authSig.SignerCertificate.Subject)"
        }
        return $true
    } finally {
        if ($tempPfx -and (Test-Path -LiteralPath $tempPfx)) {
            # Retry briefly: AV/indexer or CNG key handle may release the PFX moments after signtool exits.
            for ($attempt = 0; $attempt -lt 5; $attempt++) {
                try {
                    [System.IO.File]::Delete($tempPfx)
                    break
                } catch {
                    Start-Sleep -Milliseconds 200
                }
            }
            if (Test-Path -LiteralPath $tempPfx) {
                Write-Warning "Failed to remove temporary PFX file $tempPfx after retries; remove it manually."
            }
        }
    }
}

function Write-Sha256Sums {
    $sumsPath = Join-Path $OutDir 'SHA256SUMS'
    $lines = @()
    $files = Get-ChildItem -LiteralPath $OutDir -File | Where-Object {
        ($_.Name -like 'bosk-*' -and $_.Extension -in @('.zip', '.msi')) -or ($_.Name -like 'bosk-*-setup.exe')
    } | Sort-Object -Property Name
    foreach ($f in $files) {
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $f.FullName).Hash.ToLowerInvariant()
        $lines += "$hash  $($f.Name)"
    }
    Write-Utf8Text -Path $sumsPath -Text (($lines -join "`n") + "`n")
}

if ($SignOnly) {
    if (-not (Test-Path -LiteralPath $BinaryPath -PathType Leaf)) {
        throw "Binary not found for -SignOnly: $BinaryPath"
    }
    $null = Invoke-SignFile -TargetFile $BinaryPath
    Write-Host "[package:windows] -SignOnly done."
    exit 0
}

if (-not $SkipBuild) {
    Write-Host "[package:windows] Building ui-workbench release: cargo build --release -p ui-workbench"
    Push-Location $RepoRoot
    try {
        & cargo build --release -p ui-workbench | Out-Host
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release -p ui-workbench failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path -LiteralPath $BinaryPath -PathType Leaf)) {
    throw "Binary not found: $BinaryPath. Build with 'cargo build --release -p ui-workbench' first or pass -BinaryPath."
}

$certConfigured = -not [string]::IsNullOrWhiteSpace($env:WINDOWS_CERT_PFX)
$binarySigned = $false
if ($IsUnsignedMode) {
    Write-Host "[package:windows] unsigned mode requested: binary and installers will not be code-signed."
} elseif ($certConfigured) {
    $existingSig = Get-AuthenticodeSignature -LiteralPath $BinaryPath
    if ($existingSig.Status -eq 'Valid') {
        Write-Host "[package:windows] $BinaryPath already has a valid Authenticode signature; reusing it."
        $binarySigned = $true
    } else {
        $binarySigned = Invoke-SignFile -TargetFile $BinaryPath
    }
} else {
    Write-Host "[package:windows] No code signing certificate configured (WINDOWS_CERT_PFX unset). Skipping code signing; artifacts are UNSIGNED."
}

$StageParent = Join-Path $RepoRoot 'target\package-work\windows\stage'
$StageDir = Join-Path $StageParent $AssetBase
if (Test-Path -LiteralPath $StageDir) {
    Remove-Item -LiteralPath $StageDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

# Copy from the actual (already signed) binary path.
Copy-Item -LiteralPath $BinaryPath -Destination (Join-Path $StageDir 'ui-workbench.exe') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'README.md') -Destination $StageDir -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'LICENSE') -Destination $StageDir -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'docs') -Destination (Join-Path $StageDir 'docs') -Recurse -Force

$stagedExe = Join-Path $StageDir 'ui-workbench.exe'
$binarySha = (Get-FileHash -Algorithm SHA256 -LiteralPath $stagedExe).Hash.ToLowerInvariant()
$docsCount = (Get-ChildItem -LiteralPath (Join-Path $StageDir 'docs') -Recurse -File | Measure-Object).Count
$gitCommit = 'unknown'
try {
    $gitOut = & git -C $RepoRoot rev-parse HEAD 2>$null
    if ($LASTEXITCODE -eq 0 -and $gitOut) { $gitCommit = ([string]$gitOut).Trim() }
} catch { }

$bundleManifest = [ordered]@{
    schemaVersion = 1
    product = 'bosk'
    packageName = 'ui-workbench'
    version = $Version
    platform = 'windows'
    arch = $ArchLabel
    targetTriple = 'x86_64-pc-windows-msvc'
    license = 'LicenseRef-MITNC-1.0'
    gitCommit = $gitCommit
    buildTimeUtc = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')
    toolchain = ((& rustc --version) -join ' ')
    signed = [bool]$binarySigned
    binarySha256 = $binarySha
    contents = [ordered]@{
        binary = 'ui-workbench.exe'
        readme = 'README.md'
        license = 'LICENSE'
        docsDirectory = 'docs'
        docsFileCount = $docsCount
    }
}
Write-Utf8Text -Path (Join-Path $StageDir 'version.json') -Text (($bundleManifest | ConvertTo-Json -Depth 8) + "`n")

if ($KeepPortableDir) {
    $keepDir = Join-Path (Join-Path $OutDir 'portable') $AssetBase
    if (Test-Path -LiteralPath $keepDir) { Remove-Item -LiteralPath $keepDir -Recurse -Force }
    Copy-Item -LiteralPath $StageDir -Destination $keepDir -Recurse -Force
    Write-Host "[package:windows] Portable directory also kept at: $keepDir"
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
$ZipPath = Join-Path $OutDir "$AssetBase.zip"
if (Test-Path -LiteralPath $ZipPath) { Remove-Item -LiteralPath $ZipPath -Force }
Write-Host "[package:windows] Creating zip: $ZipPath"
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $StageDir,
    $ZipPath,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $true
) | Out-Null

# Self-verify zip entries.
$archive = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
try {
    $entryNames = @($archive.Entries | ForEach-Object { $_.FullName -replace '\\', '/' })
    $requiredSuffixes = @('ui-workbench.exe', 'README.md', 'LICENSE', 'docs/plan.md', 'version.json')
    foreach ($suffix in $requiredSuffixes) {
        $found = $entryNames | Where-Object { $_ -like "*/$suffix" -or $_ -eq $suffix }
        if (-not $found) { throw "Zip verification failed: missing entry ending with $suffix" }
    }
    Write-Host "[package:windows] Zip self-verification passed ($($entryNames.Count) entries; top-level folder: $($AssetBase)/)."
} finally {
    $archive.Dispose()
}

Write-HashFile -FilePath $ZipPath

# Optional MSI (WiX v4+) / NSIS installers.
$MsiVersion = $Version
if ($Version -match '^\d+\.\d+\.\d+') { $MsiVersion = $Matches[0] } else { $MsiVersion = '0.1.0' }

$producedInstallers = @()
$installerNotes = @()

$wixCmd = Get-Command wix.exe -ErrorAction SilentlyContinue
if (-not $wixCmd) { $wixCmd = Get-Command wix -ErrorAction SilentlyContinue }
$makensisCmd = Get-Command makensis.exe -ErrorAction SilentlyContinue
if (-not $makensisCmd) { $makensisCmd = Get-Command makensis -ErrorAction SilentlyContinue }

$buildWix = ($Installer -eq 'wix') -or ($Installer -eq 'auto' -and $null -ne $wixCmd)
$buildNsis = ($Installer -eq 'nsis') -or ($Installer -eq 'auto' -and $null -ne $makensisCmd)

if ($buildWix) {
    if ($null -eq $wixCmd) {
        throw "-Installer wix requested but WiX v4+ CLI ('wix') was not found. Install with: dotnet tool install --global wix"
    }
    $wxsPath = Join-Path $PSScriptRoot 'windows\Bosk.wxs'
    $MsiPath = Join-Path $OutDir "$AssetBase.msi"
    if (Test-Path -LiteralPath $MsiPath) { Remove-Item -LiteralPath $MsiPath -Force }
    $wixExe = if ($wixCmd.Source) { $wixCmd.Source } else { $wixCmd.Name }
    Write-Host "[package:windows] Building MSI with WiX CLI: $MsiPath"
    & $wixExe build $wxsPath -arch x64 "-dProductVersion=$MsiVersion" "-dSourceDir=$StageDir" -o $MsiPath | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "wix build failed with exit code $LASTEXITCODE" }
    if (-not (Test-Path -LiteralPath $MsiPath -PathType Leaf)) { throw "WiX reported success but MSI missing: $MsiPath" }
    $msiSigned = Invoke-SignFile -TargetFile $MsiPath
    Write-HashFile -FilePath $MsiPath
    $producedInstallers += [ordered]@{
        name = (Split-Path $MsiPath -Leaf)
        kind = 'msi-wix'
        bytes = (Get-Item -LiteralPath $MsiPath).Length
        sha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $MsiPath).Hash.ToLowerInvariant()
        signed = [bool]$msiSigned
    }
} elseif ($Installer -eq 'auto') {
    $installerNotes += 'WiX v4+ (wix) not found: MSI skipped.'
}

if ($buildNsis) {
    if ($null -eq $makensisCmd) {
        throw "-Installer nsis requested but makensis was not found. Install NSIS and add it to PATH."
    }
    $nsiPath = Join-Path $PSScriptRoot 'windows\installer.nsi'
    $NsisPath = Join-Path $OutDir "$AssetBase-setup.exe"
    if (Test-Path -LiteralPath $NsisPath) { Remove-Item -LiteralPath $NsisPath -Force }
    $nsisExe = if ($makensisCmd.Source) { $makensisCmd.Source } else { $makensisCmd.Name }
    $nsisArgs = @(
        '/V2',
        "/DVERSION=$MsiVersion",
        "/DSRCDIR=$StageDir",
        "/DOUTFILE=$NsisPath",
        $nsiPath
    )
    Write-Host "[package:windows] Building NSIS installer: $NsisPath"
    & $nsisExe @nsisArgs | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "makensis failed with exit code $LASTEXITCODE" }
    if (-not (Test-Path -LiteralPath $NsisPath -PathType Leaf)) { throw "makensis reported success but output missing: $NsisPath" }
    $nsisSigned = Invoke-SignFile -TargetFile $NsisPath
    Write-HashFile -FilePath $NsisPath
    $producedInstallers += [ordered]@{
        name = (Split-Path $NsisPath -Leaf)
        kind = 'nsis-exe'
        bytes = (Get-Item -LiteralPath $NsisPath).Length
        sha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $NsisPath).Hash.ToLowerInvariant()
        signed = [bool]$nsisSigned
    }
} elseif ($Installer -eq 'auto') {
    $installerNotes += 'NSIS (makensis) not found: NSIS setup exe skipped.'
}

if ($installerNotes.Count -gt 0) {
    foreach ($n in $installerNotes) { Write-Host "[package:windows] $n (see scripts/package/README.md for tool installation)" }
}
if ($Installer -eq 'none') {
    Write-Host "[package:windows] -Installer none: only portable zip generated."
}

$zipItem = Get-Item -LiteralPath $ZipPath
$artifacts = @(
    [ordered]@{
        name = $zipItem.Name
        kind = 'zip-portable'
        bytes = $zipItem.Length
        sha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $ZipPath).Hash.ToLowerInvariant()
        signed = [bool]$binarySigned
    }
) + $producedInstallers

$topManifest = [ordered]@{
    schemaVersion = 1
    product = 'bosk'
    packageName = 'ui-workbench'
    version = $Version
    platform = 'windows'
    arch = $ArchLabel
    license = 'LicenseRef-MITNC-1.0'
    gitCommit = $gitCommit
    buildTimeUtc = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')
    signed = [bool]$binarySigned
    binarySigned = [bool]$binarySigned
    binarySha256 = $binarySha
    signingNote = $(if ($binarySigned) { 'Authenticode signed and verified with signtool' } else { 'Unsigned (no certificate configured or unsigned mode requested)' })
    installerNotes = $installerNotes
    artifacts = $artifacts
}
Write-Utf8Text -Path (Join-Path $OutDir 'version.json') -Text (($topManifest | ConvertTo-Json -Depth 8) + "`n")
Write-Sha256Sums

Write-Host "[package:windows] Artifacts in ${OutDir}:"
Get-ChildItem -LiteralPath $OutDir -File | Sort-Object -Property Name | ForEach-Object {
    $h = (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant()
    Write-Host ("  {0,-52} {1,12} bytes  sha256={2}" -f $_.Name, $_.Length, $h)
}
Write-Host ("[package:windows] Binary signed: {0}" -f $binarySigned)
