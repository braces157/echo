@echo off
rem Drop the folder or zip file of a trained model on this file, and Echo uses it from then on.
set "tool=%~dp0add-model.exe"
if not exist "%tool%" set "tool=%~dp0target\release\add-model.exe"
if not exist "%tool%" (
    echo Build Echo first: cargo build --release
    echo.
    pause
    exit /b 1
)
"%tool%" %*
echo.
pause
