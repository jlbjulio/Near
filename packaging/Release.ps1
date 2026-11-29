# Builds Near and packs release\Near-<version>-setup.exe, its update signature (.sig) and
# Near-<version>-windows-x64.zip with SHA256SUMS.txt. Publishes nothing.
# -NativeDir: the folder holding the native DLLs and models\ pinned in packaging\native-files.sha256 (target\release
#   has the current copies).
# -UpdateKey: the update signing key (PKCS#8 PEM, P-256). Near installs an update only when its .sig verifies.
# -Iscc: Inno Setup 6.7+'s ISCC.exe, when it is not in a default install folder.
param(
    [Parameter(Mandatory)][string]$NativeDir,
    [string]$UpdateKey=(Join-Path $env:USERPROFILE '.near\update-signing-key.pem'),
    [switch]$SkipBuild,
    [string]$Iscc
)
# The usbip-win2 installer bundled in the setup, pinned to the release asset's SHA-256.
$usbipName='USBip-0.9.8.1-x64.exe'
$usbipUrl="https://github.com/vadimgrn/usbip-win2/releases/download/v.0.9.8.1/$usbipName"
$usbipHash='38cad6d4432b52d5bb9409d9ad03b72fdffc4ada4cd3a48fbeca1a2752a8518a'
if(-not $Iscc) {
    $Iscc=@("$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe","${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe","$env:ProgramFiles\Inno Setup 6\ISCC.exe") |
        Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
}
if(-not $Iscc){throw 'Inno Setup 6 not found: install it (winget install JRSoftware.InnoSetup) or pass -Iscc.'}
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'ReleaseFunctions.ps1')
if(-not (Test-Path -LiteralPath $UpdateKey -PathType Leaf)){throw "Update signing key not found: $UpdateKey. Pass -UpdateKey."}
$root=[IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$NativeDir=[IO.Path]::GetFullPath($NativeDir)
# Loaded from Near.exe's folder at run time (the DeepFilterNet 3 model too, as voice/src/deep_filter.rs expects).
$nativeFiles=Read-NativeManifest (Join-Path $PSScriptRoot 'native-files.sha256')
Assert-NativeFiles $NativeDir $nativeFiles
Push-Location -LiteralPath $root
try {
    $logRoot=Join-Path $root 'evidence'
    New-Item -ItemType Directory -Path $logRoot -Force | Out-Null
    if(-not $SkipBuild) {
        $vswhere=Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        $installation=& $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if(-not $installation){throw 'Microsoft C++ Build Tools not found.'}
        $setup=Join-Path $installation 'VC\Auxiliary\Build\vcvars64.bat'
        cmd /c "`"$setup`" >nul && set" | ForEach-Object {
            if($_ -match '^([^=]+)=(.*)$'){[Environment]::SetEnvironmentVariable($matches[1],$matches[2],'Process')}
        }
        # The web UI goes into Near.exe at build time (app/build.rs embeds app/web). npm ci every time: the UI is
        # built from exactly the locked packages, not whatever node_modules holds.
        Push-Location -LiteralPath (Join-Path $root 'ui')
        try {
            & npm ci *> (Join-Path $logRoot 'release-npm-ci.log')
            if($LASTEXITCODE){throw 'npm ci failed. See evidence/release-npm-ci.log.'}
            & npm run build *> (Join-Path $logRoot 'release-ui.log')
            if($LASTEXITCODE){throw 'UI build failed. See evidence/release-ui.log.'}
        } finally {Pop-Location}
        & cargo test --locked --quiet --workspace --exclude near-voice *> (Join-Path $logRoot 'release-tests.log')
        if($LASTEXITCODE){throw 'Tests failed. See evidence/release-tests.log.'}
        & cargo build --locked --release --quiet --workspace *> (Join-Path $logRoot 'release-build.log')
        if($LASTEXITCODE){throw 'Build failed. See evidence/release-build.log.'}
        # near-voice's tests load every mic model with the real DLLs from target\release (voice/src/native.rs).
        $testDir=Join-Path $root 'target\release'
        if($NativeDir.TrimEnd('\') -ne $testDir) {
            foreach($entry in $nativeFiles) {
                $target=Join-Path $testDir $entry.File
                New-Item -ItemType Directory -Path (Split-Path $target) -Force | Out-Null
                Copy-Item -LiteralPath (Join-Path $NativeDir $entry.File) -Destination $target -Force
            }
        }
        & cargo test --locked --release --quiet -p near-voice *> (Join-Path $logRoot 'release-voice-tests.log')
        if($LASTEXITCODE){throw 'near-voice tests failed. See evidence/release-voice-tests.log.'}
    }
    $version=(Select-String -LiteralPath (Join-Path $root 'app\Cargo.toml') -Pattern '^version = "([^"]+)"$').Matches[0].Groups[1].Value
    $release=Join-Path $root 'release'
    $bundle=Join-Path $root "packaging\work\Near-$version-windows-x64"
    $binaryZip=Join-Path $release "Near-$version-windows-x64.zip"
    if(Test-Path -LiteralPath $binaryZip){throw 'Release output already exists. Archive it before rebuilding.'}
    if(Test-Path -LiteralPath $bundle){Remove-Item -LiteralPath $bundle -Recurse -Force}
    New-Item -ItemType Directory -Path $release,$bundle -Force | Out-Null
    Copy-Item -LiteralPath 'target\release\Near.exe','target\release\NearService.exe' -Destination $bundle
    foreach($entry in $nativeFiles) {
        $target=Join-Path $bundle $entry.File
        New-Item -ItemType Directory -Path (Split-Path $target) -Force | Out-Null
        Copy-Item -LiteralPath (Join-Path $NativeDir $entry.File) -Destination $target
    }
    # Shipped beside the binaries for the GPL; the app's Legal page opens its own embedded copies.
    Copy-Item -LiteralPath 'LICENSE' -Destination (Join-Path $bundle 'LICENSE.txt')
    Copy-Item -LiteralPath 'THIRD-PARTY-NOTICES.md' -Destination (Join-Path $bundle 'THIRD-PARTY-NOTICES.txt')
    Copy-Item -LiteralPath 'licenses' -Destination $bundle -Recurse
    Compress-Archive -LiteralPath (Get-ChildItem -LiteralPath $bundle).FullName -DestinationPath $binaryZip -CompressionLevel Optimal
    $usbip=Join-Path $root "packaging\work\$usbipName"
    if(-not (Test-Path -LiteralPath $usbip)){Invoke-WebRequest -Uri $usbipUrl -OutFile $usbip -UseBasicParsing}
    if((Get-FileHash -LiteralPath $usbip -Algorithm SHA256).Hash -ne $usbipHash) {
        Remove-Item -LiteralPath $usbip
        throw "$usbipName does not match its pinned SHA-256."
    }
    $setup=Join-Path $release "Near-$version-setup.exe"
    & $Iscc /Qp "/DAppVersion=$version" "/DBundleDir=$bundle" "/DUsbipSetup=$usbip" "/O$release" "/FNear-$version-setup" (Join-Path $root 'packaging\Near.iss') *> (Join-Path $logRoot 'release-setup.log')
    if($LASTEXITCODE){throw 'Setup build failed. See evidence/release-setup.log.'}
    $signature="$setup.sig"
    [IO.File]::WriteAllText($signature,(New-UpdateSignature $setup $UpdateKey),[Text.Encoding]::ASCII)
    if(-not (Test-UpdateSignature $setup ([IO.File]::ReadAllText($signature)))) {
        Remove-Item -LiteralPath $signature
        throw "$UpdateKey does not match the update key built into Near: the setup would be refused as an update."
    }
    Copy-Item -LiteralPath 'RELEASE.md' -Destination (Join-Path $release "Near-$version-release.md")
    @('target\release\Near.exe','target\release\NearService.exe',$setup,$signature,$binaryZip) | ForEach-Object {
        $hash=Get-FileHash -LiteralPath $_ -Algorithm SHA256
        "$($hash.Hash.ToLowerInvariant())  $([IO.Path]::GetFileName($hash.Path))"
    } | Set-Content -LiteralPath (Join-Path $release 'SHA256SUMS.txt') -Encoding ascii
    "Release prepared: $setup, $signature, $binaryZip"
} finally {Pop-Location}
