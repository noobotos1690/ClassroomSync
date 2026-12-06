@echo off
setlocal
cd /d "%~dp0"
title Classroom Sync - building
echo.
echo  ================================================
echo   Classroom Sync  -  build (first time 5-10 min)
echo  ================================================
echo.

rem ---- close a running copy, or Windows locks the exe and the copy fails
taskkill /im ClassroomSync.exe /f >nul 2>&1

where cargo >nul 2>&1 || goto :norust

rem ---- build credentials.json into the exe if it sits next to this script
set "CLASSROOM_SYNC_BUNDLE="
if exist "credentials.json" (
  echo       credentials.json found - it will be built into the app.
  echo       Keep this exe and setup.exe to yourself.
  set "CLASSROOM_SYNC_BUNDLE=%CD%\credentials.json"
)

echo [1/3] Building ClassroomSync.exe...
cargo build --release -p classroom-sync-app >build.log 2>&1 || goto :buildfail

echo [2/3] Building the installer...
set "ISCC="
if exist "%ProgramFiles(x86)%\Inno Setup 6\ISCC.exe" set "ISCC=%ProgramFiles(x86)%\Inno Setup 6\ISCC.exe"
if not defined ISCC if exist "%ProgramFiles%\Inno Setup 6\ISCC.exe" set "ISCC=%ProgramFiles%\Inno Setup 6\ISCC.exe"
if not defined ISCC if exist "%LocalAppData%\Programs\Inno Setup 6\ISCC.exe" set "ISCC=%LocalAppData%\Programs\Inno Setup 6\ISCC.exe"
if defined ISCC (
  "%ISCC%" /Q "installer\ClassroomSync.iss" >>build.log 2>&1 || goto :buildfail
  echo       dist\ClassroomSync-Setup.exe
) else (
  echo       Inno Setup 6 not found - no installer this time.
  echo       To get one: winget install JRSoftware.InnoSetup, then run build.bat again.
)

echo [3/3] Copying ClassroomSync.exe to the Desktop...
for /f "usebackq delims=" %%D in (`powershell -NoProfile -Command "[Environment]::GetFolderPath('Desktop')"`) do set "DESK=%%D"
copy /y "target\release\ClassroomSync.exe" "%DESK%\ClassroomSync.exe" >nul || (
  echo.
  echo  COPY FAILED: could not replace %DESK%\ClassroomSync.exe
  echo  Is ClassroomSync still open? Close it and run build.bat again.
  echo  The new build is here instead: %CD%\target\release\ClassroomSync.exe
  pause
  exit /b 1
)

echo.
echo  DONE!
echo     App:        %DESK%\ClassroomSync.exe
if defined ISCC echo     Installer:  %CD%\dist\ClassroomSync-Setup.exe
echo.
echo  If Windows SmartScreen warns on first launch: More info - Run anyway.
echo.
pause
exit /b 0

:norust
echo  Rust was not found. Install it (one command), open a new terminal,
echo  then run build.bat again:
echo.
echo      winget install Rustlang.Rustup
echo.
pause
exit /b 1

:buildfail
echo  Build failed. Last lines of build.log:
powershell -NoProfile -Command "Get-Content build.log -Tail 25"
echo.
echo  Send build.log (or the text above) to Claude.
pause
exit /b 1
