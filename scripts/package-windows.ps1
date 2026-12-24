$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
Set-Location $RootDir

$CargoBin = Get-Command cargo -ErrorAction SilentlyContinue
if ($null -eq $CargoBin) {
    $CargoBin = Join-Path $HOME ".cargo\bin\cargo.exe"
    if (-not (Test-Path $CargoBin)) {
        throw "cargo was not found in PATH or ~/.cargo/bin"
    }
    $CargoBin = $CargoBin
} else {
    $CargoBin = $CargoBin.Source
}

$BuildId = if ($env:FREESYNC_BUILD_ID) { $env:FREESYNC_BUILD_ID } else { [DateTime]::UtcNow.ToString("yyyyMMdd") }
$OutDir = Join-Path $RootDir "dist\windows-x86_64-$BuildId"
$TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $RootDir "target" }
$ReleaseDir = Join-Path $TargetDir "release"

& $CargoBin build --locked --release --workspace
if ($LASTEXITCODE -ne 0) { throw "Release build failed" }

if (Test-Path $OutDir) {
    Remove-Item -Recurse -Force $OutDir
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

Copy-Item (Join-Path $ReleaseDir "freesync-ui.exe") (Join-Path $OutDir "freesync-ui.exe")
Copy-Item (Join-Path $ReleaseDir "freesyncd.exe") (Join-Path $OutDir "freesyncd.exe")
Copy-Item "assets\freesync-icon-concept.png" (Join-Path $OutDir "FreeSync.png")
Copy-Item "README.md", "LICENSE", "scripts\Start-FreeSync.cmd" $OutDir
$DocsDir = Join-Path $OutDir "docs"
New-Item -ItemType Directory -Force -Path $DocsDir | Out-Null
Copy-Item "docs\*.md" $DocsDir

$Archive = Join-Path $RootDir "dist\freesync-$BuildId-windows-x86_64.zip"
if (Test-Path $Archive) {
    Remove-Item -Force $Archive
}
# Use the Windows built-in tar implementation first. It preserves the package
# root directory and avoids a transient Defender scan race seen with
# Compress-Archive immediately after linking the release executables.
$Tar = Get-Command tar.exe -ErrorAction SilentlyContinue
if ($null -ne $Tar) {
    $DistDir = Split-Path -Parent $OutDir
    $OutName = Split-Path -Leaf $OutDir
    & $Tar.Source -a -c -f $Archive -C $DistDir $OutName
    if ($LASTEXITCODE -ne 0) {
        throw "tar.exe failed with exit code $LASTEXITCODE"
    }
} else {
    Compress-Archive -Path $OutDir -DestinationPath $Archive -ErrorAction Stop
}

Write-Host "Windows package: $OutDir"
Write-Host "zip: $Archive"
