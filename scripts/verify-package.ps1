[CmdletBinding()]
param([Parameter(Mandatory=$true)][string]$RuntimeArchive)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Split-Path -Parent $PSScriptRoot)).ProviderPath
$dist = Join-Path $root 'dist'
$tgz = (Resolve-Path -LiteralPath $RuntimeArchive).ProviderPath
$line = (Get-Content -Raw -LiteralPath (Join-Path $dist 'SHA256SUMS.txt')).Trim()
if ($line -notmatch '^([a-f0-9]{64})  (HydraFusionCopilot-V([0-9]+\.[0-9]+\.[0-9]+)-windows-x64\.zip)$') {
    throw 'Invalid checksum file.'
}
$expected = $Matches[1]
$zip = Join-Path $dist $Matches[2]
$version = $Matches[3]
if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $expected) {throw 'ZIP checksum mismatch.'}
Add-Type -AssemblyName System.IO.Compression.FileSystem
$entries = @('LICENSE','README.md','CHANGELOG.md','THIRD_PARTY_NOTICES.md','THIRD_PARTY_LICENSES.txt',
    'HydraFusionCopilot.exe','install-runtime.ps1','docs/COMPATIBILITY.md','docs/UPSTREAM.md','docs/FUSION-PROBE.md','docs/HydraFusionCopilot.md',"docs/RELEASE-V$version.md")
$file = [IO.Compression.ZipFile]::OpenRead($zip)
try {
    $actual = @($file.Entries | ForEach-Object {$_.FullName.Replace('\','/')})
    if (($entries.Count -ne $actual.Count) -or (Compare-Object $entries $actual -CaseSensitive)) {
        throw 'Unexpected ZIP contents.'
    }
} finally {$file.Dispose()}

$base = Join-Path $root '.test-home'
$name = 'package-test-' + [Guid]::NewGuid().ToString('N')
$stage = Join-Path $base $name
$app = Join-Path $stage 'Clean Install'
$changes = @{
    USERPROFILE = 'user'; LOCALAPPDATA = 'user\AppData\Local'; APPDATA = 'user\AppData\Roaming'
    C3_HOME = 'state'; HOME = 'user'; COPILOT_HOME = 'user\.copilot'; TEMP = 'tmp'; TMP = 'tmp'
}
$old = @{}
New-Item -ItemType Directory -Path $stage | Out-Null
Push-Location -LiteralPath $stage
try {
    foreach ($key in $changes.Keys) {
        $old[$key]=[Environment]::GetEnvironmentVariable($key)
        $path=Join-Path $stage $changes[$key]
        New-Item -ItemType Directory -Path $path -Force | Out-Null
        [Environment]::SetEnvironmentVariable($key,$path)
    }
    $old['HYDRA_FUSION_COPILOT_NATIVE']=$env:HYDRA_FUSION_COPILOT_NATIVE
    $old['COPILOT_CLI_AUTO_UPDATE']=$env:COPILOT_CLI_AUTO_UPDATE
    $env:COPILOT_CLI_AUTO_UPDATE='false'
    [IO.Compression.ZipFile]::ExtractToDirectory($zip,$app)
    $exe=Join-Path $app 'HydraFusionCopilot.exe'
    $install=Join-Path $app 'install-runtime.ps1'
    $env:HYDRA_FUSION_COPILOT_NATIVE=Join-Path $app 'runtime\copilot.exe'
    foreach ($option in @('--help','--version','status')) {
        $result=& $exe $option
        if ($LASTEXITCODE -ne 0 -or !$result) {throw "Smoke test failed: $option"}
        if ($option -eq '--version' -and $result -cne "HydraFusionCopilot $version") {throw 'Release version mismatch.'}
    }
    if (Test-Path -LiteralPath (Join-Path $stage 'state\accounts\account-default.bin')) {
        throw 'Unexpected pre-existing registration.'
    }
    $dummy=Join-Path $stage 'invalid.tgz'
    [IO.File]::WriteAllText($dummy,'invalid test package')
    $rejected=$false
    try { & $install -Archive $dummy } catch { $rejected=$_.Exception.Message -like '*hash mismatch*' }
    if (!$rejected -or (Test-Path -LiteralPath $env:HYDRA_FUSION_COPILOT_NATIVE)) {throw 'Installer accepted a bad package.'}
    & $install -Archive $tgz
    & $install -Archive $tgz
    & $exe doctor
    if ($LASTEXITCODE -ne 0) {throw 'Runtime handshake failed.'}
    & $exe --provider copilot --version
    if ($LASTEXITCODE -ne 0) {throw 'Native passthrough failed.'}
    & $exe upstream versions
    if ($LASTEXITCODE -ne 0) {throw 'Upstream manifest failed.'}
    Write-Host 'Verified checksums, file allowlist, empty profile, runtime installer, SDK protocol, CLI and native passthrough.'
} finally {
    Pop-Location
    foreach ($key in $old.Keys) {[Environment]::SetEnvironmentVariable($key,$old[$key])}
    $verified=(Resolve-Path -LiteralPath $stage).ProviderPath
    if ($verified -eq (Join-Path $base $name) -and $base -eq (Join-Path $root '.test-home')) {
        Remove-Item -LiteralPath $verified -Recurse -Force
    }
}
