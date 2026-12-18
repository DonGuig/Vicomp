@echo off
rem Builds and packages the Windows x64 installer. Runs on Windows.
rem
rem   package-windows.cmd              package the checkout this script sits in
rem   package-windows.cmd --via-copy   same, but build from a local copy of it
rem
rem --via-copy is for a checkout on a network share, which is how
rem package-windows-vm.sh calls it: building straight on the share is slow and
rem would fight the Mac over the same target folder.
setlocal
set "TARGET=x86_64-pc-windows-msvc"
for %%I in ("%~dp0..") do set "SRC=%%~fI"
set "OUT=%SRC%\target\%TARGET%\release"
set "WORK=%SRC%"
if /I "%~1"=="--via-copy" set "WORK=%LOCALAPPDATA%\vicomp-package"
rem Staged apart from the build output because CARGO_TARGET_DIR may point anywhere.
set "STAGE=%WORK%\target\package-windows"

where cargo-packager >nul 2>nul
if errorlevel 1 (
    echo error: cargo-packager is missing. Run: cargo install cargo-packager --locked --target %TARGET%
    exit /b 1
)
rem Checked up front, since cargo-packager only notices after the whole build.
for %%T in (ffmpeg mediainfo) do if not exist "%SRC%\app\vicomp\vendor\%%T\%%T-%TARGET%.exe" (
    echo error: app\vicomp\vendor\%%T\%%T-%TARGET%.exe is missing, see the README in that folder
    exit /b 1
)

if /I "%~1"=="--via-copy" (
    echo Syncing sources to %WORK%
    robocopy "%SRC%" "%WORK%" /MIR /XD target .git /XF *-apple-darwin .DS_Store /NFL /NDL /NJH /NJS /NP
    rem robocopy's exit code is a bitmask: below 8 is success.
    if errorlevel 8 exit /b 1
)

cd /d "%WORK%" || exit /b 1
cargo build --release -p vicomp --target %TARGET% || exit /b 1
rem Drop earlier installers so only the one built now gets copied out.
if exist "%STAGE%\*-setup.exe" del /q "%STAGE%\*-setup.exe"
cargo packager -p vicomp --release --target %TARGET% -f nsis -o "%STAGE%" || exit /b 1

if not exist "%OUT%" mkdir "%OUT%"
copy /y "%STAGE%\*-setup.exe" "%OUT%" || exit /b 1
