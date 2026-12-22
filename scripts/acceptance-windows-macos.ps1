$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
Set-Location $RootDir

Write-Host "== FreeSync Windows/macOS acceptance preparation =="
$CargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
if ($null -ne $CargoCommand) {
    $CargoBin = $CargoCommand.Source
} else {
    $CargoBin = Join-Path $HOME ".cargo\bin\cargo.exe"
    if (-not (Test-Path $CargoBin)) {
        throw "cargo was not found in PATH or ~/.cargo/bin"
    }
}
$BuildId = if ($env:FREESYNC_BUILD_ID) { $env:FREESYNC_BUILD_ID } else { [DateTime]::UtcNow.ToString("yyyyMMdd-HHmmss") }
$EvidenceDir = if ($env:FREESYNC_EVIDENCE_DIR) { $env:FREESYNC_EVIDENCE_DIR } else { Join-Path $RootDir "dist\acceptance-$BuildId" }
New-Item -ItemType Directory -Force -Path $EvidenceDir | Out-Null

function Invoke-Logged {
    param(
        [string]$Name,
        [string[]]$Arguments
    )
    Write-Host "-- $Name --"
    # Windows PowerShell 5.1 wraps native stderr lines as ErrorRecords when merged
    # with 2>&1, which would abort under $ErrorActionPreference = "Stop" on cargo
    # progress output. Temporarily switch to Continue and rely on $LASTEXITCODE.
    $PreviousPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & $CargoBin @Arguments 2>&1 | Tee-Object -FilePath (Join-Path $EvidenceDir "$Name.log")
    } finally {
        $ErrorActionPreference = $PreviousPreference
    }
    if ($LASTEXITCODE -ne 0) {
        throw "$Name failed with exit code $LASTEXITCODE"
    }
}

Invoke-Logged "fmt" @("fmt", "--all", "--", "--check")
Invoke-Logged "check" @("check", "--workspace")
Invoke-Logged "test" @("test", "--workspace")
Invoke-Logged "clippy" @("clippy", "--workspace", "--all-targets", "--", "-D", "warnings")
Invoke-Logged "build" @("build", "--workspace", "--release")

@(
    "FreeSync Windows/macOS acceptance preparation",
    "build_id=$BuildId",
    "evidence_dir=$EvidenceDir",
    "status=automated checks passed"
) | Tee-Object -FilePath (Join-Path $EvidenceDir "summary.txt")

Write-Host ""
Write-Host "Build checks passed. Start the daemon with:"
Write-Host "  .\target\release\freesyncd.exe"
Write-Host "Then follow docs/windows-macos-acceptance.md for pairing and dual-device checks."
Write-Host "Evidence: $EvidenceDir"
