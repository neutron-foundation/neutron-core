# Real keyboard and mouse input on Windows, for tests/e2e/win-menu.mjs.
#   win-input.ps1 focus <window title>        brings the window to the front
#   win-input.ps1 keys <vk,vk,...>            presses the keys in order, releases them in reverse
#   win-input.ps1 clickmenu <title> <index>   clicks a top-level item of the window's menu bar
#   win-input.ps1 clickclient <title> <x> <y> clicks at a point of the window's client area, in pixels
#   win-input.ps1 shot <png path>             screenshots the primary screen
#   win-input.ps1 close <class> <title>       sends a window WM_CLOSE, as its close button does
#   win-input.ps1 sysmove <class> <title>     starts moving the window with the keyboard, as Alt+Space, Move does
#   win-input.ps1 movestate <class> <title>   prints "moving" while the window's thread runs the move loop, else "idle"
#   win-input.ps1 childtext <class> <title> <child class>  prints the text of the window's first child of that class
#   win-input.ps1 postkey <class> <title> <vk>  posts a key press and release to the window
#   win-input.ps1 consoles <seconds> <process>  watches for that long and prints "<visible console
#                                               windows at the start> <most seen> <most <process> processes seen>"
param([string]$Command, [string]$Arg1, [string]$Arg2, [string]$Arg3)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class NeutronInput {
  public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, int x, int y, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern IntPtr GetMenu(IntPtr h);
  [DllImport("user32.dll")] public static extern bool GetMenuItemRect(IntPtr h, IntPtr menu, uint item, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint msg, IntPtr w, IntPtr l);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowExW(IntPtr parent, IntPtr after, string cls, string title);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  public struct GUITHREADINFO { public int cbSize; public uint flags; public IntPtr active, focus, capture, menuOwner, moveSize, caret; public RECT caretRect; }
  [DllImport("user32.dll")] public static extern bool GetGUIThreadInfo(uint thread, ref GUITHREADINFO info);
  public struct POINT { public int X, Y; }
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, System.Text.StringBuilder s, int n);
}
'@
[NeutronInput]::SetProcessDPIAware() | Out-Null

function Find-Particle([string]$title) {
  $h = [NeutronInput]::FindWindowW('NeutronParticleWindow', $title)
  if ($h -eq [IntPtr]::Zero) { throw "no window titled $title" }
  $h
}

switch ($Command) {
  'focus' {
    $h = Find-Particle $Arg1
    if ([NeutronInput]::GetForegroundWindow() -ne $h) {
      [NeutronInput]::ShowWindow($h, 9) | Out-Null
      # Windows lets a process take the foreground right after a key press.
      # Not when the window is already in front: an Alt tap there opens its
      # menu bar, which then takes the next keys.
      [NeutronInput]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
      [NeutronInput]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
      [NeutronInput]::SetForegroundWindow($h) | Out-Null
    }
    Start-Sleep -Milliseconds 300
    if ([NeutronInput]::GetForegroundWindow() -ne $h) { throw 'the window did not come to the front' }
    'focused'
  }
  'keys' {
    $title = New-Object System.Text.StringBuilder 256
    [NeutronInput]::GetWindowTextW([NeutronInput]::GetForegroundWindow(), $title, 256) | Out-Null
    $keys = $Arg1.Split(',') | ForEach-Object { [byte][Convert]::ToInt32($_, 16) }
    foreach ($k in $keys) { [NeutronInput]::keybd_event($k, 0, 0, [UIntPtr]::Zero) }
    [array]::Reverse($keys)
    foreach ($k in $keys) { [NeutronInput]::keybd_event($k, 0, 2, [UIntPtr]::Zero) }
    "pressed in '$title'"
  }
  'clickmenu' {
    $h = Find-Particle $Arg1
    $r = New-Object NeutronInput+RECT
    if (-not [NeutronInput]::GetMenuItemRect($h, [NeutronInput]::GetMenu($h), [uint32]$Arg2, [ref]$r)) { throw 'no such menu bar item' }
    [NeutronInput]::SetCursorPos([int](($r.Left + $r.Right) / 2), [int](($r.Top + $r.Bottom) / 2)) | Out-Null
    Start-Sleep -Milliseconds 100
    [NeutronInput]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
    [NeutronInput]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    "clicked $($r.Left),$($r.Top)"
  }
  'clickclient' {
    $h = Find-Particle $Arg1
    $p = New-Object NeutronInput+POINT
    $xy = $Arg2.Split(',')
    $p.X = [int]$xy[0]; $p.Y = [int]$xy[1]
    [NeutronInput]::ClientToScreen($h, [ref]$p) | Out-Null
    [NeutronInput]::SetCursorPos($p.X, $p.Y) | Out-Null
    Start-Sleep -Milliseconds 100
    [NeutronInput]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
    [NeutronInput]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    "clicked $($p.X),$($p.Y)"
  }
  'shot' {
    $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
    $bmp.Save($Arg1, [System.Drawing.Imaging.ImageFormat]::Png)
    'saved'
  }
  'sysmove' {
    $h = [NeutronInput]::FindWindowW($Arg1, $Arg2)
    if ($h -eq [IntPtr]::Zero) { throw "no $Arg1 window titled $Arg2" }
    # WM_SYSCOMMAND, SC_MOVE
    [NeutronInput]::PostMessageW($h, 0x112, [IntPtr]0xF010, [IntPtr]::Zero) | Out-Null
    'posted'
  }
  'movestate' {
    $h = [NeutronInput]::FindWindowW($Arg1, $Arg2)
    if ($h -eq [IntPtr]::Zero) { throw "no $Arg1 window titled $Arg2" }
    $p = 0
    $thread = [NeutronInput]::GetWindowThreadProcessId($h, [ref]$p)
    $info = New-Object NeutronInput+GUITHREADINFO
    $info.cbSize = [System.Runtime.InteropServices.Marshal]::SizeOf($info)
    if (-not [NeutronInput]::GetGUIThreadInfo($thread, [ref]$info)) { throw 'GetGUIThreadInfo failed' }
    # GUI_INMOVESIZE
    if ($info.flags -band 2) { 'moving' } else { 'idle' }
  }
  'childtext' {
    $h = [NeutronInput]::FindWindowW($Arg1, $Arg2)
    if ($h -eq [IntPtr]::Zero) { throw "no $Arg1 window titled $Arg2" }
    $c = [NeutronInput]::FindWindowExW($h, [IntPtr]::Zero, $Arg3, [NullString]::Value)
    if ($c -eq [IntPtr]::Zero) { throw "no $Arg3 child" }
    $sb = New-Object System.Text.StringBuilder 512
    [NeutronInput]::GetWindowTextW($c, $sb, 512) | Out-Null
    $sb.ToString()
  }
  'postkey' {
    $h = [NeutronInput]::FindWindowW($Arg1, $Arg2)
    if ($h -eq [IntPtr]::Zero) { throw "no $Arg1 window titled $Arg2" }
    [NeutronInput]::PostMessageW($h, 0x100, [IntPtr][int]$Arg3, [IntPtr]::Zero) | Out-Null
    [NeutronInput]::PostMessageW($h, 0x101, [IntPtr][int]$Arg3, [IntPtr]::Zero) | Out-Null
    'posted'
  }
  'close' {
    $h = [NeutronInput]::FindWindowW($Arg1, $Arg2)
    if ($h -eq [IntPtr]::Zero) { throw "no $Arg1 window titled $Arg2" }
    [NeutronInput]::PostMessageW($h, 0x10, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
    'closed'
  }
  'consoles' {
    # Console windows: the classic host's and Windows Terminal's.
    function Count-Consoles {
      $n = 0
      foreach ($cls in 'ConsoleWindowClass', 'CASCADIA_HOSTING_WINDOW_CLASS') {
        $h = [IntPtr]::Zero
        while (($h = [NeutronInput]::FindWindowExW([IntPtr]::Zero, $h, $cls, [NullString]::Value)) -ne [IntPtr]::Zero) {
          if ([NeutronInput]::IsWindowVisible($h)) { $n++ }
        }
      }
      $n
    }
    $start = Count-Consoles
    $most = $start
    $procs = 0
    $end = (Get-Date).AddSeconds([double]$Arg1)
    while ((Get-Date) -lt $end) {
      $most = [Math]::Max($most, (Count-Consoles))
      $procs = [Math]::Max($procs, @(Get-Process -Name $Arg2 -ErrorAction SilentlyContinue).Count)
      Start-Sleep -Milliseconds 50
    }
    "$start $most $procs"
  }
  default { throw "unknown command $Command" }
}
