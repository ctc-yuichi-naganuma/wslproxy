#requires -Version 5.1
<#
.SYNOPSIS
    CHANGELOG.md から指定タグに対応するバージョンのセクションだけを抽出して書き出す。

.DESCRIPTION
    GitHub Release の本文 (softprops/action-gh-release の body_path) 用に、
    CHANGELOG.md の `## [x.y.z] - YYYY-MM-DD` セクション 1 つだけを抽出する。
    release.yml が v* タグ push 時に呼び出す (運用の正は docs/development/releasing.md)。

    抽出結果は入力 CHANGELOG.md の改行コードを保存したまま BOM なし UTF-8 で
    書き出す (「当該セクションと一致する」を崩さないため整形は行わない)。

    失敗の契約は throw (exit は使わない)。CI の run: からの直接呼び出しでは
    未捕捉 throw が非 0 終了になりステップが失敗する。テストドライバ
    (test-extract-release-notes.ps1) は in-process (&) 呼び出しで try/catch して
    異常系を検証する。

.EXAMPLE
    ./scripts/extract-release-notes.ps1 -Tag v0.2.2 -Changelog CHANGELOG.md -OutFile dist/RELEASE_NOTES.md
#>
[CmdletBinding()]
param(
    # 対象タグ (例 v0.2.3)。v prefix なしの 0.2.3 も受け付ける。
    [Parameter(Mandatory = $true)]
    [string]$Tag,

    # 抽出元の changelog ファイル。
    [string]$Changelog = 'CHANGELOG.md',

    # 抽出結果の出力先。
    [string]$OutFile = 'RELEASE_NOTES.md'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# v0.2.3 -> 0.2.3 に正規化する (v prefix なしはそのまま)。-replace は
# case-insensitive のため大文字の V0.2.3 も同様に剥がして受け付ける。
$version = $Tag -replace '^v', ''
if (-not $version) {
    throw "Tag is empty after normalization (input: '$Tag')."
}

if (-not (Test-Path -LiteralPath $Changelog -PathType Leaf)) {
    throw "Changelog file not found: $Changelog"
}

# raw 読み込みで改行コードを保存する。
$content = Get-Content -LiteralPath $Changelog -Raw -Encoding UTF8

# 0 バイトファイルでは -Raw が $null を返し、後続の [regex]::Matches が文脈の無い
# .NET 内部例外になるため、他の失敗契約と同じ品質のメッセージで先に throw する。
if (-not $content) {
    throw "Changelog is empty: $Changelog"
}

# `## [x.y.z]` 見出しを行頭一致 (multiline) で探す。
# `.` を任意 1 文字として扱わせないため version の正規表現エスケープは必須。
$escapedVersion = [regex]::Escape($version)
$headings = [regex]::Matches($content, "(?m)^## \[$escapedVersion\][^`r`n]*")
if ($headings.Count -eq 0) {
    throw "Section '## [$version]' not found in ${Changelog}."
}
if ($headings.Count -gt 1) {
    throw "Section '## [$version]' found $($headings.Count) times in $Changelog (expected exactly 1)."
}

# 見出しから、次の `## [` 見出し直前またはファイル末尾までを抽出する。
$start = $headings[0].Index
$searchFrom = $start + $headings[0].Length
$nextHeading = [regex]::Match($content.Substring($searchFrom), '(?m)^## \[')
$end = if ($nextHeading.Success) { $searchFrom + $nextHeading.Index } else { $content.Length }
$section = $content.Substring($start, $end - $start)

# 見出しだけで本文が無いセクションは Release 本文として無効。
if ($section.Substring($headings[0].Length) -notmatch '\S') {
    throw "Section '## [$version]' has no body in ${Changelog}."
}

# 親ディレクトリが未作成でも書き出せるようにする。カレント直下指定では
# Split-Path -Parent が空文字を返し New-Item -Path '' はエラーになるため、
# 親パスが空でないときだけ作成する。
$parentDir = Split-Path -Parent $OutFile
if ($parentDir) {
    New-Item -ItemType Directory -Force -Path $parentDir | Out-Null
}

# .NET の相対パスは PowerShell のカレントロケーションでなくプロセス CWD 基準に
# なるため、書き込み前に絶対パスへ解決する。
$outPath = if ([System.IO.Path]::IsPathRooted($OutFile)) {
    $OutFile
} else {
    Join-Path (Get-Location).Path $OutFile
}

# PowerShell 5.1 / 7 のどちらでも BOM なし UTF-8 に固定し、改行コードは変換しない。
[System.IO.File]::WriteAllText($outPath, $section, [System.Text.UTF8Encoding]::new($false))
Write-Host "==> Extracted section [$version] from $Changelog to $OutFile"
