@echo off
chcp 65001 >nul
setlocal
echo SakuZu ダウンローダーを起動しています...

set "LOCAL_PS1=%~dp0install.ps1"
if exist "%LOCAL_PS1%" (
  powershell -NoProfile -ExecutionPolicy Bypass -File "%LOCAL_PS1%"
) else (
  powershell -NoProfile -ExecutionPolicy Bypass -Command "irm 'https://raw.githubusercontent.com/haideng117-cmd/SakuZu/feat/jww-support/packaging/installer/install.ps1' | iex"
)

echo.
pause
endlocal
