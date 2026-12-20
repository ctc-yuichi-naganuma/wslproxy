#requires -Version 7
<#
.SYNOPSIS
  wslproxy v1 のスモークドライバ。実バイナリを mirrored モードで
  起動し、curl で全フロー (成功 / ポート拒否 / 内部宛先拒否 / 非CONNECT 501 /
  接続元拒否 / SOCKS5 CONNECT 成功・REP 拒否 (FR-P9)) を叩いて JSONL ログを
  検証し、Ctrl+C で graceful shutdown する。

.DESCRIPTION
  プロジェクトルートから実行する想定。release ビルド済みの exe を使う。
  TLS 検査がある環境では Schannel 版 curl が検査用 CA を信頼できることを確認する。

.PARAMETER ExePath
  プロキシ exe のパス。既定は検証専用 runner .\target\release\examples\smoke-run.exe
  (cargo build --release --example smoke-run で生成。CLI run と同一の lib 経路
  wslproxy::app::foreground::run_foreground を console サブシステムで回す。配布物外。
  GUI 本体 wslproxy.exe は FR-A7 単一インスタンス mutex + トレイ常駐を持ち器にしない)。

.PARAMETER Port
  listen ポート。既定 18080 (8080 と衝突させない)。

.PARAMETER Keep
  指定するとテスト後もプロキシを停止せず残す (手動デバッグ用)。

.EXAMPLE
  pwsh -File .\.claude\skills\run-wslproxy\smoke.ps1
#>
[CmdletBinding()]
param(
    [string]$ExePath = ".\target\release\examples\smoke-run.exe",
    [int]$Port = 18080,
    [switch]$Keep
)

$ErrorActionPreference = "Stop"
$proxyUrl = "http://127.0.0.1:$Port"
# SOCKS5 受け口 (FR-P9) は同一ポート (先頭バイト sniff で振り分け)。
$socksProxy = "127.0.0.1:$Port"
# ログ分離 (FR-L): --log-dir <tmp> を渡すと、その配下に固定名で接続ログ
# (connections.jsonl) と動作ログ (events.jsonl) が分離出力される。
$logDir = Join-Path $env:TEMP "wnp-smoke-$Port-logs"
$connLog = Join-Path $logDir "connections.jsonl"
$eventLog = Join-Path $logDir "events.jsonl"
$outPath = Join-Path $env:TEMP "wnp-smoke-$Port.out"
$script:fail = 0

if (-not (Test-Path $ExePath)) {
    throw "exe が見つかりません: $ExePath  (先に: cargo build --release --example smoke-run)"
}
# foreground run は親ディレクトリを作成しない (create_parent=false) ため、log_dir を事前に用意する。
if (Test-Path $logDir) { Remove-Item $logDir -Recurse -Force }
New-Item -ItemType Directory -Path $logDir -Force | Out-Null

function Assert($label, $cond, $detail) {
    if ($cond) {
        Write-Host "  [PASS] $label" -ForegroundColor Green
    } else {
        Write-Host "  [FAIL] $label -- $detail" -ForegroundColor Red
        $script:fail++
    }
}

# curl を叩いて HTTP ステータス (またはプロキシ CONNECT 応答コード) と exit を返す。
function Invoke-Curl([string[]]$CurlArgs) {
    $out = & curl.exe @CurlArgs 2>&1
    return [pscustomobject]@{ Out = ($out -join "`n"); Exit = $LASTEXITCODE }
}

$sendCtrlC = Join-Path $PSScriptRoot "send-ctrlc.ps1"

Write-Host "== Launch proxy (mirrored, port $Port) ==" -ForegroundColor Cyan
$proc = Start-Process -FilePath $ExePath `
    -ArgumentList @("--network-mode", "mirrored", "--port", "$Port",
        "--log-dir", "$logDir", "--event-log-level", "debug") `
    -PassThru -RedirectStandardOutput $outPath -WindowStyle Hidden

# listen 待ち
$listening = $false
foreach ($i in 1..30) {
    if (Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue) { $listening = $true; break }
    Start-Sleep -Milliseconds 200
}
Assert "binds 127.0.0.1:$Port (SEC-5/AC-12)" $listening "listen しませんでした"
$bound = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
Assert "listen address is loopback, not 0.0.0.0" ($bound.LocalAddress -eq "127.0.0.1") "addr=$($bound.LocalAddress)"

try {
    Write-Host "== Drive flows ==" -ForegroundColor Cyan

    $r = Invoke-Curl @("-sS", "-x", $proxyUrl, "-o", "NUL", "-w", "%{http_code}", "https://example.com")
    Assert "HTTPS CONNECT success -> 200 (AC-1)" ($r.Out -eq "200" -and $r.Exit -eq 0) "out=$($r.Out) exit=$($r.Exit)"

    $r = Invoke-Curl @("-sS", "-x", $proxyUrl, "-o", "NUL", "https://example.com:22")
    Assert "disallowed port :22 -> 403 (SEC-6/AC-13)" ($r.Out -match "403") "out=$($r.Out)"

    $r = Invoke-Curl @("-sS", "-x", $proxyUrl, "-o", "NUL", "https://127.0.0.1:443")
    Assert "internal dest 127.0.0.1 -> 403 (SEC-7/AC-14)" ($r.Out -match "403") "out=$($r.Out)"

    # v2: 平文 HTTP は転送される (AC-9 v2)。CONNECT 以外でも 200 が返る。
    $r = Invoke-Curl @("-sS", "-x", $proxyUrl, "-o", "NUL", "-w", "%{http_code}", "http://example.com/")
    Assert "plain HTTP forwarded -> 200 (FR-P4/AC-9 v2)" ($r.Out -match "200") "out=$($r.Out)"

    # v2: 平文 HTTP にも宛先ポート制限が適用される (AC-13 v2)。
    $r = Invoke-Curl @("-sS", "-x", $proxyUrl, "-o", "NUL", "-w", "%{http_code}", "http://example.com:22/")
    Assert "plain HTTP disallowed port :22 -> 403 (AC-13 v2)" ($r.Out -match "403") "out=$($r.Out)"

    # FR-P9: SOCKS5 CONNECT は同一 listener の追加受け口 (socks5h = proxy 側で名前解決)。
    $r = Invoke-Curl @("-sS", "--socks5-hostname", $socksProxy, "-o", "NUL", "-w", "%{http_code}", "https://example.com")
    Assert "SOCKS5 CONNECT success -> 200 (FR-P9/AC-49)" ($r.Out -eq "200" -and $r.Exit -eq 0) "out=$($r.Out) exit=$($r.Exit)"

    # 許可外ポート / 内部宛先は SOCKS REP=0x02 (not allowed by ruleset) で拒否され、
    # curl は "cannot complete SOCKS5 connection ... (2)" で失敗する (AC-50)。
    $r = Invoke-Curl @("-sS", "--socks5-hostname", $socksProxy, "-o", "NUL", "https://example.com:22")
    Assert "SOCKS5 disallowed port :22 -> REP(2) (AC-50)" ($r.Exit -ne 0 -and $r.Out -match "SOCKS5" -and $r.Out -match "\(2\)") "out=$($r.Out) exit=$($r.Exit)"

    $r = Invoke-Curl @("-sS", "--socks5-hostname", $socksProxy, "-o", "NUL", "https://127.0.0.1:443")
    Assert "SOCKS5 internal dest -> REP(2) (AC-50)" ($r.Exit -ne 0 -and $r.Out -match "\(2\)") "out=$($r.Out) exit=$($r.Exit)"

    Write-Host "== Verify connection log (FR-L1/AC-4/AC-5/AC-41) ==" -ForegroundColor Cyan
    $conns = Get-Content $connLog | ForEach-Object { $_ | ConvertFrom-Json }
    # 接続ログは type=connection のみ (動作ログとの分離。AC-43)。
    $nonConn = $conns | Where-Object { $_.type -ne "connection" }
    Assert "connection log holds only type=connection (AC-43)" ($null -eq $nonConn) "found non-connection rows in conn log"
    $ok = $conns | Where-Object { $_.outcome -eq "ok" -and $_.dest -eq "example.com:443" }
    Assert "ok line with byte counts" ($ok -and $ok[0].bytes_down -gt 0) "no ok line / no bytes"
    # 接続ログの新フィールド type/conn_id/method (AC-41)。
    Assert "conn line has type/conn_id/method (AC-41)" `
        ($ok -and $ok[0].type -eq "connection" -and $null -ne $ok[0].conn_id -and $ok[0].method -eq "CONNECT") `
        "missing type/conn_id/method on CONNECT line"
    # ok 時は error フィールドを省略する (AC-41)。
    Assert "ok line omits error (AC-41)" ($ok -and $null -eq $ok[0].error) "error present on ok line"
    # v2: 平文 HTTP 転送の ok ログ (dest=example.com:80, method=HTTP, 上下バイトあり)。
    $okHttp = $conns | Where-Object { $_.outcome -eq "ok" -and $_.dest -eq "example.com:80" }
    Assert "plain HTTP ok line (example.com:80, method=HTTP)" `
        ($okHttp -and $okHttp[0].bytes_down -gt 0 -and $okHttp[0].method -eq "HTTP") "no http ok line / wrong method"
    $rejPort = $conns | Where-Object { $_.outcome -eq "rejected" -and $_.dest -eq "example.com:22" }
    Assert "rejected line for :22" ($null -ne $rejPort) "missing"
    $rejInt = $conns | Where-Object { $_.outcome -eq "rejected" -and $_.dest -eq "127.0.0.1:443" -and $_.method -eq "CONNECT" }
    Assert "rejected line for internal dest" ($null -ne $rejInt) "missing"
    # FR-P9: SOCKS5 の ok ログ (method=SOCKS5 / ua="-" / status=null。AC-49)。
    $okSocks = $conns | Where-Object { $_.outcome -eq "ok" -and $_.method -eq "SOCKS5" -and $_.dest -eq "example.com:443" }
    Assert "SOCKS5 ok line (method=SOCKS5, ua=-, status=null) (AC-49)" `
        ($okSocks -and $okSocks[0].bytes_down -gt 0 -and $okSocks[0].ua -eq "-" -and $null -eq $okSocks[0].status) `
        "no socks5 ok line / wrong fields"
    # FR-P9: SOCKS5 の拒否ログ (許可外ポート + 内部宛先の 2 件。reason=internal_dest_denied。AC-50)。
    $rejSocks = $conns | Where-Object { $_.outcome -eq "rejected" -and $_.method -eq "SOCKS5" -and $_.reason -eq "internal_dest_denied" }
    Assert "SOCKS5 rejected lines (internal_dest_denied x2) (AC-50)" (@($rejSocks).Count -ge 2) "found $(@($rejSocks).Count)"

    Write-Host "== Verify event log separation (FR-L8/AC-42/AC-43) ==" -ForegroundColor Cyan
    $events = Get-Content $eventLog | ForEach-Object { $_ | ConvertFrom-Json }
    # 動作ログは type=event のみ (接続ログとの分離。AC-43)。
    $nonEvent = $events | Where-Object { $_.type -ne "event" }
    Assert "event log holds only type=event (AC-43)" ($null -eq $nonEvent) "found non-event rows in event log"
    # info イベント (listener.bound) が出ること。
    Assert "event log has listener.bound (FR-L8)" `
        ($null -ne ($events | Where-Object { $_.event -eq "listener.bound" })) "no listener.bound event"
    # debug 粒度なので接続ごとの段階イベント (conn.accepted 〜 relay.closed) が出ること (AC-42)。
    Assert "debug stage events conn.accepted (AC-42)" `
        ($null -ne ($events | Where-Object { $_.event -eq "conn.accepted" })) "no conn.accepted (debug) event"
    Assert "debug stage events relay.closed (AC-42)" `
        ($null -ne ($events | Where-Object { $_.event -eq "relay.closed" })) "no relay.closed (debug) event"
    # 接続単位イベントは conn_id を持ち接続ログと突合できる (FR-L8)。
    $accepted = $events | Where-Object { $_.event -eq "conn.accepted" }
    Assert "conn.accepted carries conn_id (FR-L8)" ($accepted -and $null -ne $accepted[0].conn_id) "no conn_id on conn.accepted"

    Write-Host "== Graceful shutdown via Ctrl+C (FR-S3/AC-7) ==" -ForegroundColor Cyan
    # コンソール操作は使い捨て子プロセスに隔離 (自身のコンソールを壊さない)。
    $sender = Start-Process pwsh -PassThru -Wait -WindowStyle Hidden `
        -ArgumentList @("-NoProfile", "-File", "$sendCtrlC", "-TargetPid", "$($proc.Id)")
    if ($sender.ExitCode -eq 0) {
        if (-not $proc.WaitForExit(8000)) { Write-Host "  (proc still alive after Ctrl+C)" -ForegroundColor Yellow }
        Start-Sleep -Milliseconds 300
        # graceful shutdown は動作ログの listener.stopped (info) で確認する (新イベント名)。
        $evts = Get-Content $eventLog | ForEach-Object { $_ | ConvertFrom-Json } | Where-Object { $_.event }
        $stopped = $evts | Where-Object { $_.event -eq "listener.stopped" }
        Assert "logged 'listener.stopped' after Ctrl+C" ($null -ne $stopped) "no listener.stopped event (events: $($evts.event -join ','))"
    } else {
        Write-Host "  [SKIP] Ctrl+C 送信不可 (コンソールなし環境)。teardown は force kill。" -ForegroundColor Yellow
    }
}
finally {
    if (-not $Keep -and -not $proc.HasExited) {
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ""
if ($script:fail -eq 0) {
    Write-Host "SMOKE OK (conn: $connLog / event: $eventLog)" -ForegroundColor Green
    exit 0
} else {
    Write-Host "SMOKE FAILED: $($script:fail) assertion(s) (conn: $connLog / event: $eventLog)" -ForegroundColor Red
    exit 1
}
