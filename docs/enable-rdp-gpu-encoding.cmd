@echo off
setlocal

rem 双击即可运行：自动申请管理员权限，并绕过执行策略限制。
rem 请把本 .cmd 和 .ps1 放在同一个目录（例如桌面）。

net session >nul 2>&1
if not "%errorlevel%"=="0" (
  echo 正在申请管理员权限...
  powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
  exit /b
)

cd /d "%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0enable-rdp-gpu-encoding.ps1"

echo.
echo ============================================================
echo 完成。请在本机注销后重新登录（或重启），再从客户端重连。
echo ============================================================
pause
