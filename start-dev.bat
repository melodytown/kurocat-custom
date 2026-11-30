@echo off
chcp 65001 >nul
title KuroCat dev
cd /d "%~dp0"

rem Rust toolchain is not on the system PATH
set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"

if not exist "node_modules" (
  echo [1/2] installing npm dependencies...
  call npm ci || goto :err
)

echo [2/2] starting KuroCat dev ^(Vite + Tauri, hot reload^)...
echo Close this window or press Ctrl+C to stop.
call npm run tauri:dev
goto :end

:err
echo.
echo Failed. Check the error output above.

:end
echo.
pause
