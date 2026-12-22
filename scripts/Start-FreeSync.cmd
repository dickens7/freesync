@echo off
setlocal
cd /d "%~dp0"
tasklist /FI "IMAGENAME eq freesyncd.exe" /NH | findstr /I /L "freesyncd.exe" >nul
if errorlevel 1 (
  start "FreeSync" /min "%~dp0freesyncd.exe"
  powershell.exe -NoProfile -Command "Start-Sleep -Milliseconds 800"
)
start "" "%~dp0freesync-ui.exe"
