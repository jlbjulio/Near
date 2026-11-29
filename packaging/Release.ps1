# Builds Near and packs release\Near-<version>-windows-x64.zip with SHA256SUMS.txt. Publishes nothing.
# -NativeDir: the folder holding the native DLLs and models\ (target\release has the current copies).
param(
    [Parameter(Mandatory)][string]$NativeDir,
    [switch]$SkipBuild
)
$ErrorActionPreference='Stop'
$root=[IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$NativeDir=[IO.Path]::GetFullPath($NativeDir)
# Loaded from Near.exe's folder at run time (the DeepFilterNet 3 model too, as voice/src/deep_filter.rs expects).
$nativeFiles=@('onnxruntime.dll','deepfilter.dll','DeepFilterNet3_onnx.tar.gz','rnnoise.dll','webrtc_apm.dll','near_native.dll','avcodec-61.dll','avutil-59.dll','swresample-5.dll')
$missing=@($nativeFiles | Where-Object { -not (Test-Path -LiteralPath (Join-Path $NativeDir $_) -PathType Leaf) })
$models=@(Get-ChildItem -LiteralPath (Join-Path $NativeDir 'models') -Filter '*.onnx' -File -ErrorAction SilentlyContinue)
if(-not $models){$missing+='models\*.onnx'}
if($missing){throw "Missing in ${NativeDir}: $($missing -join ', ')"}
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
        # The web UI goes into Near.exe at build time (app/build.rs embeds app/web).
        Push-Location -LiteralPath (Join-Path $root 'ui')
        try {
            if(-not (Test-Path -LiteralPath 'node_modules')) {
                & npm ci *> (Join-Path $logRoot 'release-npm-ci.log')
                if($LASTEXITCODE){throw 'npm ci failed. See evidence/release-npm-ci.log.'}
            }
            & npm run build *> (Join-Path $logRoot 'release-ui.log')
            if($LASTEXITCODE){throw 'UI build failed. See evidence/release-ui.log.'}
        } finally {Pop-Location}
        # near-voice's tests run the real models and DLLs, which are not next to the test binaries here.
        & cargo test --locked --quiet --workspace --exclude near-voice *> (Join-Path $logRoot 'release-tests.log')
        if($LASTEXITCODE){throw 'Tests failed. See evidence/release-tests.log.'}
        & cargo build --locked --release --quiet --workspace *> (Join-Path $logRoot 'release-build.log')
        if($LASTEXITCODE){throw 'Build failed. See evidence/release-build.log.'}
    }
    $version=(Select-String -LiteralPath (Join-Path $root 'app\Cargo.toml') -Pattern '^version = "([^"]+)"$').Matches[0].Groups[1].Value
    $release=Join-Path $root 'release'
    $bundle=Join-Path $root "packaging\work\Near-$version-windows-x64"
    $binaryZip=Join-Path $release "Near-$version-windows-x64.zip"
    if(Test-Path -LiteralPath $binaryZip){throw 'Release output already exists. Archive it before rebuilding.'}
    if(Test-Path -LiteralPath $bundle){Remove-Item -LiteralPath $bundle -Recurse -Force}
    New-Item -ItemType Directory -Path $release,$bundle -Force | Out-Null
    Copy-Item -LiteralPath 'target\release\Near.exe','target\release\NearService.exe' -Destination $bundle
    Copy-Item -LiteralPath ($nativeFiles | ForEach-Object { Join-Path $NativeDir $_ }) -Destination $bundle
    New-Item -ItemType Directory -Path (Join-Path $bundle 'models') | Out-Null
    Copy-Item -LiteralPath $models.FullName -Destination (Join-Path $bundle 'models')
    # Shipped beside the binaries for the GPL; the app's Legal page opens its own embedded copies.
    Copy-Item -LiteralPath 'LICENSE' -Destination (Join-Path $bundle 'LICENSE.txt')
    Copy-Item -LiteralPath 'THIRD-PARTY-NOTICES.md' -Destination (Join-Path $bundle 'THIRD-PARTY-NOTICES.txt')
    Copy-Item -LiteralPath 'licenses' -Destination $bundle -Recurse
    Compress-Archive -LiteralPath (Get-ChildItem -LiteralPath $bundle).FullName -DestinationPath $binaryZip -CompressionLevel Optimal
    Copy-Item -LiteralPath 'RELEASE.md' -Destination (Join-Path $release "Near-$version-release.md")
    @('target\release\Near.exe','target\release\NearService.exe',$binaryZip) | ForEach-Object {
        $hash=Get-FileHash -LiteralPath $_ -Algorithm SHA256
        "$($hash.Hash.ToLowerInvariant())  $([IO.Path]::GetFileName($hash.Path))"
    } | Set-Content -LiteralPath (Join-Path $release 'SHA256SUMS.txt') -Encoding ascii
    "Release prepared: $binaryZip"
} finally {Pop-Location}
