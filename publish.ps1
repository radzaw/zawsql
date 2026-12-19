# Builds single-file executables of ZawSQL into dist/<rid>/. The compiler runs in a Docker container (docker/Dockerfile),
# so nothing but Docker is needed.
# Usage: ./publish.ps1 [-Runtimes win-x64,linux-x64,osx-arm64] [-Version 1.2.0]
param(
    [string[]]$Runtimes = @('win-x64', 'linux-x64', 'linux-arm64', 'osx-x64', 'osx-arm64'),
    [string]$Version = $env:VERSION
)
$ErrorActionPreference = 'Stop'
docker build -t zawsql-build (Join-Path $PSScriptRoot 'docker')
if ($LASTEXITCODE -ne 0) { throw 'Building the toolchain image failed' }
docker run --rm -v "${PSScriptRoot}:/src" -w /src `
    -v zawsql-build-cargo:/usr/local/cargo/registry -v zawsql-build-target:/target -v zawsql-build-xwin:/root/.cache `
    -e CARGO_TARGET_DIR=/target -e NATIVE=1 -e "VERSION=$Version" zawsql-build bash ./publish.sh @Runtimes
if ($LASTEXITCODE -ne 0) { throw 'Publishing failed' }
