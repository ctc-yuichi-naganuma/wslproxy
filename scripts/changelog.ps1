#requires -Version 5.1
<#
.SYNOPSIS
    cargo-release の pre-release-hook から呼ばれ、git-cliff で CHANGELOG.md を生成する。

.DESCRIPTION
    cargo-release は hook に次の環境変数を渡す:
      NEW_VERSION   これからリリースするバージョン (例 0.2.0)
      PREV_VERSION  直前のバージョン
      DRY_RUN       "true" のとき (= --execute なし) は実際の書き換えをしない

    NEW_VERSION を git-cliff の --tag に渡し、未リリースのコミットを
    そのバージョンとして CHANGELOG.md に確定させる (全再生成)。
    DRY_RUN のときは CHANGELOG.md を書き換えず、生成結果をプレビュー表示する。

    cargo-release は本 hook が変更したファイル (CHANGELOG.md) を
    バージョン bump と同じ release コミットに含める。

.NOTES
    手動プレビュー:  git cliff --unreleased
    単体テスト:      $env:NEW_VERSION='0.2.0'; $env:DRY_RUN='true'; pwsh -File scripts/changelog.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# メッセージは ASCII で出す。cargo-release が hook の stdout を別コードページで
# 取り込むため、日本語だと文字化けする (CHANGELOG 本文は git-cliff が UTF-8 で
# ファイルへ直接書くので影響しない)。
$newVersion = $env:NEW_VERSION
if (-not $newVersion) {
    throw "NEW_VERSION env var is not set (call this from cargo-release pre-release-hook)."
}
$tag = "v$newVersion"

if ($env:DRY_RUN -eq 'true') {
    Write-Host "==> [dry-run] git cliff --tag $tag --unreleased (CHANGELOG.md not modified):" -ForegroundColor Cyan
    & git cliff --tag $tag --unreleased
    if ($LASTEXITCODE -ne 0) { throw "git cliff (dry-run) failed (exit $LASTEXITCODE)" }
    return
}

Write-Host "==> git cliff --tag $tag -o CHANGELOG.md" -ForegroundColor Cyan
& git cliff --tag $tag -o CHANGELOG.md
if ($LASTEXITCODE -ne 0) { throw "git cliff failed (exit $LASTEXITCODE)" }
Write-Host "==> CHANGELOG.md updated ($tag)"
