@echo off
setlocal
title dsh-web-launcher build
cd /d "%~dp0"

where node >nul 2>nul
if errorlevel 1 (
  echo [ERROR] Node.js 20+ is required, but "node" was not found in PATH.
  echo         Install Node.js from https://nodejs.org/ and run this file again.
  echo.
  pause
  exit /b 1
)

node scripts\build-release.mjs %*
set "EXITCODE=%ERRORLEVEL%"
echo.
if "%EXITCODE%"=="0" (
  echo [OK] Build finished.
) else (
  echo [FAILED] Build failed with exit code %EXITCODE%.
)
echo.
pause
exit /b %EXITCODE%
