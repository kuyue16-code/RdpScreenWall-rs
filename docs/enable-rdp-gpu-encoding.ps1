param(
    [ValidateSet('On', 'Off')]
    [string]$Mode = 'On'
)

# 在被控端（远程桌面会话主机）以【管理员】运行。
# 本脚本由 enable-rdp-gpu-encoding.cmd 启动；也可手动运行：
#   powershell -ExecutionPolicy Bypass -File .\enable-rdp-gpu-encoding.ps1 -Mode Off
#
# 位置：HKLM\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services
# 值名已按本机官方 C:\Windows\PolicyDefinitions\TerminalServer.admx 核对。
#
# -Mode On（默认）开启 GPU 编码：延迟低、占用少，但 H.264 是有损压缩。
#   bEnumerateHWBeforeSW       = 1  -> 使用硬件图形适配器进行所有远程桌面服务会话
#   AVCHardwareEncodePreferred = 1  -> 为远程桌面连接启用 H.264/AVC 硬件编码
#   AVC444ModePreferred        = 1  -> 优先使用 AVC444
#
# -Mode Off 关闭 GPU 编码，改走无损位图（ClearCodec / progressive）：画质好，但由 CPU 解码。
#   bEnumerateHWBeforeSW       = 0
#   AVCHardwareEncodePreferred = 0
#   AVC444ModePreferred        = 0

$ErrorActionPreference = 'Stop'

# 再次确认管理员权限（cmd 已申请过；这里覆盖手动运行的情况）
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error '需要管理员权限。请右键「以管理员身份运行」，或直接双击 enable-rdp-gpu-encoding.cmd'
    exit 1
}

$key = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services'
if (-not (Test-Path $key)) { New-Item -Path $key -Force | Out-Null }

$value = if ($Mode -eq 'On') { 1 } else { 0 }
New-ItemProperty -Path $key -Name 'bEnumerateHWBeforeSW'       -Value $value -PropertyType DWord -Force | Out-Null
New-ItemProperty -Path $key -Name 'AVCHardwareEncodePreferred' -Value $value -PropertyType DWord -Force | Out-Null
New-ItemProperty -Path $key -Name 'AVC444ModePreferred'        -Value $value -PropertyType DWord -Force | Out-Null

Write-Host "已应用模式：$Mode（三项都写成 $value）"
Write-Host '当前策略值：'
Get-ItemProperty -Path $key |
    Select-Object bEnumerateHWBeforeSW, AVCHardwareEncodePreferred, AVC444ModePreferred |
    Format-List

Write-Host '正在刷新组策略...'
gpupdate /force | Out-Host

if ($Mode -eq 'On') {
    Write-Host '完成。请在本机【注销并重新登录】（或重启），然后从客户端重新连接。'
    Write-Host '验证方法：客户端悬停格子时，「硬解」应显示毫秒数，而不是「本秒无帧」。'
} else {
    Write-Host '完成。请在本机【注销并重新登录】（或重启），然后从客户端重新连接。'
    Write-Host '验证方法：客户端悬停格子时，「硬解」显示「本秒无帧」、「读回」是 --，画面走无损位图。'
}
