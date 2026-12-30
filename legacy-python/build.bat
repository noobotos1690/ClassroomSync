@echo off
setlocal
cd /d "%~dp0"
title Classroom Sync - building ClassroomSync.exe
echo.
echo  ================================================
echo   Classroom Sync  -  one-time build (2-4 minutes)
echo  ================================================
echo.

rem ---- close a running copy, or Windows locks the exe and the copy fails
taskkill /im ClassroomSync.exe /f >nul 2>&1

rem ---- find Python 3.10+ ------------------------------------------------
set "PY="
where py >nul 2>&1 && set "PY=py -3"
if not defined PY (
  where python >nul 2>&1 && set "PY=python"
)
if not defined PY goto :nopython
%PY% -c "import sys; sys.exit(0 if sys.version_info >= (3,10) else 1)" >nul 2>&1 || goto :nopython
%PY% -c "import tkinter" >nul 2>&1 || goto :notk

rem ---- private build environment ---------------------------------------
echo [1/3] Creating build environment...
if not exist ".build-venv\Scripts\python.exe" (
  %PY% -m venv .build-venv || goto :fail
)
set "VPY=.build-venv\Scripts\python.exe"

echo [2/3] Installing libraries...
"%VPY%" -m pip install --disable-pip-version-check -q --upgrade pip
"%VPY%" -m pip install --disable-pip-version-check -q -r requirements.txt pyinstaller || goto :fail

rem ---- bundle credentials.json if it sits next to this script ----------
set "EXTRA="
if exist "credentials.json" (
  echo       credentials.json found - it will be built into the app.
  set "EXTRA=--add-data credentials.json;."
)

echo [3/3] Building ClassroomSync.exe...
"%VPY%" -m PyInstaller --noconfirm --clean --onefile --windowed ^
  --name ClassroomSync --icon app.ico --add-data "app.ico;." %EXTRA% ^
  --collect-data googleapiclient --collect-data sv_ttk ^
  app.py >build.log 2>&1 || goto :buildfail

rem ---- put the exe on the Desktop (works with OneDrive Desktop too) ----
for /f "usebackq delims=" %%D in (`powershell -NoProfile -Command "[Environment]::GetFolderPath('Desktop')"`) do set "DESK=%%D"
copy /y "dist\ClassroomSync.exe" "%DESK%\ClassroomSync.exe" >nul || (
  echo  Could not replace the Desktop copy - is ClassroomSync still open?
  echo  The new build is here instead: %CD%\dist\ClassroomSync.exe
  pause
  exit /b 1
)

echo.
echo  DONE!  ClassroomSync.exe is on your Desktop:
echo     %DESK%\ClassroomSync.exe
echo  (a copy is also in the dist folder)
echo.
echo  If Windows SmartScreen warns on first launch: More info - Run anyway.
echo.
pause
start "" "%DESK%\ClassroomSync.exe"
exit /b 0

:nopython
echo  Python 3.10 or newer was not found.
echo  Install it (one command), then run build.bat again:
echo.
echo      winget install Python.Python.3.12
echo.
echo  or download it from python.org and tick "Add python.exe to PATH".
pause
exit /b 1

:notk
echo  Your Python has no tkinter. Re-run the Python installer, choose
echo  "Modify" and tick "tcl/tk and IDLE", then run build.bat again.
pause
exit /b 1

:buildfail
echo  Build failed. Last lines of build.log:
powershell -NoProfile -Command "Get-Content build.log -Tail 25"
:fail
echo.
echo  Something went wrong. Send build.log (or the text above) to Claude.
pause
exit /b 1
