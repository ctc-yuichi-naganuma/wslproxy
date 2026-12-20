#requires -Version 7
# 小さな模擬配布物で、実際に圧縮してから検査する。
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
$payload = Join-Path $root 'wslproxy-1.0.0'
$zip = Join-Path $root 'test.zip'
$exe = Join-Path $payload 'wslproxy.exe'

function Test-Archive([string]$ExpectedError) {
    Compress-Archive -LiteralPath $payload -DestinationPath $zip -Force
    try {
        & "$PSScriptRoot/check-release-archive.ps1" -Path $zip -Version '1.0.0'
    } catch {
        if (-not $ExpectedError -or $_.Exception.Message -cne $ExpectedError) { throw }
        return
    }
    if ($ExpectedError) { throw "Archive passed unexpectedly ($ExpectedError)" }
}

try {
    [void][IO.Directory]::CreateDirectory($payload)
    foreach ($name in 'README.txt', 'config.example.toml', 'LICENSE-MIT', 'LICENSE-APACHE', 'THIRD-PARTY-LICENSES.txt') {
        [IO.File]::WriteAllText((Join-Path $payload $name), 'test')
    }
    [IO.File]::WriteAllText($exe, 'MZ /cargo/registry/src/example.rs')
    Test-Archive
    [IO.File]::WriteAllText($exe, 'MZ C:\Users\example\.cargo\registry\src\example.rs')
    Test-Archive 'Build path found in wslproxy.exe'
    [IO.File]::WriteAllBytes($exe, ([byte[]]@(0) + [Text.Encoding]::Unicode.GetBytes('D:\Users\example\src')))
    Test-Archive 'Build path found in wslproxy.exe'
    [IO.File]::WriteAllText($exe, 'MZ')
    $readme = Join-Path $payload 'README.txt'
    [IO.File]::WriteAllText($readme, '/home/example/src')
    Test-Archive 'Build path found in README.txt'
    [IO.File]::WriteAllText($readme, 'test')
    [IO.File]::WriteAllText((Join-Path $payload 'events.jsonl'), 'test')
    Test-Archive 'Unexpected, duplicate or empty release file'
    Remove-Item -LiteralPath (Join-Path $payload 'events.jsonl')
    Remove-Item -LiteralPath $readme
    Test-Archive 'Missing release file'
    Write-Host 'Release archive tests passed'
} finally {
    if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Recurse -Force }
}
