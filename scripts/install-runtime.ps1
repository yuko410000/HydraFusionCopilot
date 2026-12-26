# Install the unmodified official runtime next to the application.
# No administrator rights, global installs, PATH, or profile edits.
[CmdletBinding()]
param(
    [string]$Destination = (Join-Path $PSScriptRoot 'runtime'),
    [string]$Archive
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if (-not [Environment]::Is64BitOperatingSystem -or $env:OS -ne 'Windows_NT') {
    throw 'This build requires Windows x64.'
}
$version = '1.0.129'
$url = "https://registry.npmjs.org/@github/copilot-win32-x64/-/copilot-win32-x64-$version.tgz"
$archiveHash = '8FEF388F8A6C312D37D0325E722A23B79F580775DF1113F5EC5F727C11E872A620119A1A98A7FC69C31E2C55547B7F86DC3CE2C5DF9827B885A52F8BCDC2FDEB'
$exeHash = '6FBEE884AF6ADBCA811A089E1A450B00C6D20829DFE8D378E94157BDA6068ED9'
$target = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
$exe = Join-Path $target 'copilot.exe'
if (Test-Path -LiteralPath $target) {
    if ((Test-Path -LiteralPath $exe -PathType Leaf) -and (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -eq $exeHash) {
        Write-Host "Verified official Copilot runtime $version."
        return
    }
    throw "Refusing to overwrite existing folder $target. Choose an empty destination name."
}
$parent = Split-Path -Parent $target
New-Item -ItemType Directory -Path $parent -Force | Out-Null
$name = 'runtime-stage-' + [Guid]::NewGuid().ToString('N')
$stage = Join-Path $parent $name
New-Item -ItemType Directory -Path $stage | Out-Null
try {
    if ([string]::IsNullOrWhiteSpace($Archive)) {
        $Archive = Join-Path $stage 'runtime.tgz'
        Write-Host "Receiving the official @github/copilot-win32-x64@$version package from npm..."
        Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $Archive -TimeoutSec 240
    }
    $source = Resolve-Path -LiteralPath $Archive
    if ($source.Provider.Name -ne 'FileSystem') { throw 'Runtime archive must be a local file.' }
    $Archive = $source.ProviderPath
    if ((Get-FileHash -LiteralPath $Archive -Algorithm SHA512).Hash -ne $archiveHash) {
        throw 'Runtime archive hash mismatch.'
    }
    $payload = Join-Path $stage 'package'
    & tar.exe -xzf $Archive -C $stage
    if ($LASTEXITCODE -ne 0) { throw 'tar could not unpack the verified runtime.' }
    if ((Get-FileHash -LiteralPath (Join-Path $payload 'copilot.exe') -Algorithm SHA256).Hash -ne $exeHash) {
        throw 'Runtime executable hash mismatch.'
    }
    $verified = (Resolve-Path -LiteralPath $payload).ProviderPath
    $base = (Resolve-Path -LiteralPath $parent).ProviderPath
    if ($verified -ne (Join-Path (Join-Path $base $name) 'package') -or (Test-Path -LiteralPath $target)) {
        throw 'Unexpected staging paths. Nothing installed.'
    }
    Move-Item -LiteralPath $verified -Destination $target
    Write-Host "Installed and verified Copilot runtime $version into $target."
} finally {
    $verifiedStage = (Resolve-Path -LiteralPath $stage).ProviderPath
    if ($verifiedStage -eq (Join-Path (Resolve-Path -LiteralPath $parent).ProviderPath $name)) {
        Remove-Item -LiteralPath $verifiedStage -Recurse -Force
    }
}
