@echo off
setlocal
cd /d "%~dp0"
rem The UI verifies IPC and starts its sibling daemon when needed.
start "" "%~dp0freesync-ui.exe"
