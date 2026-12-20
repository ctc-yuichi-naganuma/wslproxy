#requires -Version 7
<#
.SYNOPSIS
  長寿命 CONNECT トンネルのスモークドライバ。

.DESCRIPTION
  ローカルの TCP エコーサーバを使い、以下を検証する。

    A. バイナリ双方向中継      : 0x00..0xFF を往復させ完全一致 (TLS/WebSocket 中身非依存)
    B. アイドルリセット(生存)  : connect_idle_timeout_ms より短い間隔で keepalive を
                                 流し続ける限りトンネルが切れない
    C. アイドル超過(切断)      : 無通信が connect_idle_timeout_ms を超えると切断される
    D. JSONL ログ              : dest=127.0.0.1:<echo> の ok 行に上下バイトが載る

  外部サービスには接続しない。

  内部宛先フィルタ (127.0.0.1 を既定拒否) と宛先ポート制限を越えるため、
  一時 config.toml に allow_private_dest_cidrs=["127.0.0.0/8"] と
  allow_dest_ports に代替ポートを足して起動する。

.PARAMETER ExePath
  プロキシ exe のパス。既定は検証専用 runner .\target\release\examples\smoke-run.exe
  (cargo build --release --example smoke-run で生成。CLI run と同一の lib 経路。配布物外)。

.PARAMETER Port
  proxy listen ポート。既定 18081 (smoke.ps1 の 18080 と衝突させない)。

.PARAMETER EchoPort
  ローカルエコーサーバのポート。既定 19443。

.PARAMETER IdleMs
  検証用 connect_idle_timeout_ms。既定 1500 (テストを速くするため小さく)。

.PARAMETER Keep
  指定するとテスト後も proxy / エコーサーバを残す (手動デバッグ用)。

.EXAMPLE
  pwsh -File .\.claude\skills\run-wslproxy\smoke-ssm-tunnel.ps1
#>
[CmdletBinding()]
param(
    [string]$ExePath = ".\target\release\examples\smoke-run.exe",
    [int]$Port = 18081,
    [int]$EchoPort = 19443,
    [int]$IdleMs = 1500,
    [switch]$Keep
)

$ErrorActionPreference = "Stop"
# ログ出力先フォルダ。配下に固定名 connections.jsonl / events.jsonl が出る。
$logDir = Join-Path $env:TEMP "wnp-ssm-$Port-logs"
$connLog = Join-Path $logDir "connections.jsonl"
$outPath = Join-Path $env:TEMP "wnp-ssm-$Port.out"
$cfgPath = Join-Path $env:TEMP "wnp-ssm-$Port.toml"
$script:fail = 0

if (-not (Test-Path $ExePath)) {
    throw "exe が見つかりません: $ExePath  (先に: cargo build --release --example smoke-run)"
}
if (Test-Path $cfgPath) { Remove-Item $cfgPath -Force }
# foreground run は親ディレクトリを作成しない (create_parent=false) ため事前に用意する。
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

# --- proxy へ CONNECT し、200 まで進めたトンネル (TcpClient) を返す ---
function New-Tunnel([int]$ProxyPort, [string]$DestHost, [int]$DestPort) {
    $cli = [System.Net.Sockets.TcpClient]::new()
    $cli.Connect("127.0.0.1", $ProxyPort)
    $ns = $cli.GetStream()
    $ns.ReadTimeout = 5000
    $ns.WriteTimeout = 5000
    $req = "CONNECT ${DestHost}:${DestPort} HTTP/1.1`r`nHost: ${DestHost}:${DestPort}`r`n`r`n"
    $rb = [System.Text.Encoding]::ASCII.GetBytes($req)
    $ns.Write($rb, 0, $rb.Length); $ns.Flush()
    # 応答ヘッダを \r\n\r\n まで読む。
    $sb = [System.Text.StringBuilder]::new()
    $one = New-Object byte[] 1
    while ($true) {
        $n = $ns.Read($one, 0, 1)
        if ($n -le 0) { break }
        [void]$sb.Append([char]$one[0])
        if ($sb.ToString().EndsWith("`r`n`r`n")) { break }
    }
    return [pscustomobject]@{ Client = $cli; Stream = $ns; Response = $sb.ToString() }
}

# --- stream から正確に Count バイト読む (EOF/timeout は null を返す) ---
function Read-Exact($Stream, [int]$Count) {
    $buf = New-Object byte[] $Count
    $got = 0
    try {
        while ($got -lt $Count) {
            $n = $Stream.Read($buf, $got, $Count - $got)
            if ($n -le 0) { return $null }   # EOF
            $got += $n
        }
    } catch { return $null }                  # ReadTimeout
    return $buf
}

# --- ローカル長寿命 TCP エコーサーバ ---
# Start-Job は子プロセスが背景タスクの stdout パイプを保持し続け完了検知を妨げる
# ため使わない。独立 pwsh プロセス (stdout はファイルへ) として起動し PID で kill する。
Write-Host "== Launch local echo endpoint (port $EchoPort) ==" -ForegroundColor Cyan
$echoSrv = Join-Path $env:TEMP "wnp-ssm-echo-$EchoPort.ps1"
$echoOut = Join-Path $env:TEMP "wnp-ssm-echo-$EchoPort.out"
@'
param([int]$Port)
$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, $Port)
$listener.Start()
while ($true) {
    $c = $listener.AcceptTcpClient()
    $s = $c.GetStream()
    $buf = New-Object byte[] 65536
    try { while ($true) { $n = $s.Read($buf, 0, $buf.Length); if ($n -le 0) { break }; $s.Write($buf, 0, $n); $s.Flush() } } catch {}
    $c.Close()
}
'@ | Set-Content -Path $echoSrv -Encoding utf8
$echoProc = Start-Process pwsh `
    -ArgumentList @("-NoProfile", "-File", "$echoSrv", "-Port", "$EchoPort") `
    -PassThru -WindowStyle Hidden -RedirectStandardOutput $echoOut

$echoUp = $false
foreach ($i in 1..50) {
    if (Get-NetTCPConnection -LocalPort $EchoPort -State Listen -ErrorAction SilentlyContinue) { $echoUp = $true; break }
    Start-Sleep -Milliseconds 200
}
Assert "echo endpoint listening on 127.0.0.1:$EchoPort" $echoUp "エコーサーバが listen しませんでした"

# --- 一時 config: loopback 宛先を除外許可 + 代替ポート許可 + 短いアイドル ---
@"
network_mode = "mirrored"
port = $Port
allow_dest_ports = [443, $EchoPort]
allow_private_dest_cidrs = ["127.0.0.0/8"]
connect_idle_timeout_ms = $IdleMs
log_dir = "$($logDir -replace '\\','\\')"
"@ | Set-Content -Path $cfgPath -Encoding utf8

Write-Host "== Launch proxy (mirrored, port $Port, idle=${IdleMs}ms) ==" -ForegroundColor Cyan
$proc = Start-Process -FilePath $ExePath `
    -ArgumentList @("--config", "$cfgPath") `
    -PassThru -RedirectStandardOutput $outPath -WindowStyle Hidden

$listening = $false
foreach ($i in 1..30) {
    if (Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue) { $listening = $true; break }
    Start-Sleep -Milliseconds 200
}
Assert "proxy binds 127.0.0.1:$Port" $listening "listen しませんでした"

try {
    # === A. バイナリ双方向中継 (中身非依存) ===
    Write-Host "== A. Binary bidirectional relay (protocol-agnostic) ==" -ForegroundColor Cyan
    $t = New-Tunnel $Port "127.0.0.1" $EchoPort
    Assert "CONNECT 127.0.0.1:$EchoPort -> 200 Established" ($t.Response -match "200") "resp=$($t.Response.Trim())"

    $payload = New-Object byte[] 256
    for ($b = 0; $b -lt 256; $b++) { $payload[$b] = [byte]$b }   # 0x00..0xFF
    $t.Stream.Write($payload, 0, 256); $t.Stream.Flush()
    $echoed = Read-Exact $t.Stream 256
    $match = $false
    if ($null -ne $echoed) { $match = -not (Compare-Object $payload $echoed) }
    Assert "256-byte binary payload echoed byte-for-byte" $match "echo mismatch / null"

    # === B. アイドルリセット: keepalive を流し続ける限り切れない ===
    Write-Host "== B. Idle reset keeps long-lived tunnel alive (SSM heartbeat) ==" -ForegroundColor Cyan
    # idle より十分短い間隔で 1 バイト keepalive を、idle の数倍の時間まわす。
    $interval = [int]($IdleMs * 0.4)
    $rounds = 10                      # 総経過 ~= interval*10 >> IdleMs
    $alive = $true
    $kb = New-Object byte[] 1
    for ($r = 0; $r -lt $rounds -and $alive; $r++) {
        $kb[0] = [byte]($r % 256)
        try { $t.Stream.Write($kb, 0, 1); $t.Stream.Flush() } catch { $alive = $false; break }
        $back = Read-Exact $t.Stream 1
        if ($null -eq $back -or $back[0] -ne $kb[0]) { $alive = $false; break }
        Start-Sleep -Milliseconds $interval
    }
    $totalMs = $interval * $rounds
    Assert "tunnel survived ${totalMs}ms (> idle ${IdleMs}ms) with periodic keepalive" $alive "tunnel cut despite traffic"
    $t.Client.Close()

    # === C. アイドル超過で切断される ===
    Write-Host "== C. Idle timeout cuts a silent tunnel ==" -ForegroundColor Cyan
    $t2 = New-Tunnel $Port "127.0.0.1" $EchoPort
    Assert "CONNECT (silent tunnel) -> 200" ($t2.Response -match "200") "resp=$($t2.Response.Trim())"
    Start-Sleep -Milliseconds ([int]($IdleMs * 2 + 500))   # 無通信で idle を超過させる
    # proxy が切断していれば Read は EOF(0) を返す。生きていれば ReadTimeout で null。
    $t2.Stream.ReadTimeout = 2000
    $probe = Read-Exact $t2.Stream 1
    Assert "silent tunnel closed after idle (EOF on read)" ($null -eq $probe) "tunnel still readable -> not cut"
    $t2.Client.Close()

    # === D. JSONL ログ ===
    Write-Host "== D. Verify JSONL log ==" -ForegroundColor Cyan
    Start-Sleep -Milliseconds 300
    $lines = Get-Content $connLog | ForEach-Object { $_ | ConvertFrom-Json }
    $ok = $lines | Where-Object { $_.outcome -eq "ok" -and $_.dest -eq "127.0.0.1:$EchoPort" }
    Assert "ok line for 127.0.0.1:$EchoPort with byte counts" `
        ($ok -and ($ok | Where-Object { $_.bytes_up -gt 0 -and $_.bytes_down -gt 0 })) `
        "no ok line with up/down bytes"
}
finally {
    if (-not $Keep) {
        if (-not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
        if ($echoProc -and -not $echoProc.HasExited) { Stop-Process -Id $echoProc.Id -Force -ErrorAction SilentlyContinue }
    } else {
        Write-Host "(-Keep) proxy pid=$($proc.Id), echo pid=$($echoProc.Id), config=$cfgPath" -ForegroundColor Yellow
    }
}

Write-Host ""
if ($script:fail -eq 0) {
    Write-Host "SSM TUNNEL SMOKE OK (log: $connLog)" -ForegroundColor Green
    exit 0
} else {
    Write-Host "SSM TUNNEL SMOKE FAILED: $($script:fail) assertion(s) (log: $connLog)" -ForegroundColor Red
    exit 1
}
