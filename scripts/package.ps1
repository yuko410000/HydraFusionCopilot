# Windows x64 release from a clean pair of upstream checkouts.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Split-Path -Parent $PSScriptRoot)).ProviderPath
$dist = Join-Path $root 'dist'
$stageName = 'stage-' + [Guid]::NewGuid().ToString('N')
$stage = Join-Path $dist $stageName
$oldFlags = $env:CARGO_ENCODED_RUSTFLAGS
$oldTarget = $env:CARGO_TARGET_DIR
Push-Location -LiteralPath $root
try {
    & (Join-Path $PSScriptRoot 'bootstrap.ps1') -SourceOnly -Offline
    $target = ((& rustc -vV | Select-String '^host: ').Line -replace '^host: ', '').Trim()
    if ($target -notmatch '^x86_64-pc-windows-(gnu|msvc)$') {throw 'Windows x64 Rust toolchain required.'}
    $env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$root=."
    $env:CARGO_TARGET_DIR = Join-Path $root 'target'
    & cargo rustc --release --locked --offline --target $target --bin HydraFusionCopilot -- -Cstrip=symbols
    if ($LASTEXITCODE -ne 0) {throw 'Release build failed.'}
    $binary = Join-Path $env:CARGO_TARGET_DIR "$target\release\HydraFusionCopilot.exe"
    $version = (& $binary --version) -replace '^HydraFusionCopilot ', ''
    if ($LASTEXITCODE -ne 0 -or $version -notmatch '^\d+\.\d+\.\d+$') {throw 'Could not identify release version.'}
    $fileName = "HydraFusionCopilot-V$version-windows-x64.zip"
    $archive = Join-Path $dist $fileName
    $content = Join-Path $stage 'content'
    New-Item -ItemType Directory -Path (Join-Path $content 'docs') -Force | Out-Null
    $files = @('README.md','CHANGELOG.md','LICENSE','THIRD_PARTY_NOTICES.md',
        'docs\COMPATIBILITY.md','docs\UPSTREAM.md','docs\FUSION-PROBE.md','docs\HydraFusionCopilot.md',"docs\RELEASE-V$version.md")
    foreach ($relative in $files) {
        Copy-Item -LiteralPath (Join-Path $root $relative) -Destination (Join-Path $content $relative)
    }
    $releaseExe = Join-Path $content 'HydraFusionCopilot.exe'
    Copy-Item -LiteralPath $binary -Destination $releaseExe
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'install-runtime.ps1') -Destination $content
    $metadata = Join-Path $stage 'metadata.json'
    $cargoMetadata = & cargo metadata --locked --offline --format-version 1 --filter-platform $target
    if ($LASTEXITCODE -ne 0) {throw 'Cannot assemble the dependency inventory.'}
    [IO.File]::WriteAllText($metadata, ($cargoMetadata -join [Environment]::NewLine), [Text.UTF8Encoding]::new($false))
    & node (Join-Path $PSScriptRoot 'notices.mjs') $target (Join-Path $content 'THIRD_PARTY_LICENSES.txt') $metadata
    if ($LASTEXITCODE -ne 0) {throw 'Cannot assemble third-party notices.'}
    $raw = [IO.File]::ReadAllBytes($releaseExe)
    foreach ($path in @($root,$env:USERPROFILE,$env:CARGO_HOME)) {
        if ($path -and $path.Length -gt 4 -and [IO.Path]::IsPathRooted($path)) {
            foreach ($encoding in @([Text.Encoding]::UTF8,[Text.Encoding]::Unicode)) {
                if ($encoding.GetString($raw).IndexOf($path,[StringComparison]::OrdinalIgnoreCase) -ge 0) {
                    throw 'The binary contains a local source path. Configure --remap-path-prefix before distribution.'
                }
            }
        }
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = Join-Path $stage $fileName
    [IO.Compression.ZipFile]::CreateFromDirectory($content,$zip,[IO.Compression.CompressionLevel]::Optimal,$false)
    $sha = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    Copy-Item -LiteralPath $zip -Destination $archive -Force
    [IO.File]::WriteAllText((Join-Path $dist 'SHA256SUMS.txt'),"$sha  $fileName" + [Environment]::NewLine,[Text.Encoding]::ASCII)
    Write-Host "$sha  $fileName"
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $oldFlags
    $env:CARGO_TARGET_DIR = $oldTarget
    Pop-Location
    if (Test-Path -LiteralPath $stage) {
        $verified = (Resolve-Path -LiteralPath $stage).ProviderPath
        if ($verified -eq (Join-Path $dist $stageName) -and $dist -eq (Join-Path $root 'dist')) {
            Remove-Item -LiteralPath $verified -Recurse -Force
        }
    }
}
