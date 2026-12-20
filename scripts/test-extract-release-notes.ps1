#requires -Version 5.1
<#
.SYNOPSIS
    extract-release-notes.ps1 の回帰チェック (CI: ci.yml / 手元: 直接実行)。

.DESCRIPTION
    release.yml はタグ push 時にしか動かないため、抽出スクリプトや CHANGELOG
    見出し形式の回帰を PR 時点で検出できるよう、CI (windows-latest / pwsh) から
    本ドライバを実行する。

    検証ケース:
      - 正常系: リポジトリ実物の CHANGELOG.md から最新セクションを抽出し、
        raw 内容から独立に切り出した期待値との文字単位完全一致 (改行コード保存・
        セクション境界の末尾改行/空行を含む) を確認。
      - 改行/BOM/境界: CRLF の changelog から最終セクション (後続 `## [` 見出し
        なし) を抽出し、CRLF 保存・BOM なし・ファイル末尾までの境界をバイト一致で確認。
      - 異常系: セクションなし / 見出し重複 / 本文なし / changelog 不在 /
        空 changelog / version 中の正規表現メタ文字の誤マッチ、で throw。
      - OutFile: カレント直下と未作成ディレクトリ配下の両方へ書き出せる。

    生成物は一時ディレクトリ配下に限定し finally で片付ける。
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repoRoot = Split-Path -Parent $PSScriptRoot
$sut = Join-Path $PSScriptRoot 'extract-release-notes.ps1'
$realChangelog = Join-Path $repoRoot 'CHANGELOG.md'

$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) `
    ("extract-release-notes-test-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tempRoot | Out-Null

$script:passCount = 0
function Pass([string]$name) {
    $script:passCount++
    Write-Host "  PASS: $name"
}

function Assert-Throws([string]$name, [scriptblock]$action, [string]$messagePattern) {
    try {
        & $action | Out-Null
    } catch {
        if ($_.Exception.Message -notmatch $messagePattern) {
            throw "FAIL: $name - threw, but message '$($_.Exception.Message)' does not match '$messagePattern'"
        }
        Pass $name
        return
    }
    throw "FAIL: $name - expected throw, but the script completed"
}

try {
    # --- 正常系: 実物 CHANGELOG.md と文字単位で完全一致 -----------------------
    # 期待値は抽出スクリプトの [regex]::Matches とは独立した手段 — 改行込みの
    # プレーン文字列 IndexOf 走査 — で raw 内容から切り出す。SUT と同じ正規表現を
    # 流用すると自己比較になり検証にならない。
    #
    # raw から切り出すため改行コードを保ったまま比較でき、末尾改行・セクション間
    # の空行まで含めて -ceq で固定する (旧実装の「行配列 + LF 正規化 + 末尾空白
    # 除去」では境界の末尾改行差を取りこぼしていた)。両辺とも on-disk の改行コードを
    # そのまま反映するため、git の autocrlf 設定差にも頑健。
    #
    # 対象は最新 (先頭) セクション。CHANGELOG.md はリリースごとに全再生成され
    # 過去セクションも正当に変わり得るため、特定バージョンへは固定しない。
    $raw = Get-Content -LiteralPath $realChangelog -Raw -Encoding UTF8
    if (-not $raw) { throw "FAIL: $realChangelog is empty" }

    # 公開後の最初のリリースまでは CHANGELOG.md に `## [` セクションが無い (ヘッダのみ)。
    # その間は実物抽出の検証を飛ばし、下の一時ファイルによる検証だけを行う。
    if ($raw -notmatch '(?m)^## \[') {
        Write-Host "[SKIP] real CHANGELOG.md has no '## [' section yet (before the first release)" -ForegroundColor Yellow
    } else {

        # 行頭の "## [" を改行込みの IndexOf で特定する (先頭行が見出しの場合も考慮)。
        $marker = "`n## ["
        $firstStart = if ($raw.StartsWith('## [')) {
            0
        } else {
            $idx = $raw.IndexOf($marker)
            if ($idx -lt 0) { throw "FAIL: no '## [' heading found in $realChangelog" }
            $idx + 1
        }
        # 次の見出し直前 (= 次の "## [" の "#" 位置) までを切り出す。SUT と同じく、
        # その手前の改行・空行はすべて当該セクションに含める。無ければファイル末尾まで。
        $nextMarker = $raw.IndexOf($marker, $firstStart + 1)
        $expected = if ($nextMarker -ge 0) {
            $raw.Substring($firstStart, ($nextMarker + 1) - $firstStart)
        } else {
            $raw.Substring($firstStart)
        }

        # タグに使うバージョンは先頭見出し行から取り出す。
        if ($expected -notmatch '^## \[(?<ver>[^\]]+)\]') {
            throw "FAIL: could not parse version from the first heading in $realChangelog"
        }
        $version = $Matches['ver']

        $outReal = Join-Path $tempRoot 'real.md'
        & $sut -Tag "v$version" -Changelog $realChangelog -OutFile $outReal | Out-Null
        $actual = Get-Content -LiteralPath $outReal -Raw -Encoding UTF8
        if ($actual -cne $expected) {
            throw "FAIL: real CHANGELOG extraction for v$version is not character-identical to the expected section (trailing newline / boundary?)"
        }
        Pass "real CHANGELOG.md: section [$version] is character-identical (trailing newlines preserved)"

        # v prefix なしのタグ入力でも同じ結果になる。
        $outNoPrefix = Join-Path $tempRoot 'real-noprefix.md'
        & $sut -Tag $version -Changelog $realChangelog -OutFile $outNoPrefix | Out-Null
        $actualNoPrefix = Get-Content -LiteralPath $outNoPrefix -Raw -Encoding UTF8
        if ($actualNoPrefix -cne $actual) {
            throw "FAIL: extraction with bare version '$version' differs from 'v$version'"
        }
        Pass "tag without v prefix yields the same output"
    }

    # --- 改行保存 / BOM なし / 最終セクション境界 -------------------------------
    # 契約「改行コードを保存したまま BOM なし UTF-8」(extract-release-notes.ps1 の
    # DESCRIPTION) と、後続 `## [` 見出しが無い最終セクションの境界 (ファイル末尾
    # まで) を検証する。Normalize 比較では CRLF→LF 化・BOM 混入の回帰を検出できない
    # ため、ここだけは正規化なしの生バイト一致で比較する (WriteAllText を
    # Out-File / Set-Content に変えると PowerShell 5.1 で BOM が付き、ここで落ちる)。
    $crlfChangelog = Join-Path $tempRoot 'crlf.md'
    $crlfText = "# 変更履歴`r`n`r`n## [0.5.0] - 2026-01-02`r`n`r`n- newer`r`n`r`n## [0.4.0] - 2026-01-01`r`n`r`n- old entry`r`n"
    [System.IO.File]::WriteAllText($crlfChangelog, $crlfText, [System.Text.UTF8Encoding]::new($false))
    $outCrlf = Join-Path $tempRoot 'crlf-out.md'
    & $sut -Tag 'v0.4.0' -Changelog $crlfChangelog -OutFile $outCrlf | Out-Null
    $expectedBytes = [System.Text.UTF8Encoding]::new($false).GetBytes(
        "## [0.4.0] - 2026-01-01`r`n`r`n- old entry`r`n")
    $actualBytes = [System.IO.File]::ReadAllBytes($outCrlf)
    if ([Convert]::ToBase64String($actualBytes) -cne [Convert]::ToBase64String($expectedBytes)) {
        throw "FAIL: last-section CRLF extraction is not byte-identical (BOM or newline conversion?)"
    }
    Pass "last section from CRLF changelog is byte-identical (no BOM, newlines preserved)"

    # --- 異常系 (一時ファイル) ------------------------------------------------
    $validChangelog = Join-Path $tempRoot 'valid.md'
    [System.IO.File]::WriteAllText($validChangelog, @"
# 変更履歴 (Changelog)

## [0.5.0] - 2026-01-02

### 🚀 機能 (Features)
- something new

## [0.4.0] - 2026-01-01

- old entry
"@, [System.Text.UTF8Encoding]::new($false))

    # パターンは throw 箇所を一意に特定する形にする ('not found' だけでは
    # "Changelog file not found" にも一致し、別原因の throw を PASS にしてしまう)。
    Assert-Throws "missing section throws" {
        & $sut -Tag 'v9.9.9' -Changelog $validChangelog -OutFile (Join-Path $tempRoot 'unused1.md')
    } "Section '## \[9\.9\.9\]' not found"

    $dupChangelog = Join-Path $tempRoot 'dup.md'
    [System.IO.File]::WriteAllText($dupChangelog, @"
## [0.5.0] - 2026-01-02

- first

## [0.5.0] - 2026-01-02

- duplicate
"@, [System.Text.UTF8Encoding]::new($false))
    Assert-Throws "duplicate section throws" {
        & $sut -Tag 'v0.5.0' -Changelog $dupChangelog -OutFile (Join-Path $tempRoot 'unused2.md')
    } 'expected exactly 1'

    $emptyChangelog = Join-Path $tempRoot 'empty.md'
    [System.IO.File]::WriteAllText($emptyChangelog, @"
## [0.5.0] - 2026-01-02

## [0.4.0] - 2026-01-01

- old entry
"@, [System.Text.UTF8Encoding]::new($false))
    Assert-Throws "heading-only section throws" {
        & $sut -Tag 'v0.5.0' -Changelog $emptyChangelog -OutFile (Join-Path $tempRoot 'unused3.md')
    } 'has no body'

    Assert-Throws "missing changelog file throws" {
        & $sut -Tag 'v0.5.0' -Changelog (Join-Path $tempRoot 'no-such-file.md') -OutFile (Join-Path $tempRoot 'unused4.md')
    } 'Changelog file not found'

    $zeroChangelog = Join-Path $tempRoot 'zero.md'
    [System.IO.File]::WriteAllText($zeroChangelog, '', [System.Text.UTF8Encoding]::new($false))
    Assert-Throws "empty changelog throws" {
        & $sut -Tag 'v0.5.0' -Changelog $zeroChangelog -OutFile (Join-Path $tempRoot 'unused5.md')
    } 'Changelog is empty'

    # [regex]::Escape が外されると `.` が任意 1 文字になり [0x5y0] に誤マッチする。
    # エスケープが load-bearing であることを negative case で固定する。
    $metaChangelog = Join-Path $tempRoot 'meta.md'
    [System.IO.File]::WriteAllText($metaChangelog, @"
## [0x5y0] - 2026-01-02

- body
"@, [System.Text.UTF8Encoding]::new($false))
    Assert-Throws "regex metacharacters in version do not false-match" {
        & $sut -Tag 'v0.5.0' -Changelog $metaChangelog -OutFile (Join-Path $tempRoot 'unused6.md')
    } "Section '## \[0\.5\.0\]' not found"

    # --- OutFile --------------------------------------------------------------
    # カレント直下 (workflow 既定の -OutFile RELEASE_NOTES.md 相当)。
    # repo root で実行すると未追跡の RELEASE_NOTES.md が残り誤 commit の温床に
    # なるため、一時ディレクトリへ Push-Location してから実行する。
    Push-Location $tempRoot
    try {
        & $sut -Tag 'v0.5.0' -Changelog $validChangelog -OutFile 'RELEASE_NOTES.md' | Out-Null
        if (-not (Test-Path -LiteralPath (Join-Path $tempRoot 'RELEASE_NOTES.md') -PathType Leaf)) {
            throw "FAIL: OutFile in current directory was not created"
        }
    } finally {
        Pop-Location
    }
    Pass "OutFile in current directory works"

    # 未作成ディレクトリ配下。
    $subOut = Join-Path $tempRoot 'sub\RELEASE_NOTES.md'
    & $sut -Tag 'v0.5.0' -Changelog $validChangelog -OutFile $subOut | Out-Null
    if (-not (Test-Path -LiteralPath $subOut -PathType Leaf)) {
        throw "FAIL: OutFile under a not-yet-created directory was not created"
    }
    Pass "OutFile under a not-yet-created directory works"

    Write-Host "==> All $script:passCount checks passed."
} finally {
    Remove-Item -Recurse -Force $tempRoot -ErrorAction SilentlyContinue
}
