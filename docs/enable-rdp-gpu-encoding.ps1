# Run as Administrator on the REMOTE PC (the RDP session host).
# This script is launched by enable-rdp-gpu-encoding.cmd (double-click),
# or manually: powershell -ExecutionPolicy Bypass -File .\enable-rdp-gpu-encoding.ps1
#
# Enables (registry values verified against local C:\Windows\PolicyDefinitions\TerminalServer.admx):
#   bEnumerateHWBeforeSW       = 1  -> Use hardware graphics adapters for all RDS sessions
#   AVCHardwareEncodePreferred = 1  -> H.264/AVC hardware encoding for Remote Desktop
#   AVC444ModePreferred        = 1  -> prefer AVC444
# All under HKLM\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services

$ErrorActionPreference = 'Stop'

# Re-check elevation (the .cmd already requests it; this covers manual runs).
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Administrator rights required. Right-click -> Run as Administrator, or just double-click enable-rdp-gpu-encoding.cmd"
    exit 1
}

$key = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services'
if (-not (Test-Path $key)) { New-Item -Path $key -Force | Out-Null }

New-ItemProperty -Path $key -Name 'bEnumerateHWBeforeSW'       -Value 1 -PropertyType DWord -Force | Out-Null
New-ItemProperty -Path $key -Name 'AVCHardwareEncodePreferred' -Value 1 -PropertyType DWord -Force | Out-Null
New-ItemProperty -Path $key -Name 'AVC444ModePreferred'        -Value 1 -PropertyType DWord -Force | Out-Null

Write-Host 'Policy values now:'
Get-ItemProperty -Path $key |
    Select-Object bEnumerateHWBeforeSW, AVCHardwareEncodePreferred, AVC444ModePreferred |
    Format-List

gpupdate /force | Out-Host

Write-Host 'Done. LOG OFF and LOG ON again (or reboot), then reconnect from the client.'
Write-Host 'Verify on client: hover a tile - "hard decode" should show milliseconds, not "no frame this second".'
