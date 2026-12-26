# Run the release scripts against a tiny local crate, never the real dist directory.
[CmdletBinding()]
param([string]$RuntimeArchive)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$base = [IO.Path]::GetTempPath()
$name = 'hydra-scripts-' + [Guid]::NewGuid().ToString('N')
$work = Join-Path $base $name
$oldTarget = $env:CARGO_BUILD_TARGET
$oldDir = $env:CARGO_TARGET_DIR
if ($RuntimeArchive) { $RuntimeArchive = (Resolve-Path -LiteralPath $RuntimeArchive).ProviderPath }

function Invoke-WebRequest { throw 'Unexpected download in offline mode.' }
function git {
    if ($args[0] -ne '-C' -or $args[2] -notin 'rev-parse','status','hash-object') {
        throw 'Only read-only source checks are allowed.'
    }
    $source = Join-Path $repo ('upstream\' + (Split-Path -Leaf $args[1]))
    $command = $args[2..($args.Count - 1)]
    & git.exe --no-optional-locks -C $source @command
}
function node { [IO.File]::WriteAllText($args[2], 'fixture') }

New-Item -ItemType Directory -Path $work | Out-Null
Push-Location -LiteralPath $work
try {
    foreach ($dir in 'upstream\codex\.git','upstream\copilot-sdk\.git','scripts','src','target\release') {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
    foreach ($file in 'bootstrap.ps1','install-runtime.ps1','package.ps1') {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot $file) -Destination 'scripts'
    }
    foreach ($file in 'docs','README.md','CHANGELOG.md','LICENSE','THIRD_PARTY_NOTICES.md') {
        Copy-Item -LiteralPath (Join-Path $repo $file) -Destination $work -Recurse
    }
    $env:CARGO_BUILD_TARGET = ((& rustc -vV | Select-String '^host: ').Line -replace '^host: ', '').Trim()
    $env:CARGO_TARGET_DIR = Join-Path $work 'target'
    $version = (Select-String -LiteralPath (Join-Path $repo 'Cargo.toml') -Pattern '^version = "(.+)"$').Matches[0].Groups[1].Value
    Set-Content -LiteralPath Cargo.toml -Encoding ASCII -Value "[package]`nname = `"HydraFusionCopilot`"`nversion = `"$version`"`nedition = `"2024`""
    Set-Content -LiteralPath src\main.rs -Encoding ASCII -Value "fn main() { println!(`"HydraFusionCopilot $version`"); }"
    & cargo generate-lockfile --offline
    if ($LASTEXITCODE -ne 0) { throw 'Cannot create local lockfile.' }
    & rustc src\main.rs -o target\release\HydraFusionCopilot.exe
    if ($LASTEXITCODE -ne 0) { throw 'Cannot create stale release.' }
    $errors = @()
    $processDir = [Environment]::CurrentDirectory
    Push-Location -LiteralPath (Join-Path $work 'scripts')
    try {
        [Environment]::CurrentDirectory = $work
        foreach ($dest in @('.\relative runtime', (Join-Path $work 'absolute runtime'), '')) {
            $expected = if ($dest) { $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($dest) } else { Join-Path $PWD 'runtime' }
            New-Item -ItemType Directory -Path $expected | Out-Null
            $options = @{Archive=(Join-Path $work 'README.md')}
            if ($dest) { $options.Destination = $dest }
            try {
                & .\install-runtime.ps1 @options
                $errors += "Unexpected overwrite of $expected"
            } catch {
                if ($_.Exception.Message -ne "Refusing to overwrite existing folder $expected. Choose an empty destination name.") {
                    $errors += "Expected destination $expected, got $($_.Exception.Message)"
                }
            }
        }
    } finally {
        [Environment]::CurrentDirectory = $processDir
        Pop-Location
    }
    if ($RuntimeArchive) {
        $local = Join-Path $work 'offline archive.tgz'
        Copy-Item -LiteralPath $RuntimeArchive -Destination $local
        $drive = 'Hydra' + [Guid]::NewGuid().ToString('N')
        New-PSDrive -Name $drive -Root $work -PSProvider FileSystem -Scope Script | Out-Null
        try {
            $index = 0
            foreach ($source in @($local, '.\offline archive.tgz', "${drive}:\offline archive.tgz")) {
                $dest = Join-Path $work "runtime test $index"
                & .\scripts\install-runtime.ps1 -Destination $dest -Archive $source
                if (-not (Test-Path -LiteralPath (Join-Path $dest 'copilot.exe') -PathType Leaf)) {
                    throw "Missing isolated runtime for $source"
                }
                $index++
            }
            $dest = Join-Path $work 'bad archive target'
            try {
                & .\scripts\install-runtime.ps1 -Destination $dest -Archive "${drive}:\README.md"
                throw 'Accepted an invalid archive.'
            } catch {
                if ($_.Exception.Message -ne 'Runtime archive hash mismatch.') { throw }
            }
            if ((Test-Path -LiteralPath $dest) -or (Get-ChildItem -LiteralPath $work -Filter 'runtime-stage-*')) {
                throw 'Installer left an unexpected directory.'
            }
        } finally {
            Remove-PSDrive -Name $drive -Scope Script
        }
    }
    try {
        & .\scripts\bootstrap.ps1 -Offline -RuntimeArchive '   '
        $errors += 'Accepted an empty archive.'
    } catch {
        if ($_.Exception.Message -notlike 'Offline setup requires*') { $errors += $_.Exception.Message }
    }
    & .\scripts\package.ps1
    $zip = (Get-ChildItem -LiteralPath dist -Filter '*.zip').FullName
    [IO.Compression.ZipFile]::ExtractToDirectory($zip, (Join-Path $work 'unpacked'))
    $release = "target\$env:CARGO_BUILD_TARGET\release\HydraFusionCopilot.exe"
    if ((Get-FileHash -LiteralPath $release).Hash -ne (Get-FileHash -LiteralPath 'unpacked\HydraFusionCopilot.exe').Hash) {
        $errors += 'ZIP does not contain the freshly built executable.'
    }
    if ($errors.Count) { throw ($errors -join ' ') }
} finally {
    $env:CARGO_BUILD_TARGET = $oldTarget
    $env:CARGO_TARGET_DIR = $oldDir
    Pop-Location
    # Windows can briefly keep the just-built executable in use.
    for ($attempt = 1; ; $attempt++) {
        $verified = (Resolve-Path -LiteralPath $work).ProviderPath
        if ($verified -ne (Join-Path $base $name) -or (Get-Item -LiteralPath $verified).LinkType) {
            throw 'Refusing to remove an unexpected offline test directory.'
        }
        try {
            Remove-Item -LiteralPath $verified -Recurse -Force -ErrorAction Stop
            break
        } catch [System.IO.IOException], [System.UnauthorizedAccessException] {
            if ($attempt -ge 5) { throw }
            Start-Sleep -Milliseconds (100 * $attempt)
        }
    }
}
Write-Host 'Offline archive guard, runtime destinations and target-specific release verified.'
