#requires -Version 5.1
<#
.SYNOPSIS
    wslproxy のリリース配布用 zip を作成する。

.DESCRIPTION
    `cargo build --release` を実行し、成果物の実行ファイル
    (wslproxy.exe) と config.example.toml / LICENSE-MIT / LICENSE-APACHE / THIRD-PARTY-LICENSES.txt (cargo-about で生成) / 利用者向け README.txt
    (docs/user-guide/README.txt を README.txt として) を 1 つの zip にまとめて dist/ へ
    出力する。

    zip のルートには `wslproxy-<version>` フォルダを 1 つだけ置く。展開すると
    そのフォルダがそのまま運用フォルダ (例 C:\Tools\wslproxy\) の中身になる
    (README.txt の構成説明の配置前提)。

.PARAMETER OutDir
    zip の出力先ディレクトリ。既定はリポジトリ直下の dist/。

.PARAMETER SkipBuild
    cargo build を飛ばし、既存の target/release を使う。

.EXAMPLE
    pwsh -File scripts/package-release.ps1
        ビルドして dist/wslproxy-v0.1.0-<triple>.zip を作る。

.EXAMPLE
    pwsh -File scripts/package-release.ps1 -SkipBuild
        既存のビルド成果物だけを再パッケージする。
#>
[CmdletBinding()]
param(
    [string]$OutDir,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

# 改行コードを Windows 向け CRLF に統一する (一旦 LF へ畳んでから CRLF へ)。
function ConvertTo-Crlf([string]$Text) {
    return (($Text -replace "`r`n", "`n") -replace "`n", "`r`n")
}

function Assert-ReleaseReadmeReady {
    param(
        [Parameter(Mandatory = $true)][string]$Text,
        [Parameter(Mandatory = $true)][string]$Marker
    )

    $markerCount = [regex]::Matches($Text, [regex]::Escape($Marker)).Count
    if ($markerCount -ne 1) {
        throw "README.txt の $Marker マーカーは 1 個だけ必要です (found: $markerCount)。"
    }

    if ($Text -match '<[^>\r\n]*(記入してください|報告先)[^>\r\n]*>') {
        throw "README.txt に未記入の問い合わせ先プレースホルダが残っています: $($Matches[0])"
    }
}

# README へ差し込むリリースヘッダ (バージョン + リリース日) を組み立てる。
# リリース日はこのパッケージ (リリースビルド) を実行した日 (ローカル日付 YYYY-MM-DD)。
# 変更履歴 (直近の更新内容) は README.txt には載せない。全履歴は GitHub Release / CHANGELOG.md を参照する。
function Get-ReleaseHeaderBlock {
    param(
        [Parameter(Mandatory = $true)][string]$Version
    )

    $dateText = (Get-Date -Format 'yyyy-MM-dd')

    $div     = '-' * 80
    $verLine = " バージョン : v$Version          リリース日 : $dateText"

    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('')                 # バナー直後の空行
    $lines.Add($div)
    $lines.Add($verLine)
    $lines.Add($div)
    $lines.Add('')                 # 本文 (WSL2 …) の前の空行
    return ($lines -join "`n")
}

# --- リポジトリルートを script 位置から解決 (scripts/ の親) ---
$RepoRoot = [IO.Path]::GetDirectoryName($PSScriptRoot)
$ReleaseDir = Join-Path $RepoRoot 'target\release'
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot 'dist' }
$OutDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir)

# --- Cargo.toml の [package] version を取得 ---
$cargoTomlPath = Join-Path $RepoRoot 'Cargo.toml'
$cargoToml = Get-Content $cargoTomlPath -Raw
if ($cargoToml -match '(?ms)^\[package\].*?^\s*version\s*=\s*"([^"]+)"') {
    $version = $Matches[1]
} else {
    throw "Cargo.toml から [package] version を取得できませんでした: $cargoTomlPath"
}

# --- ビルド対象のターゲットトリプル (zip 名に使う。失敗しても致命でない) ---
$triple = 'windows'
try {
    $hostLine = (& rustc -vV | Select-String '^host:').ToString()
    if ($hostLine -match '^host:\s*(\S+)') { $triple = $Matches[1] }
} catch {
    Write-Warning "rustc のホストトリプル取得に失敗。zip 名は '$triple' を使います。"
}

Write-Step "wslproxy v$version のリリースパッケージを作成します (target: $triple)"

# --- ビルド ---
if ($SkipBuild) {
    Write-Step 'ビルドをスキップ (-SkipBuild)。既存の target/release を使います。'
} else {
    # target 固有の配列へ追加し、.cargo/config.toml の +crt-static を保つ。
    # 絶対パスを含む引数は一時 TOML に書き、空白や引用符の再解釈を避ける。
    Write-Step 'cargo build --release (配布用パス置換)'
    Push-Location $RepoRoot
    try {
        $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
        $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $HOME '.rustup' }
        $remap = @(
            "--remap-path-prefix=$HOME=/user"
            "--remap-path-prefix=$rustupHome=/rustup"
            "--remap-path-prefix=$cargoHome=/cargo"
            "--remap-path-prefix=$RepoRoot=/wslproxy"
        )
        $flags = ConvertTo-Json -InputObject $remap -Compress
        $config = [IO.Path]::GetTempFileName()
        try {
            [IO.File]::WriteAllText($config, "target.'$triple'.rustflags = $flags")
            & cargo build --release --locked --target-dir target --config $config
        } finally {
            Remove-Item -LiteralPath $config -Force
        }
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release が失敗しました (exit $LASTEXITCODE)" }
    } finally {
        Pop-Location
    }
}

# --- 同梱ファイルを確定 ---
# 利用者向けドキュメントは docs/user-guide/README.txt を zip ルートへ README.txt として
# 同梱する (README.md はリポジトリ開発者向けのため配布物には含めない)。
# Kind: binary はそのままコピー、text は CRLF へ統一して書き出す。
# README は加えてリリースヘッダ (バージョン/リリース日) を注入する (変更履歴は載せない)。
# 実行ファイルは wslproxy.exe の 1 つだけ (console CLI wslproxyctl.exe は ADR-0014 で撤去)。
# 検証専用 runner (examples/smoke-run.exe) は開発 / CI 用のため配布物に含めない。
$binaries = @('wslproxy.exe')

$items = @()
foreach ($b in $binaries) { $items += [pscustomobject]@{ Name = $b; Path = Join-Path $ReleaseDir $b; Kind = 'binary' } }
$items += [pscustomobject]@{ Name = 'README.txt';          Path = Join-Path $RepoRoot 'docs\user-guide\README.txt'; Kind = 'readme' }
$items += [pscustomobject]@{ Name = 'config.example.toml'; Path = Join-Path $RepoRoot 'config.example.toml';     Kind = 'text' }
$items += [pscustomobject]@{ Name = 'LICENSE-MIT';         Path = Join-Path $RepoRoot 'LICENSE-MIT';             Kind = 'text' }
$items += [pscustomobject]@{ Name = 'LICENSE-APACHE';      Path = Join-Path $RepoRoot 'LICENSE-APACHE';          Kind = 'text' }

$missing = $items | Where-Object { -not (Test-Path -LiteralPath $_.Path -PathType Leaf) }
if ($missing) {
    $list = ($missing | ForEach-Object { $_.Path }) -join "`n  "
    throw "同梱対象が見つかりません:`n  $list`n(ビルドが未実行の可能性。-SkipBuild を外して実行してください)"
}

# --- ステージング: dist/staging/wslproxy-<version>/ に集める ---
$stageRoot   = Join-Path $OutDir 'staging'
$payloadName = "wslproxy-$version"
$payloadDir  = Join-Path $stageRoot $payloadName

if (Test-Path -LiteralPath $stageRoot) { Remove-Item -LiteralPath $stageRoot -Recurse -Force }
New-Item -ItemType Directory -Path $payloadDir -Force | Out-Null

# テキスト書き出しは PowerShell 5.1 / 7 のどちらでも BOM なし UTF-8 + CRLF に固定する。
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)

Write-Step "同梱ファイルを $payloadName\ にステージング"
foreach ($item in $items) {
    $dest = Join-Path $payloadDir $item.Name
    switch ($item.Kind) {
        'binary' {
            Copy-Item -LiteralPath $item.Path -Destination $dest -Force
        }
        'readme' {
            $text = Get-Content -LiteralPath $item.Path -Raw -Encoding UTF8
            $marker = '@@RELEASE_HEADER@@'
            Assert-ReleaseReadmeReady -Text $text -Marker $marker
            $header = Get-ReleaseHeaderBlock -Version $version
            # リテラル置換 (-replace は置換文字列の $ を特殊解釈するため String.Replace を使う)。
            $text = $text.Replace($marker, $header)
            [System.IO.File]::WriteAllText($dest, (ConvertTo-Crlf $text), $utf8NoBom)
        }
        'text' {
            $text = Get-Content -LiteralPath $item.Path -Raw -Encoding UTF8
            [System.IO.File]::WriteAllText($dest, (ConvertTo-Crlf $text), $utf8NoBom)
        }
    }
    Write-Host "    + $($item.Name)"
}

# --- 依存クレートのライセンス表記 (THIRD-PARTY-LICENSES.txt) ---
# wslproxy.exe は依存クレートを静的リンクするため、MIT / Apache-2.0 等が求める著作権・
# ライセンス表記を配布物に同梱する。対象と許可ライセンスは about.toml、書式は about.hbs。
# 許可リストに無いライセンスの依存が入ると --fail で止まる (= 新しい依存のライセンスを確認する合図)。
$thirdPartyName = 'THIRD-PARTY-LICENSES.txt'
if (-not (Get-Command cargo-about -ErrorAction SilentlyContinue)) {
    throw "cargo-about が見つかりません。'cargo install cargo-about --locked --features cli' で導入してください。"
}
Write-Step "cargo about generate ($thirdPartyName)"
$thirdPartyTmp = Join-Path $stageRoot $thirdPartyName
Push-Location $RepoRoot
try {
    & cargo about generate --fail --locked --output-file $thirdPartyTmp about.hbs
    if ($LASTEXITCODE -ne 0) { throw "cargo about generate が失敗しました (exit $LASTEXITCODE)" }
} finally {
    Pop-Location
}
$text = Get-Content -LiteralPath $thirdPartyTmp -Raw -Encoding UTF8
[System.IO.File]::WriteAllText((Join-Path $payloadDir $thirdPartyName), (ConvertTo-Crlf $text), $utf8NoBom)
Remove-Item -LiteralPath $thirdPartyTmp -Force
Write-Host "    + $thirdPartyName"

# --- zip 作成 ---
if (-not (Test-Path -LiteralPath $OutDir)) { New-Item -ItemType Directory -Path $OutDir -Force | Out-Null }
$zipPath = Join-Path $OutDir "wslproxy-v$version-$triple.zip"
$candidate = Join-Path $stageRoot 'candidate.zip'
try {
    Write-Step 'zip を作成し、同梱ファイルとビルド環境のパスを検査'
    Compress-Archive -LiteralPath $payloadDir -DestinationPath $candidate -CompressionLevel Optimal
    & "$PSScriptRoot/check-release-archive.ps1" -Path $candidate -Version $version
    Move-Item -LiteralPath $candidate -Destination $zipPath -Force
} finally {
    Remove-Item -LiteralPath $stageRoot -Recurse -Force
}

$size = '{0:N1} KB' -f ((Get-Item -LiteralPath $zipPath).Length / 1KB)
Write-Step "完了: $zipPath ($size)"
Write-Host "  zip ルート: $payloadName\"
foreach ($item in $items) { Write-Host "    - $($item.Name)" }
Write-Host "    - $thirdPartyName"
