# Assembles the Windows system webview core: the WebView2 core host plus its
# core.json, in one read-only directory. The engine is the installed WebView2
# Runtime (Evergreen), so the core holds only the host; core.json records the
# runtime version found now.
#   powershell -File assemble-core.ps1 <neutron-webview2-host.exe> <cores root>
# Prints the core directory.
param(
  [Parameter(Mandatory = $true)][string]$HostExe,
  [Parameter(Mandatory = $true)][string]$Root
)
$ErrorActionPreference = 'Stop'

# Where the WebView2 Runtime records its version (machine-wide, then per user).
$client = 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
$version = $null
foreach ($key in "HKLM:\SOFTWARE\WOW6432Node\$client", "HKLM:\SOFTWARE\$client", "HKCU:\Software\$client") {
  $pv = (Get-ItemProperty -Path $key -Name pv -ErrorAction SilentlyContinue).pv
  if ($pv -and $pv -ne '0.0.0.0') { $version = $pv; break }
}
if (-not $version) { throw 'The WebView2 Runtime is not installed' }

$core = Join-Path $Root "system-$version"
if (Test-Path $core) {
  Get-ChildItem -Path $core -Recurse -File | ForEach-Object { $_.IsReadOnly = $false }
  Remove-Item -Recurse -Force $core
}
New-Item -ItemType Directory -Force -Path $core | Out-Null
Copy-Item $HostExe (Join-Path $core 'neutron-webview2-host.exe')
# UTF-8 without a byte order mark; JSON readers reject a BOM.
[IO.File]::WriteAllText((Join-Path $core 'core.json'),
  "{ `"engine`": `"system`", `"version`": `"$version`", `"host`": `"neutron-webview2-host.exe`" }`n")
Get-ChildItem -Path $core -Recurse -File | ForEach-Object { $_.IsReadOnly = $true }
Write-Output $core
