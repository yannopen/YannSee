# Window-size probe for YannSee (windowed / full-screen modes).
#
# Launches a COPY of yannsee.exe on one image, reads the window and client sizes after a few seconds,
# then stops that copy. Only processes whose executable is the given copy are ever stopped: the
# user's own instance is never touched (the test is cancelled if another YannSee is running, since
# the single-instance lock would hand the file over to it).
#
# Usage: copy yannsee.exe to a temporary folder (with its own config.toml, e.g. "windowed = true"),
# then:  .\probe_window.ps1 -Exe C:\tmp\yt\yannsee.exe -Image C:\tmp\yt\img\photo.png [-Trace C:\tmp\yt\trace.txt]
param(
    [Parameter(Mandatory)] [string]$Exe,
    [Parameter(Mandatory)] [string]$Image,
    [string]$Trace = "",
    [int]$WaitMs = 3000
)
$Exe = (Resolve-Path $Exe).Path
function Get-TestProcs { Get-CimInstance Win32_Process -Filter "Name='yannsee.exe'" | Where-Object { $_.ExecutablePath -eq $Exe } }
function Get-OtherProcs { Get-CimInstance Win32_Process -Filter "Name='yannsee.exe'" | Where-Object { $_.ExecutablePath -ne $Exe } }
if (Get-OtherProcs) { "Another YannSee is running: test cancelled"; exit 1 }
Get-TestProcs | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
Start-Sleep -Milliseconds 500

Add-Type @"
using System; using System.Runtime.InteropServices;
public class YannSeeProbe {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
}
"@
if ($Trace) { $env:YANNSEE_TRACE = $Trace }
$p = Start-Process -FilePath $Exe -ArgumentList "`"$Image`"" -PassThru
Start-Sleep -Milliseconds $WaitMs
$p.Refresh()
if ($p.HasExited) {
    "exited, code $($p.ExitCode)"
} else {
    $r = New-Object YannSeeProbe+RECT; $c = New-Object YannSeeProbe+RECT
    [void][YannSeeProbe]::GetWindowRect($p.MainWindowHandle, [ref]$r)
    [void][YannSeeProbe]::GetClientRect($p.MainWindowHandle, [ref]$c)
    "window ($($r.L),$($r.T))-($($r.R),$($r.B))  client $($c.R)x$($c.B)"
}
Get-TestProcs | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
