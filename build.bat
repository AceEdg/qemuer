@echo off
setlocal
where cargo >nul 2>nul
if errorlevel 1 goto norust

cargo build --release
if errorlevel 1 goto fail

echo.
echo Build OK: target\release\qemu-gui.exe
pause
exit /b 0

:norust
echo [x] cargo not found. Install Rust first: https://rustup.rs
pause
exit /b 1

:fail
echo [x] Build failed. See the messages above.
pause
exit /b 1
