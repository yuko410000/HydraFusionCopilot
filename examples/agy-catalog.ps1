#Requires -Version 7.2
# Metadata only. The Google CLI owns sign-in and its keyring. Never pass an
# account name, display label, credential, or model request through this pipe.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root '.tools\agy\1.6.4\agy.exe'
$expected = '23a63ac81eac53b55b62f41638b684a38c80a961a875999e71a14279e6e338582264a270c1fa09871006522839c3af8dd1e22a980f14e6e6728c90fced14bb2c'
if (!(Test-Path -LiteralPath $exe -PathType Leaf) -or
    (Get-FileHash -Algorithm SHA512 -LiteralPath $exe).Hash -ne $expected) {
    throw 'Expected the verified Windows x64 agy 1.6.4 binary. See docs/FUSION-PROBE.md.'
}

$profileRoot = Join-Path $root '.local\agy-user'
$start = [Diagnostics.ProcessStartInfo]::new($exe)
$start.WorkingDirectory = Join-Path $root '.local\agy-sample'
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.RedirectStandardOutput = $true
$start.RedirectStandardError = $true
$start.RedirectStandardInput = $true
$start.Environment['HOME'] = $profileRoot
$start.Environment['USERPROFILE'] = $profileRoot
$start.Environment['APPDATA'] = Join-Path $profileRoot 'AppData\Roaming'
$start.Environment['LOCALAPPDATA'] = Join-Path $profileRoot 'AppData\Local'
$start.Environment['TEMP'] = Join-Path $profileRoot 'AppData\Local\Temp'
$start.Environment['TMP'] = $start.Environment['TEMP']
$start.Environment['NO_COLOR'] = '1'
foreach ($name in @($start.Environment.Keys)) {
    if ($name -match '^(GOOGLE_|GEMINI_|ANTIGRAVITY_|AGY_|OPENAI_|ANTHROPIC_|GITHUB_TOKEN$|GH_TOKEN$)') {
        $null = $start.Environment.Remove($name)
    }
}
foreach ($path in @($start.WorkingDirectory, $start.Environment['APPDATA'], $start.Environment['TEMP'])) {
    $null = [IO.Directory]::CreateDirectory($path)
}

function Read-AntigravityMetadata([string[]]$Arguments) {
    $start.ArgumentList.Clear()
    foreach ($arg in $Arguments) { $start.ArgumentList.Add($arg) }
    $child = [Diagnostics.Process]::Start($start)
    try {
        $child.StandardInput.Close()
        $stdout = $child.StandardOutput.ReadToEndAsync()
        $errors = $child.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null)
        if (!$child.WaitForExit(45000)) {
            $child.Kill()
            throw 'Google CLI metadata query timed out.'
        }
        $errors.GetAwaiter().GetResult() | Out-Null
        if ($child.ExitCode -ne 0) { throw 'Google CLI metadata unavailable. Check agy login.' }
        if ($Arguments[0] -eq 'models') { return $stdout.GetAwaiter().GetResult() }
    } finally {
        $child.Dispose()
    }
}

Read-AntigravityMetadata @('login', '--status')
$catalog = Read-AntigravityMetadata @('models')
$ids = foreach ($line in ($catalog -split '\r?\n')) {
    if ($line -cmatch '^\s*(gemini-[a-z0-9._-]{1,65})(?:\s|$)') { $Matches[1] }
}
if (!$ids) { throw 'No Gemini model names in the signed-in agy catalog.' }
$ids | Sort-Object -Unique
