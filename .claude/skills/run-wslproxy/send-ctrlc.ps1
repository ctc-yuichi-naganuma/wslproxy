#requires -Version 7
<#
.SYNOPSIS
  指定 PID のコンソールに CTRL_C_EVENT を送る使い捨てヘルパ。
.DESCRIPTION
  AttachConsole / GenerateConsoleCtrlEvent は呼び出し元プロセスのコンソール
  ハンドルを壊すため、必ず別プロセス (このスクリプト) として起動し、送出後に
  そのまま終了させること。smoke.ps1 から Start-Process -Wait で呼ばれる。
  終了コード 0 = 送信成功、1 = 失敗。
#>
param([Parameter(Mandatory)][int]$TargetPid)

$src = @"
using System;
using System.Runtime.InteropServices;
public static class CtrlCSender {
  [DllImport("kernel32.dll")] static extern bool AttachConsole(uint pid);
  [DllImport("kernel32.dll")] static extern bool FreeConsole();
  [DllImport("kernel32.dll")] static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
  [DllImport("kernel32.dll")] static extern bool GenerateConsoleCtrlEvent(uint evt, uint group);
  public static bool Send(uint pid) {
    FreeConsole();
    if (!AttachConsole(pid)) return false;
    SetConsoleCtrlHandler(IntPtr.Zero, true); // このプロセスは無視
    bool ok = GenerateConsoleCtrlEvent(0, 0);  // CTRL_C_EVENT, group 0
    System.Threading.Thread.Sleep(300);
    return ok;
  }
}
"@
Add-Type -TypeDefinition $src | Out-Null
if ([CtrlCSender]::Send([uint32]$TargetPid)) { exit 0 } else { exit 1 }
