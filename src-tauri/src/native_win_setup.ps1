# Philium Windows test image setup. Runs once, inside a fresh unattended Windows install
# (C:\OEM\install.bat at first logon, elevated). Everything is resolved at run time: the newest
# Node LTS from nodejs.org and the newest Git for Windows release, for this machine's CPU.
# The runner itself and its token are never baked in; each lease attaches a small disc with
# them (a drive holding philium.lease), which start.cmd copies at logon.
# The outcome goes to Philium over the QEMU user network: 10.0.2.100:9 is forwarded to a file.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Start-Transcript -Path 'C:\OEM\setup.log' -Append | Out-Null
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Report([string]$line) {
  for ($i = 1; $i -le 10; $i++) {
    try {
      $c = New-Object Net.Sockets.TcpClient('10.0.2.100', 9)
      $w = New-Object IO.StreamWriter($c.GetStream())
      $w.Write("$line`n"); $w.Flush(); $c.Close(); return
    } catch { Start-Sleep -Seconds 3 }
  }
}

function Retry([string]$what, [scriptblock]$block) {
  for ($i = 1; $i -le 40; $i++) {
    try { return & $block } catch { Write-Host "$what failed (try $i): $_"; Start-Sleep -Seconds 15 }
  }
  throw "$what failed"
}

try {
  Report 'PHILIUM_SETUP_STARTED'
  $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }

  # Node: the newest LTS built for this CPU (the zip build; ARM64 has no MSI for every release).
  $index = Retry 'Node release list' { Invoke-RestMethod 'https://nodejs.org/dist/index.json' }
  $lts = $index | Where-Object { $_.lts -and ($_.files -contains "win-$arch-zip") } | Select-Object -First 1
  if (-not $lts) { throw "no Node LTS build for win-$arch" }
  $zip = Join-Path $env:TEMP 'node.zip'
  Retry 'Node download' { Invoke-WebRequest "https://nodejs.org/dist/$($lts.version)/node-$($lts.version)-win-$arch.zip" -OutFile $zip }
  New-Item -ItemType Directory -Force -Path 'C:\phl' | Out-Null
  Expand-Archive -Path $zip -DestinationPath 'C:\phl\node-unpack' -Force
  Move-Item -Path (Get-ChildItem 'C:\phl\node-unpack' -Directory | Select-Object -First 1).FullName -Destination 'C:\phl\node'
  Remove-Item -Recurse -Force 'C:\phl\node-unpack'
  if (-not (Test-Path 'C:\phl\node\node.exe')) { throw 'node.exe missing after unpack' }
  $mp = [Environment]::GetEnvironmentVariable('Path', 'Machine')
  [Environment]::SetEnvironmentVariable('Path', "$mp;C:\phl\node", 'Machine')

  # Git (native_checkout sends a git bundle): the newest Git for Windows release for this CPU.
  $rel = Retry 'Git release lookup' { Invoke-RestMethod 'https://api.github.com/repos/git-for-windows/git/releases/latest' -Headers @{ 'User-Agent' = 'philium' } }
  $want = if ($arch -eq 'arm64') { 'arm64' } else { '64-bit' }
  $asset = $rel.assets | Where-Object { $_.name -match "^Git-[\d.]+(\.\d+)?-$want\.exe$" } | Select-Object -First 1
  if (-not $asset) { throw "no Git for Windows installer for $want" }
  $exe = Join-Path $env:TEMP 'git.exe'
  Retry 'Git download' { Invoke-WebRequest $asset.browser_download_url -OutFile $exe }
  $p = Start-Process $exe -Wait -PassThru -ArgumentList '/VERYSILENT', '/NORESTART', '/NOCANCEL', '/SP-', '/SUPPRESSMSGBOXES'
  if ($p.ExitCode -ne 0) { throw "Git install exit $($p.ExitCode)" }

  # The runner starts at every logon, hidden, in the interactive session (it drives the GUI).
  # Each lease attaches a disc with this build's runner and its token hash; find it by its marker.
  @'
@echo off
setlocal enabledelayedexpansion
:wait
set "SRC="
for %%d in (D E F G H I J K L M N O P Q R S T U V W X Y Z) do if exist "%%d:\philium.lease" set "SRC=%%d:"
if not defined SRC (timeout /t 2 /nobreak >nul & goto wait)
copy /y "!SRC!\runner.mjs" "C:\phl\runner.mjs" >nul
copy /y "!SRC!\runner.json" "C:\phl\runner.json" >nul
:run
"C:\phl\node\node.exe" "C:\phl\runner.mjs" serve >> "C:\phl\runner.log" 2>&1
timeout /t 3 /nobreak >nul
goto run
'@ | Set-Content -Encoding ascii 'C:\phl\start.cmd'
  'CreateObject("WScript.Shell").Run "cmd.exe /d /c C:\phl\start.cmd", 0, False' | Set-Content -Encoding ascii 'C:\phl\start.vbs'
  $action = New-ScheduledTaskAction -Execute 'wscript.exe' -Argument '//B //NoLogo C:\phl\start.vbs'
  $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
  $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Highest
  $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
  Register-ScheduledTask -TaskName 'PhiliumRunner' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null

  # Philium reaches the runner through QEMU's loopback-only port forward.
  New-NetFirewallRule -DisplayName 'Philium runner' -Direction Inbound -Action Allow -Protocol TCP -LocalPort 7381 -Profile Any | Out-Null

  # A test desktop that stays awake and unlocked, without updates or pop-ups mid-test.
  powercfg /change monitor-timeout-ac 0; powercfg /change standby-timeout-ac 0; powercfg /hibernate off
  reg add 'HKCU\Control Panel\Desktop' /v ScreenSaveActive /t REG_SZ /d 0 /f | Out-Null
  reg add 'HKLM\SOFTWARE\Policies\Microsoft\Windows\Personalization' /v NoLockScreen /t REG_DWORD /d 1 /f | Out-Null
  reg add 'HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' /v InactivityTimeoutSecs /t REG_DWORD /d 0 /f | Out-Null
  reg add 'HKLM\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' /v NoAutoUpdate /t REG_DWORD /d 1 /f | Out-Null
  reg add 'HKCU\Software\Microsoft\Windows\CurrentVersion\PushNotifications' /v ToastEnabled /t REG_DWORD /d 0 /f | Out-Null
  Set-Service wuauserv -StartupType Disabled -ErrorAction SilentlyContinue
  Stop-Service wuauserv -Force -ErrorAction SilentlyContinue

  Report "PHILIUM_SETUP_OK node $($lts.version); git $($rel.tag_name)"
  Stop-Transcript | Out-Null
  shutdown.exe /s /t 5 /f
} catch {
  $msg = "$_" -replace "[`r`n]+", ' '
  Report "PHILIUM_SETUP_FAILED $msg"
  Stop-Transcript | Out-Null
  throw
}
