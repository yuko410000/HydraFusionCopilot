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
        # The only upstream edits expose the Responses stream before projection
        # into Codex agent events and propagate cancellation to the SSE reader.
        $patch = Join-Path $root 'patches\codex-copilot-stream.patch'
        if ($status.Count -eq 0) {
            & git -C $path apply --check $patch
            if ($LASTEXITCODE -ne 0) { throw 'Codex release does not match the stream patch.' }
            & git -C $path apply $patch
            if ($LASTEXITCODE -ne 0) { throw 'Could not apply the stream patch.' }
            $status = @(& git -C $path status --porcelain --untracked-files=all)
            if ($LASTEXITCODE -ne 0) { throw 'Cannot verify patched Codex checkout.' }
        }
        $expected = @{
            'codex-rs/codex-api/src/endpoint/responses.rs' = 'c0d942603ccf05940725a2817a3e69e5afa6af67'
            'codex-rs/codex-api/src/endpoint/responses_websocket.rs' = '595f7cd0b91877f76b7a156108827ddcdf85dfb0'
            'codex-rs/codex-client/src/sse.rs' = '8317e17c953e5c5ca02d57f6e500dd2b4bf5bc75'
        }
        if ($status.Count -ne $expected.Count) { throw 'Unexpected Codex source changes. Nothing was overwritten.' }
        foreach ($file in $expected.Keys) {
            $hash = & git -C $path hash-object --path=$file -- $file
            if ($LASTEXITCODE -ne 0 -or $status -cnotcontains " M $file" -or $hash -cne $expected[$file]) {
                throw "Unexpected changes to $file. Nothing was overwritten."
            }
        }
    } elseif ($status.Count -ne 0) { throw "$Name must be a clean checkout. No local changes were overwritten." }
    Write-Host "Verified $Name $Tag at $head"
}
Confirm-UpstreamSource 'codex' 'https://github.com/openai/codex.git' 'rust-v0.180.0' 'cc8ab2ea5654c15673ca3095fee461c88429a0c3'
Confirm-UpstreamSource 'copilot-sdk' 'https://github.com/microsoft/copilot-sdk.git' 'v2.0.16' '14faabdd6c979854d1302eb4468a48efbfb810c4'
if (-not $SourceOnly) {
    $runtime = Join-Path $root '.tools\copilot'
    if ($Offline -and -not $RuntimeArchive -and -not (Test-Path -LiteralPath $runtime)) {
        throw 'Offline setup requires -RuntimeArchive or the verified runtime.'
    }
    & (Join-Path $PSScriptRoot 'install-runtime.ps1') -Destination $runtime -Archive $RuntimeArchive
}
Write-Host 'Ready. From the repository root run cargo build --locked --release.'
