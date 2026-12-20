param(
  [Parameter(Mandatory = $true)][string]$Spool
)
# win-gui-helper.ps1 — 供 tests/gui-smoke.mjs 通过文件 spool RPC 调用的窗口/进程助手。
# 沙箱中 Node child_process 被 EPERM，故由 bash 启动本脚本；所有起停进程、枚举/关闭窗口都在这里完成。
$ErrorActionPreference = 'Stop'
$SPOOL = $Spool
New-Item -ItemType Directory -Force -Path $SPOOL | Out-Null
$script:procs = @{}

Add-Type @'
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public class GuiNative {
  public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumWindowsProc cb, IntPtr lParam);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr hWnd, EnumWindowsProc cb, IntPtr lParam);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr hWnd, StringBuilder sb, int max);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr hWnd, StringBuilder sb, int max);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
  [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);
  [DllImport("user32.dll")] static extern bool IsWindow(IntPtr hWnd);
  [DllImport("kernel32.dll")] static extern IntPtr CreateToolhelp32Snapshot(uint flags, uint pid);
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern bool Process32FirstW(IntPtr snap, ref PROCESSENTRY32W pe);
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern bool Process32NextW(IntPtr snap, ref PROCESSENTRY32W pe);
  [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);

  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct PROCESSENTRY32W {
    public uint dwSize;
    public uint cntUsage;
    public uint th32ProcessID;
    public IntPtr th32DefaultHeapID;
    public uint th32ModuleID;
    public uint cntThreads;
    public uint th32ParentProcessID;
    public int pcPriClassBase;
    public uint dwFlags;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)] public string szExeFile;
  }

  static string Text(IntPtr h, bool cls) {
    var sb = new StringBuilder(512);
    if (cls) GetClassName(h, sb, 512); else GetWindowText(h, sb, 512);
    return sb.ToString();
  }

  public static List<Dictionary<string, object>> Windows(uint[] pids, string[] titles, bool visibleOnly, bool all) {
    var res = new List<Dictionary<string, object>>();
    var pidSet = new HashSet<uint>();
    if (pids != null) foreach (var p in pids) pidSet.Add(p);
    var titleSet = new HashSet<string>();
    if (titles != null) foreach (var t in titles) if (t != null) titleSet.Add(t);
    EnumWindows((h, l) => {
      uint pid;
      GetWindowThreadProcessId(h, out pid);
      bool vis = IsWindowVisible(h);
      if (visibleOnly && !vis) return true;
      string t = Text(h, false);
      string c = Text(h, true);
      if (all || pidSet.Contains(pid) || titleSet.Contains(t)) {
        var d = new Dictionary<string, object>();
        d["hwnd"] = h.ToInt64();
        d["pid"] = (int)pid;
        d["title"] = t;
        d["cls"] = c;
        d["visible"] = vis;
        res.Add(d);
      }
      return true;
    }, IntPtr.Zero);
    return res;
  }

  public static Dictionary<string, object> ChildInfo(long hwnd) {
    var classes = new Dictionary<string, int>();
    var titles = new List<string>();
    int count = 0;
    EnumChildWindows(new IntPtr(hwnd), (h, l) => {
      count++;
      string c = Text(h, true);
      if (!classes.ContainsKey(c)) classes[c] = 0;
      classes[c] = classes[c] + 1;
      string t = Text(h, false);
      if (t.Length > 0 && titles.Count < 5) titles.Add(t);
      return true;
    }, IntPtr.Zero);
    var d = new Dictionary<string, object>();
    d["count"] = count;
    d["classes"] = classes;
    d["titles"] = titles;
    return d;
  }

  public static bool CloseWindow(long hwnd) {
    return PostMessageW(new IntPtr(hwnd), 0x0010, IntPtr.Zero, IntPtr.Zero);
  }

  public static bool WindowExists(long hwnd) {
    return IsWindow(new IntPtr(hwnd));
  }

  public static List<Dictionary<string, object>> Processes() {
    var res = new List<Dictionary<string, object>>();
    IntPtr snap = CreateToolhelp32Snapshot(0x2, 0);
    if (snap == new IntPtr(-1)) return res;
    try {
      var pe = new PROCESSENTRY32W();
      pe.dwSize = (uint)Marshal.SizeOf(typeof(PROCESSENTRY32W));
      if (Process32FirstW(snap, ref pe)) {
        do {
          var d = new Dictionary<string, object>();
          d["pid"] = (int)pe.th32ProcessID;
          d["ppid"] = (int)pe.th32ParentProcessID;
          d["name"] = pe.szExeFile == null ? "" : pe.szExeFile;
          res.Add(d);
        } while (Process32NextW(snap, ref pe));
      }
    } finally {
      CloseHandle(snap);
    }
    return res;
  }
}
'@

function Quote-Arg([string]$a) {
  if ($a.Length -eq 0) { return '""' }
  if ($a -notmatch '[\s"]') { return $a }
  $s = $a -replace '(\\*)"', '$1$1\"'
  $s = $s -replace '(\\+)$', '$1$1'
  return '"' + $s + '"'
}

function Invoke-Op($req) {
  $op = [string]$req.op
  switch ($op) {
    'ping' {
      return @{ ok = $true; pid = $PID; ps = $PSVersionTable.PSVersion.ToString() }
    }
    'start' {
      $outPath = [string]$req.stdout
      $errPath = [string]$req.stderr
      if ($outPath) { Remove-Item -LiteralPath $outPath -Force -ErrorAction SilentlyContinue }
      if ($errPath) { Remove-Item -LiteralPath $errPath -Force -ErrorAction SilentlyContinue }
      $parts = @()
      if ($null -ne $req.args) { foreach ($a in @($req.args)) { $parts += (Quote-Arg ([string]$a)) } }
      $argStr = $parts -join ' '
      $sp = @{
        FilePath = [string]$req.exe
        WorkingDirectory = [string]$req.cwd
        PassThru = $true
        WindowStyle = 'Hidden'
      }
      if ($argStr.Length -gt 0) { $sp.ArgumentList = $argStr }
      if ($outPath) { $sp.RedirectStandardOutput = $outPath }
      if ($errPath) { $sp.RedirectStandardError = $errPath }
      $proc = Start-Process @sp
      $script:procs[[string]$proc.Id] = $proc
      return @{ ok = $true; pid = [int]$proc.Id }
    }
    'compileMsedge' {
      $out = [string]$req.out
      $parent = Split-Path -Parent $out
      if ($parent) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
      $src = @'
using System;
using System.IO;
public class MsEdgeMarker {
  public static void Main(string[] args) {
    try {
      string marker = Environment.GetEnvironmentVariable("GUI_MSEDGE_MARKER");
      if (String.IsNullOrEmpty(marker)) marker = Path.Combine(Path.GetTempPath(), "msedge-called.txt");
      File.WriteAllText(marker, DateTime.Now.ToString("o") + Environment.NewLine + String.Join(" ", args));
    } catch {}
  }
}
'@
      try {
        if (Test-Path -LiteralPath $out) { Remove-Item -LiteralPath $out -Force }
        Add-Type -TypeDefinition $src -OutputAssembly $out -OutputType ConsoleApplication -ErrorAction Stop
        $fi = Get-Item -LiteralPath $out
        return @{ ok = $true; mode = 'marker'; size = [long]$fi.Length }
      } catch {
        $reason = $_.Exception.Message
        $srcExe = Join-Path $env:SystemRoot 'System32\whoami.exe'
        if (Test-Path -LiteralPath $srcExe) {
          Copy-Item -LiteralPath $srcExe -Destination $out -Force
          return @{ ok = $true; mode = 'fallback'; reason = $reason }
        }
        return @{ ok = $false; error = $reason }
      }
    }
    'windows' {
      $pids = [uint32[]]@()
      if ($null -ne $req.pids) { $pids = [uint32[]]@($req.pids | ForEach-Object { [uint32]$_ }) }
      $titles = [string[]]@()
      if ($null -ne $req.titles) { $titles = [string[]]@($req.titles | ForEach-Object { [string]$_ }) }
      $list = [GuiNative]::Windows($pids, $titles, [bool]$req.visibleOnly, [bool]$req.all)
      return @{ ok = $true; windows = $list }
    }
    'childInfo' {
      $info = [GuiNative]::ChildInfo([long]$req.hwnd)
      return @{ ok = $true; info = $info }
    }
    'closeWindow' {
      $posted = [GuiNative]::CloseWindow([long]$req.hwnd)
      return @{ ok = $true; posted = $posted }
    }
    'windowExists' {
      return @{ ok = $true; exists = [GuiNative]::WindowExists([long]$req.hwnd) }
    }
    'processes' {
      $list = [GuiNative]::Processes()
      return @{ ok = $true; processes = $list }
    }
    'alive' {
      $id = [int]$req.pid
      $gp = Get-Process -Id $id -ErrorAction SilentlyContinue
      return @{ ok = $true; pid = $id; alive = ($null -ne $gp) }
    }
    'procInfo' {
      $items = @()
      foreach ($p in @($req.pids)) {
        $id = [int]$p
        $it = @{ pid = $id; alive = $false; mainWindowHandle = 0; mainWindowTitle = '' }
        $gp = Get-Process -Id $id -ErrorAction SilentlyContinue
        if ($null -ne $gp) {
          $it.alive = $true
          try { $it.mainWindowHandle = [long]$gp.MainWindowHandle; $it.mainWindowTitle = [string]$gp.MainWindowTitle } catch {}
        }
        if ($script:procs.ContainsKey([string]$id)) {
          $sp = $script:procs[[string]$id]
          try { if ($sp.HasExited) { $it.exitCode = [int]$sp.ExitCode } } catch {}
        }
        $items += $it
      }
      return @{ ok = $true; items = $items }
    }
    'kill' {
      $killed = @()
      $errors = @()
      foreach ($p in @($req.pids)) {
        $id = [int]$p
        $gp = Get-Process -Id $id -ErrorAction SilentlyContinue
        if ($null -eq $gp) { continue }
        try {
          Stop-Process -Id $id -Force -ErrorAction Stop
          $killed += $id
        } catch {
          $errors += @{ pid = $id; error = $_.Exception.Message }
        }
      }
      return @{ ok = $true; killed = $killed; errors = $errors }
    }
    'integrity' {
      $exe = Join-Path $env:SystemRoot 'System32\whoami.exe'
      $raw = ''
      try { $raw = (& $exe /groups 2>&1 | Out-String) } catch { $raw = '' }
      $line = ''
      foreach ($l in ($raw -split "`r?`n")) { if ($l -match 'Mandatory Label') { $line = $l.Trim(); break } }
      $rid = $null
      if ($line -match 'S-1-16-(\d+)') { $rid = [int]$Matches[1] }
      $level = 'unknown'
      if ($line -match 'Untrusted Mandatory') { $level = 'untrusted' }
      elseif ($line -match 'Low Mandatory') { $level = 'low' }
      elseif ($line -match 'Medium Mandatory') { $level = 'medium' }
      elseif ($line -match 'High Mandatory') { $level = 'high' }
      elseif ($line -match 'System Mandatory') { $level = 'system' }
      $isLow = ($level -eq 'low' -or $level -eq 'untrusted' -or ($null -ne $rid -and $rid -lt 8192))
      return @{ ok = $true; level = $level; rid = $rid; isLow = $isLow; raw = $line; whoami = $exe }
    }
    'webviewCrashes' {
      $since = $null
      try { $since = [datetime]::Parse([string]$req.since) } catch { $since = (Get-Date).AddMinutes(-10) }
      $events = @()
      $warning = ''
      try {
        $evs = Get-WinEvent -FilterHashtable @{ LogName = 'Application'; Id = 1000, 1001; StartTime = $since } -ErrorAction Stop
        foreach ($e in @($evs)) {
          $m = ''
          try { $m = [string]$e.Message } catch {}
          if ($m -match 'msedge|WebView') {
            $events += @{ time = $e.TimeCreated.ToString('o'); id = [int]$e.Id; provider = [string]$e.ProviderName; message = $m.Substring(0, [Math]::Min(500, $m.Length)) }
          }
        }
      } catch {
        if ([string]$_.Exception.Message -notmatch 'No events were found') { $warning = [string]$_.Exception.Message }
      }
      return @{ ok = $true; since = $since.ToString('o'); events = $events; warning = $warning }
    }
    'shutdown' {
      return @{ ok = $true; bye = $true }
    }
    default {
      return @{ ok = $false; error = ('未知 op: ' + $op) }
    }
  }
}

$utf8 = New-Object System.Text.UTF8Encoding($false)
$running = $true
while ($running) {
  $files = @(Get-ChildItem -LiteralPath $SPOOL -Filter 'req-*.json' -ErrorAction SilentlyContinue | Sort-Object Name)
  foreach ($f in $files) {
    if (-not $f.Exists) { continue }
    $id = $f.BaseName.Substring(4)
    $raw = ''
    try { $raw = [System.IO.File]::ReadAllText($f.FullName, [System.Text.Encoding]::UTF8) } catch { continue }
    Remove-Item -LiteralPath $f.FullName -Force -ErrorAction SilentlyContinue
    $req = $null
    $res = $null
    try {
      $req = $raw | ConvertFrom-Json
      $res = Invoke-Op $req
    } catch {
      $res = @{ ok = $false; error = $_.Exception.Message }
      [Console]::Error.WriteLine('[helper] op failed: ' + $_.Exception.Message)
    }
    try {
      $json = $res | ConvertTo-Json -Depth 8 -Compress
      $tmp = Join-Path $SPOOL ('res-' + $id + '.tmp')
      $fin = Join-Path $SPOOL ('res-' + $id + '.json')
      [System.IO.File]::WriteAllText($tmp, $json, $utf8)
      Move-Item -LiteralPath $tmp -Destination $fin -Force
    } catch {
      [Console]::Error.WriteLine('[helper] write response failed: ' + $_.Exception.Message)
    }
    if ($null -ne $req -and [string]$req.op -eq 'shutdown') { $running = $false; break }
  }
  if ($running) { Start-Sleep -Milliseconds 40 }
}
