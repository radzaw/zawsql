@echo off
rem Builds ZawSQL in a Docker container (no Rust needed) and runs it. Extra arguments are passed to the app, e.g.:
rem   run.bat --no-browser --port 5480
setlocal
cd /d "%~dp0"

powershell -NoProfile -ExecutionPolicy Bypass -File publish.ps1 -Runtimes win-x64
if errorlevel 1 (
    echo.
    echo Build failed. Is Docker running?
    pause
    exit /b 1
)
dist\win-x64\ZawSQL.exe %*
