[CmdletBinding()]
param([switch]$Offline,[string]$RuntimeArchive,[switch]$SourceOnly)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$upstream = Join-Path $root 'upstream'
New-Item -ItemType Directory -Force -Path $upstream | Out-Null

function Confirm-UpstreamSource([string]$Name,[string]$Origin,[string]$Tag,[string]$Commit) {
    $path = Join-Path $upstream $Name
    if (-not (Test-Path -LiteralPath $path)) {
        if ($Offline) { throw "$Name has not been checked out." }
        & git -c core.longpaths=true clone --depth=1 --single-branch --branch $Tag $Origin $path
        if ($LASTEXITCODE -ne 0) { throw "Cannot check out $Name." }
    }
    if (-not (Test-Path -LiteralPath (Join-Path $path '.git'))) { throw "Not a Git checkout: $Name." }
    $head = & git -C $path rev-parse HEAD
    if ($LASTEXITCODE -ne 0 -or $head -ne $Commit) { throw "Unexpected $Name revision. Existing files left unchanged." }
    $status = @(& git -C $path status --porcelain --untracked-files=all)
    if ($LASTEXITCODE -ne 0) { throw "Cannot verify $Name." }
    if ($Name -eq 'codex') {
        $patch = Join-Path $root 'patches\codex-copilot-stream.patch'
        $expected = @{
            'codex-rs/codex-api/src/endpoint/responses.rs' = 'c0d942603ccf05940725a2817a3e69e5afa6af67'
            'codex-rs/codex-api/src/endpoint/responses_websocket.rs' = 'e95d87e041af03fe8778b4986df4000f600f968f'
            'codex-rs/codex-client/src/sse.rs' = '8317e17c953e5c5ca02d57f6e500dd2b4bf5bc75'
        }
    } else {
        $patch = Join-Path $root 'patches\copilot-stream-handler.patch'
        $expected = @{ 'rust/src/lib.rs' = '8e071e7e1e3ed12dd614945c6085e192d5997745' }
    }
    if ($status.Count -eq 0) {
        if ((Get-Item -LiteralPath $upstream).LinkType -or (Get-Item -LiteralPath $path).LinkType) {
            throw "Refusing to patch a shared $Name checkout. Use a private checkout."
        }
        & git -C $path apply --check $patch
        if ($LASTEXITCODE -ne 0) { throw "$Name release does not match the patch." }
        & git -C $path apply $patch
        if ($LASTEXITCODE -ne 0) { throw "Could not patch $Name." }
        $status = @(& git -C $path status --porcelain --untracked-files=all)
        if ($LASTEXITCODE -ne 0) { throw "Cannot verify patched $Name checkout." }
    }
    if ($status.Count -ne $expected.Count) { throw "Unexpected $Name source changes. Nothing was overwritten." }
    foreach ($file in $expected.Keys) {
        $hash = & git -C $path hash-object --path=$file -- $file
        if ($LASTEXITCODE -ne 0 -or $status -cnotcontains " M $file" -or $hash -cne $expected[$file]) {
            throw "Unexpected changes to $file. Nothing was overwritten."
        }
    }
    Write-Host "Verified $Name $Tag at $head"
}
Confirm-UpstreamSource 'codex' 'https://github.com/openai/codex.git' 'rust-v0.180.0' 'cc8ab2ea5654c15673ca3095fee461c88429a0c3'
Confirm-UpstreamSource 'copilot-sdk' 'https://github.com/microsoft/copilot-sdk.git' 'v2.0.16' '14faabdd6c979854d1302eb4468a48efbfb810c4'
if (-not $SourceOnly) {
    $runtime = Join-Path $root '.tools\copilot'
    if ($Offline -and [string]::IsNullOrWhiteSpace($RuntimeArchive) -and -not (Test-Path -LiteralPath $runtime)) {
        throw 'Offline setup requires -RuntimeArchive or the verified runtime.'
    }
    & (Join-Path $PSScriptRoot 'install-runtime.ps1') -Destination $runtime -Archive $RuntimeArchive
}
Write-Host 'Ready. From the repository root run cargo build --locked --release.'
