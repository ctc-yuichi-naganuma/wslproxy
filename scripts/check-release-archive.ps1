#requires -Version 5.1
# 配布前に圧縮済みの内容を検査する。検出した文字列はログに出さない。
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Path,
    [Parameter(Mandatory)][string]$Version
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
Add-Type -AssemblyName System.IO.Compression.FileSystem

$expected = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($name in 'wslproxy.exe', 'README.txt', 'config.example.toml', 'LICENSE-MIT', 'LICENSE-APACHE', 'THIRD-PARTY-LICENSES.txt') {
    [void]$expected.Add("wslproxy-$Version/$name")
}

function Assert-NoBuildPath([string]$Text, [string]$Name) {
    # TOML の設定例 C:\\Users\\<user>\\.wslconfig は許容する。
    $normalized = $Text.Replace('\', '/').Replace('//', '/')
    if ($normalized -match '(?:[a-z]:/users/|/home/|/users/)(?!<user>/)|/\.cargo/registry/|/\.rustup/toolchains/') {
        throw "Build path found in $Name"
    }
    foreach ($root in $HOME, $env:CARGO_HOME, $env:RUSTUP_HOME, (Split-Path -Parent $PSScriptRoot)) {
        if ($root -and $normalized.IndexOf($root.Replace('\', '/').Replace('//', '/'), [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "Build path found in $Name"
        }
    }
}

$zip = [IO.Compression.ZipFile]::OpenRead((Resolve-Path -LiteralPath $Path).ProviderPath)
try {
    foreach ($entry in $zip.Entries) {
        if (-not $expected.Remove($entry.FullName) -or $entry.Length -eq 0) {
            throw 'Unexpected, duplicate or empty release file'
        }
        $stream = $entry.Open()
        $buffer = [IO.MemoryStream]::new()
        try {
            $stream.CopyTo($buffer)
            $bytes = $buffer.ToArray()
        } finally {
            $stream.Dispose()
            $buffer.Dispose()
        }
        Assert-NoBuildPath ([Text.Encoding]::UTF8.GetString($bytes)) $entry.Name
        if ($entry.Name -eq 'wslproxy.exe') {
            # UTF-16LE の文字列は奇数バイト位置から始まる場合もある。
            foreach ($offset in 0, 1) {
                Assert-NoBuildPath ([Text.Encoding]::Unicode.GetString($bytes, $offset, $bytes.Length - $offset)) $entry.Name
            }
        }
    }
    if ($expected.Count) { throw 'Missing release file' }
} finally {
    $zip.Dispose()
}
