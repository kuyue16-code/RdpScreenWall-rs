@echo off
setlocal

rem 双击即可运行：自动申请管理员权限，并绕过执行策略限制。
rem 请把本 .cmd 和 .ps1 放在同一个目录（例如桌面）。
rem
rem 也可以带参数直接运行（不弹菜单）：
rem   enable-rdp-gpu-encoding.cmd on    开启 GPU 编码（H.264 硬件编码）
rem   enable-rdp-gpu-encoding.cmd off   关闭 GPU 编码，改走无损位图

set "MODE=%~1"
if /i "%MODE%"=="on"  goto run
if /i "%MODE%"=="off" goto run
set "MODE="

echo 请选择要应用的模式：
echo   1 = 开启 GPU 编码（H.264 硬件编码 · 延迟低、占用少 · 画质有损）
echo   2 = 关闭 GPU 编码，改走无损位图（画质好 · 由 CPU 解码、占用高）
set /p "CHOICE=输入 1 或 2 后回车："
if "%CHOICE%"=="2" (set "MODE=Off") else (set "MODE=On")

:run
if /i "%MODE%"=="off" (set "MODE=Off") else (set "MODE=On")

net session >nul 2>&1
if not "%errorlevel%"=="0" (
  echo 正在申请管理员权限...
  powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs -ArgumentList '%MODE%'"
  exit /b
)

cd /d "%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0enable-rdp-gpu-encoding.ps1" -Mode %MODE%

echo.
echo ============================================================
echo 完成。请在本机注销后重新登录（或重启），再从客户端重连。
echo ============================================================
pause