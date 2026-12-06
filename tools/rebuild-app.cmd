@echo off
rem Rebuilds Kohlrausch Konfig (release) and writes the full output to work\build-log.txt
setlocal
cd /d "%~dp0..\src-tauri" || goto :fail
set "LOG=%~dp0..\work\build-log.txt"
echo Building Kohlrausch Konfig... (log: %LOG%)
echo === %date% %time% === > "%LOG%"

cargo tauri --version >> "%LOG%" 2>&1
if errorlevel 1 (
  echo cargo-tauri not found. Installing tauri-cli... >> "%LOG%"
  echo Installing tauri-cli first, this takes a few minutes...
  cargo install tauri-cli --version "^2" --locked >> "%LOG%" 2>&1 || goto :fail
)

echo --- cargo test --- >> "%LOG%"
cargo test --locked >> "%LOG%" 2>&1 || goto :fail

echo --- cargo tauri build --- >> "%LOG%"
cargo tauri build >> "%LOG%" 2>&1 || goto :fail

echo BUILD-OK >> "%LOG%"
echo.
echo Build finished: src-tauri\target\release\kohlrausch.exe
pause
exit /b 0

:fail
echo BUILD-FAILED >> "%LOG%"
echo.
echo Build failed. Tell Claude, it will read work\build-log.txt
pause
exit /b 1
