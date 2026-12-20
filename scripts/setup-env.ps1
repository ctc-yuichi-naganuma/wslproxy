#requires -Version 5.1
<#
.SYNOPSIS
    wslproxy の Windows ネイティブ開発環境を冪等に構築する。

.DESCRIPTION
    docs/development/setup.md 手順 1〜6 を winget 中心に自動化する。
    各ステップは「既に入っていればスキップ、無ければ導入」する冪等設計で、
    複数回実行しても安全 (2 回目以降はほぼ全スキップ)。非対話で完結する。

    既定で行うこと:
      手順1. MSVC C++ ビルドツール (VS Build Tools + VCTools ワークロード)
      手順2. rustup / Rust ツールチェーン (stable-x86_64-pc-windows-msvc) と rustup update

    既定で「行わない」こと (フラグで opt-in):
      手順3. 証明書失効確認の例外設定 (ユーザー環境変数として保存)     → -PersistEnv
      手順4. cargo build / cargo build --release によるビルド確認      → -Build
      手順5. cargo fmt --check / cargo test / cargo clippy による検証   → -RunVerify
      手順6. VS Code + rust-analyzer 拡張 (任意手順)                    → -IncludeEditor

    winget で rustup や VS Code を新規導入した直後は、現在のターミナルに PATH が
    反映されない。本スクリプトは PATH を再読込して可能な限り同一セッションで拾うが、
    それでも cargo 等が見えない場合は致命とせず警告し、最後に「新しいターミナルを
    開いて再実行」を案内する (docs/development/setup.md 手順2 の趣旨と一致)。

.PARAMETER Build
    手順4 (cargo build / cargo build --release) を実行する。既定は実行しない。

.PARAMETER RunVerify
    手順5 (cargo fmt --check / cargo test / cargo clippy) を実行する。既定は実行しない。

.PARAMETER IncludeEditor
    手順6 (VS Code + rust-analyzer 拡張) を導入する。既定は導入しない (任意手順)。

.PARAMETER PersistEnv
    CARGO_HTTP_CHECK_REVOKE=false をユーザー環境変数に恒久化する。
    明示した場合のみ設定する。通常は Cargo の既定の失効確認を使う。

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-env.ps1
        ツールを冪等に導入する (推奨の初回実行)。ビルド・検証は行わない。

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-env.ps1 -Build
        ツール導入に加えて cargo build / cargo build --release まで確認する。

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-env.ps1 -IncludeEditor
        VS Code と rust-analyzer も導入する。
#>
[CmdletBinding()]
param(
    [switch]$Build,          # 手順4: ビルド確認を実行 (既定スキップ)
    [switch]$RunVerify,      # 手順5: fmt/test/clippy を実行 (既定スキップ)
    [switch]$IncludeEditor,  # 手順6: VS Code + rust-analyzer (既定入れない)
    [switch]$PersistEnv      # 手順3: CARGO_HTTP_CHECK_REVOKE をユーザー環境変数へ恒久化
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# コンソール表示を UTF-8 に揃える。Windows PowerShell 5.1 の既定コンソールは
# CP932 で、UTF-8 出力する winget の進捗・本スクリプトの日本語ログが文字化けする。
# 出力/入力コードページとも UTF-8 (65001) にして化けを防ぐ (このプロセス限定)。
try {
    [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
    [Console]::InputEncoding = [System.Text.Encoding]::UTF8
    $OutputEncoding = [System.Text.Encoding]::UTF8
    & chcp 65001 > $null 2>&1
} catch {
    # エンコーディング設定に失敗しても致命ではない (表示が化けるだけ)。
}

# 全ステップの結果を集計するためのコレクション (最終サマリ用)
$script:Results = New-Object System.Collections.Generic.List[object]

# --- ログ関数 (package-release.ps1 と同系統の色づけ) ---
function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}
function Write-Ok([string]$Message)   { Write-Host "    [OK]   $Message" -ForegroundColor Green }
function Write-Skip([string]$Message) { Write-Host "    [SKIP] $Message" -ForegroundColor DarkGray }
function Write-Warn2([string]$Message) { Write-Host "    [WARN] $Message" -ForegroundColor Yellow }

# --- ステップ結果を記録 (最終サマリで使う) ---
# Status: 'Installed' / 'Skipped' / 'Updated' / 'Warned'
function Add-Result([string]$Step, [string]$Status) {
    $script:Results.Add([pscustomobject]@{ Step = $Step; Status = $Status })
}

# --- winget 本体の存在確認 (無ければ致命的に停止) ---
function Test-WingetAvailable {
    $cmd = Get-Command winget -ErrorAction SilentlyContinue
    if (-not $cmd) {
        throw ('winget (App Installer) が見つかりません。Microsoft Store から App Installer を導入してください: ' +
            'https://apps.microsoft.com/detail/9nblggh4nns1 ' +
            '導入後、新しいターミナルを開いて再実行してください。')
    }
    $ver = (& winget --version) 2>$null
    Write-Ok "winget 検出: $ver"
}

# --- パッケージが既にインストール済みかを判定 (exact 一致) ---
function Test-WingetInstalled([string]$PackageId) {
    # winget の終了コード体系は環境差があるため、終了コードだけに依存しない。
    # 出力テキストに exact ID が含まれるか (= list に出たか) を一次根拠にする。
    $out = & winget list --id $PackageId -e `
        --disable-interactivity --accept-source-agreements 2>&1
    $found = ($out | Select-String -SimpleMatch $PackageId -Quiet)
    return [bool]$found
}

# --- 冪等な winget 導入: 無ければ install、有れば (任意で) upgrade ---
function Install-WingetPackage {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string]$PackageId,
        [string]$DisplayName = $PackageId,
        [string]$Override,          # VS Build Tools 用の --override 文字列
        [switch]$UpgradeIfPresent   # 既在時に upgrade まで試みるか (既定: スキップ)
    )

    if (Test-WingetInstalled $PackageId) {
        if ($UpgradeIfPresent) {
            Write-Step "$DisplayName は導入済み → upgrade を試行"
            $wingetArgs = @('upgrade', '--id', $PackageId, '-e', '--silent',
                '--disable-interactivity', '--accept-source-agreements',
                '--accept-package-agreements')
            if ($Override) { $wingetArgs += @('--override', $Override) }
            # winget の出力はパイプで中継せず直接コンソールへ書かせる
            # (中継するとエンコーディングが壊れ進捗表示も崩れるため)。
            & winget @wingetArgs
            # upgrade は「更新なし」でも非0 を返し得る。ここでは非0 を致命としない
            # (既に最新なら成功扱い)。
            Write-Ok "$DisplayName (最新、または更新を適用)"
            Add-Result $DisplayName 'Updated'
        } else {
            Write-Skip "$DisplayName は導入済み"
            Add-Result $DisplayName 'Skipped'
        }
        return
    }

    Write-Step "$DisplayName を install"
    $wingetArgs = @('install', '--id', $PackageId, '-e', '--silent',
        '--disable-interactivity', '--accept-source-agreements',
        '--accept-package-agreements')
    if ($Override) { $wingetArgs += @('--override', $Override) }
    # winget の出力は直接コンソールへ (パイプ中継しない)。
    & winget @wingetArgs
    if ($LASTEXITCODE -ne 0) {
        throw ("$DisplayName の install に失敗しました (exit 0x{0:X8})" -f $LASTEXITCODE)
    }
    Write-Ok "$DisplayName を install しました"
    Add-Result $DisplayName 'Installed'
}

# --- winget install 直後に同一セッションで PATH を最新化する ---
# winget で入れたツール (rustup の %USERPROFILE%\.cargo\bin 等) を、新しい
# ターミナルを開かずに現プロセスで拾えるようにする。
function Update-SessionPath {
    $machine = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $user = [Environment]::GetEnvironmentVariable('Path', 'User')
    $env:Path = ($machine, $user | Where-Object { $_ }) -join ';'
}

# ===== 起動 =====
try {
    # --- リポジトリルートを script 位置から解決 (scripts/ の親) ---
    $RepoRoot = Split-Path -Parent $PSScriptRoot
    Write-Step "wslproxy 開発環境セットアップ (RepoRoot: $RepoRoot)"

    # 管理者かどうかを情報表示のみ (昇格はしない。winget/インストーラ側の UAC に委ねる)
    $isAdmin = ([Security.Principal.WindowsPrincipal] `
            [Security.Principal.WindowsIdentity]::GetCurrent()
    ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    if (-not $isAdmin) {
        Write-Warn2 '管理者権限ではありません。VS Build Tools 導入で UAC が出る場合があります。'
    }

    Test-WingetAvailable   # winget が無ければここで停止

    # --- 手順1: MSVC C++ ビルドツール ---
    Write-Step '手順1: MSVC C++ ビルドツール'
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vcPath = $null
    if (Test-Path -LiteralPath $vswhere) {
        # VCTools コンポーネントを要求して installationPath が返れば導入済み。
        $vcPath = & $vswhere -products * -latest `
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
            -property installationPath 2>$null
    }
    if ($vcPath) {
        Write-Skip "VC Tools 導入済み ($vcPath)"
        Add-Result 'MSVC BuildTools' 'Skipped'
    } else {
        # vswhere 不在 = VS / Build Tools 自体が未導入とみなし、winget で導入する。
        Install-WingetPackage -PackageId 'Microsoft.VisualStudio.2022.BuildTools' `
            -DisplayName 'MSVC BuildTools' `
            -Override '--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended'
        # 導入直後に vswhere で再確認 (winget 成功でもコンポーネント抜けの保険)。
        if (Test-Path -LiteralPath $vswhere) {
            $vcPath = & $vswhere -products * -latest `
                -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
                -property installationPath 2>$null
            if (-not $vcPath) {
                Write-Warn2 'VS Build Tools は入りましたが VCTools コンポーネントを確認できません。'
            }
        }
    }

    # --- 手順2: rustup / Rust ツールチェーン ---
    Write-Step '手順2: rustup / Rust ツールチェーン'
    if (Get-Command rustup -ErrorAction SilentlyContinue) {
        Write-Skip 'rustup 導入済み'
        Add-Result 'rustup' 'Skipped'
    } else {
        Install-WingetPackage -PackageId 'Rustlang.Rustup' -DisplayName 'rustup'
        Update-SessionPath   # winget 直後の PATH 反映を試みる
    }

    # rustup が同一セッションで見えるか確認。見えなければ以降の cargo 依存手順を安全にスキップ。
    $rustReady = [bool](Get-Command rustup -ErrorAction SilentlyContinue)
    if (-not $rustReady) {
        Write-Warn2 'rustup を導入しましたが現在のセッションで PATH 反映されていません。新しいターミナルで再実行してください。'
        Add-Result 'rustup PATH 反映' 'Warned'
    } else {
        # stable-msvc が default でなければ設定し、update は冪等なので常に走らせる。
        $show = & rustup show 2>&1
        # $show は複数行配列。配列に対する -notmatch は「マッチしない要素」を返し
        # ほぼ常に非空 (= 真) になるため、正の -match を否定して真偽判定する。
        if (-not ($show -match 'x86_64-pc-windows-msvc')) {
            Write-Step 'stable-x86_64-pc-windows-msvc を default に設定'
            & rustup default stable-x86_64-pc-windows-msvc
        }
        Write-Step 'rustup update (冪等)'
        & rustup update
        Write-Ok 'rustup ツールチェーン最新化'
    }

    # cargo が同一セッションで使えるか (手順4/5 の前提)。
    $cargoReady = $rustReady -and [bool](Get-Command cargo -ErrorAction SilentlyContinue)

    # --- 手順3: 失効確認に失敗する環境で明示した場合のみ ---
    if ($PersistEnv) {
        Write-Step '手順3: CARGO_HTTP_CHECK_REVOKE'
        if (-not $env:CARGO_HTTP_CHECK_REVOKE) {
            $env:CARGO_HTTP_CHECK_REVOKE = 'false'
        }
        $cur = [Environment]::GetEnvironmentVariable('CARGO_HTTP_CHECK_REVOKE', 'User')
        if ($cur -ne 'false') {
            [Environment]::SetEnvironmentVariable('CARGO_HTTP_CHECK_REVOKE', 'false', 'User')
            Write-Ok 'CARGO_HTTP_CHECK_REVOKE=false をユーザー環境変数に恒久化'
            Add-Result 'CARGO_HTTP_CHECK_REVOKE 恒久化' 'Installed'
        } else {
            Write-Skip 'ユーザー環境変数は既に false'
            Add-Result 'CARGO_HTTP_CHECK_REVOKE 恒久化' 'Skipped'
        }
    }

    # --- 手順4: ビルド確認 (-Build 時のみ) ---
    if ($Build) {
        Write-Step '手順4: ビルド確認'
        if (-not $cargoReady) {
            Write-Warn2 'cargo がこのセッションで見えないためビルドを省略 (新ターミナルで再実行を)'
            Add-Result 'cargo build' 'Warned'
        } else {
            Push-Location $RepoRoot
            try {
                Write-Step 'cargo build (debug)'
                & cargo build
                if ($LASTEXITCODE -ne 0) { throw "cargo build が失敗しました (exit $LASTEXITCODE)" }
                Write-Step 'cargo build --release'
                & cargo build --release
                if ($LASTEXITCODE -ne 0) { throw "cargo build --release が失敗しました (exit $LASTEXITCODE)" }
                Write-Ok '成果物: target\debug, target\release'
                Add-Result 'cargo build' 'Installed'
            } finally {
                Pop-Location
            }
        }
    }

    # --- 手順5: 検証 (-RunVerify 時のみ) ---
    if ($RunVerify) {
        Write-Step '手順5: 検証 (fmt / test / clippy)'
        if (-not $cargoReady) {
            Write-Warn2 'cargo がこのセッションで見えないため検証を省略 (新ターミナルで再実行を)'
            Add-Result 'verify' 'Warned'
        } else {
            # rustfmt / clippy コンポーネントを冪等に確認・補完 (rustup 既定に含まれるが保険)。
            # $comp は複数行配列。配列 -notmatch はほぼ常に真になるため、正の
            # -match を否定して判定する (上の rustup default 判定と同じ理由)。
            $comp = & rustup component list --installed 2>&1
            if (-not ($comp -match 'rustfmt')) { Write-Step 'rustfmt を追加'; & rustup component add rustfmt }
            if (-not ($comp -match 'clippy')) { Write-Step 'clippy を追加'; & rustup component add clippy }

            Push-Location $RepoRoot
            try {
                Write-Step 'cargo fmt --check'
                & cargo fmt --check
                if ($LASTEXITCODE -ne 0) { throw 'cargo fmt --check で差分あり' }
                Write-Step 'cargo test'
                & cargo test
                if ($LASTEXITCODE -ne 0) { throw 'cargo test 失敗' }
                Write-Step 'cargo clippy --all-targets -- -D warnings'
                & cargo clippy --all-targets -- -D warnings
                if ($LASTEXITCODE -ne 0) { throw 'cargo clippy で警告あり' }
                Write-Ok '検証すべて通過'
                Add-Result 'verify' 'Installed'
            } finally {
                Pop-Location
            }
        }
    }

    # --- 手順6: エディタ (-IncludeEditor 時のみ。任意手順) ---
    if ($IncludeEditor) {
        Write-Step '手順6: VS Code + rust-analyzer'
        Install-WingetPackage -PackageId 'Microsoft.VisualStudioCode' -DisplayName 'VS Code'
        Update-SessionPath
        if (Get-Command code -ErrorAction SilentlyContinue) {
            $exts = & code --list-extensions 2>$null
            if ($exts -match 'rust-lang\.rust-analyzer') {
                Write-Skip 'rust-analyzer 拡張は導入済み'
                Add-Result 'rust-analyzer' 'Skipped'
            } else {
                & code --install-extension rust-lang.rust-analyzer
                Write-Ok 'rust-analyzer 拡張を導入'
                Add-Result 'rust-analyzer' 'Installed'
            }
        } else {
            Write-Warn2 'code CLI がセッションに見えないため拡張導入を省略 (新ターミナルで code --install-extension rust-lang.rust-analyzer)'
            Add-Result 'rust-analyzer' 'Warned'
        }
    }

    # ===== 最終サマリ =====
    Write-Step 'セットアップ結果サマリ'
    foreach ($r in $script:Results) {
        $color = switch ($r.Status) {
            'Installed' { 'Green' }
            'Updated' { 'Green' }
            'Skipped' { 'DarkGray' }
            'Warned' { 'Yellow' }
            default { 'Red' }
        }
        Write-Host ('    {0,-10} {1}' -f $r.Status, $r.Step) -ForegroundColor $color
    }

    $warned = @($script:Results | Where-Object { $_.Status -eq 'Warned' }).Count
    if ($warned -gt 0) {
        Write-Warn2 "$warned 件の警告があります。新しいターミナルを開いて以下を確認してください:"
        Write-Host '      rustc --version ; cargo --version ; rustup show'
        Write-Host '      (PATH 未反映なら setup-env.ps1 を再実行、またはそのまま cargo build)'
    }

    Write-Step '完了。次は docs\development\setup.md 手順4 以降 (ビルド / 検証) を参照してください。'
    # WARN のみなら環境構築自体は成功扱いとして 0 で抜ける。
    exit 0
} catch {
    Write-Host "==> 失敗: $_" -ForegroundColor Red
    exit 1
}
