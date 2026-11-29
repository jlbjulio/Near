# Release.ps1's checks, dot-sourced by it and testable on their own.

# The update public key compiled into Near (P-256, uncompressed point). Near rejects a setup whose .sig does not verify
# with it, so a release signed with any other key could never be installed as an update.
$UpdatePublicKeyX='f89cd985fae36148e376c49e2b47a92a2e07dbc4b0d1629246155363bb38e70a'
$UpdatePublicKeyY='66b091066f539cd61d32291b7828378f1c575bb2422f8af06577989ef0ed62c2'

# packaging\native-files.sha256: "<sha256>  <path under the native folder>" lines; '#' starts a comment.
function Read-NativeManifest([string]$Path) {
    $entries=@(Get-Content -LiteralPath $Path | Where-Object { $_.Trim() -and -not $_.TrimStart().StartsWith('#') } | ForEach-Object {
        if($_ -notmatch '^([0-9a-f]{64})  (\S.*)$'){throw "Bad line in ${Path}: $_"}
        [pscustomobject]@{Hash=$matches[1]; File=$matches[2].Trim()}
    })
    if(-not $entries){throw "$Path lists no files."}
    $entries
}

# Throws listing every file that is missing or differs from its pinned hash.
function Assert-NativeFiles([string]$NativeDir, [object[]]$Manifest) {
    $problems=@(foreach($entry in $Manifest) {
        $path=Join-Path $NativeDir $entry.File
        if(-not (Test-Path -LiteralPath $path -PathType Leaf)) {"missing: $($entry.File)"; continue}
        $hash=(Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        if($hash -ne $entry.Hash){"differs: $($entry.File) is $hash, pinned $($entry.Hash)"}
    })
    if($problems){throw "Native files in $NativeDir do not match packaging\native-files.sha256:`n  $($problems -join "`n  ")"}
}

function Get-FileSha256Bytes([string]$Path) {
    $stream=[IO.File]::OpenRead($Path)
    try {[Security.Cryptography.SHA256]::Create().ComputeHash($stream)} finally {$stream.Dispose()}
}

# Base64 of the IEEE P1363 (r||s) ECDSA P-256 signature over SHA-256 of the file, from an unencrypted PKCS#8 PEM key.
function New-UpdateSignature([string]$File, [string]$KeyPath) {
    $pem=Get-Content -LiteralPath $KeyPath -Raw
    if($pem -notmatch '-----BEGIN PRIVATE KEY-----([A-Za-z0-9+/=\s]+)-----END PRIVATE KEY-----'){
        throw "$KeyPath is not an unencrypted PKCS#8 PEM private key."
    }
    $der=[Convert]::FromBase64String(($matches[1] -replace '\s',''))
    # CNG imports PKCS#8 on both Windows PowerShell 5.1 and PowerShell 7.
    $key=[Security.Cryptography.CngKey]::Import($der,[Security.Cryptography.CngKeyBlobFormat]::Pkcs8PrivateBlob)
    try {
        $ecdsa=[Security.Cryptography.ECDsaCng]::new($key)
        try {
            if($ecdsa.KeySize -ne 256){throw "$KeyPath is not a P-256 key."}
            $signature=$ecdsa.SignHash((Get-FileSha256Bytes $File))
        } finally {$ecdsa.Dispose()}
    } finally {$key.Dispose()}
    if($signature.Length -ne 64){throw "Unexpected signature length $($signature.Length)."}
    [Convert]::ToBase64String($signature)
}

function Test-UpdateSignature([string]$File, [string]$Signature, [string]$X=$UpdatePublicKeyX, [string]$Y=$UpdatePublicKeyY) {
    $hex={param($s) [byte[]]@(for($i=0; $i -lt $s.Length; $i+=2){[Convert]::ToByte($s.Substring($i,2),16)})}
    $point=[Security.Cryptography.ECPoint]::new()
    $point.X=& $hex $X
    $point.Y=& $hex $Y
    $parameters=[Security.Cryptography.ECParameters]::new()
    $parameters.Curve=[Security.Cryptography.ECCurve+NamedCurves]::nistP256
    $parameters.Q=$point
    try {$bytes=[Convert]::FromBase64String($Signature.Trim())} catch {return $false}
    if($bytes.Length -ne 64){return $false}
    $ecdsa=[Security.Cryptography.ECDsa]::Create($parameters)
    try {$ecdsa.VerifyHash((Get-FileSha256Bytes $File),$bytes)} finally {$ecdsa.Dispose()}
}
