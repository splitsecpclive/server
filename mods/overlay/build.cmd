@echo off
setlocal
if not defined VSDEVCMD set "VSDEVCMD=D:\VS2026\Common7\Tools\VsDevCmd.bat"
call "%VSDEVCMD%" -arch=x86 -host_arch=x64 >nul
if errorlevel 1 exit /b 1
set HERE=%~dp0
set OUT=%HERE%build\x86
if not exist "%OUT%" mkdir "%OUT%"
cl /nologo /O2 /W4 /D_CRT_SECURE_NO_WARNINGS /LD "%HERE%overlay.c" /Fo:"%OUT%\\" /Fe:"%OUT%\overlay.dll"
if errorlevel 1 exit /b 1
cl /nologo /O2 /W4 /D_CRT_SECURE_NO_WARNINGS "%HERE%eject.c" /Fo:"%OUT%\\" /Fe:"%OUT%\eject.exe"
if errorlevel 1 exit /b 1
python "%HERE%make_data.py" "%OUT%"
if errorlevel 1 exit /b 1
dir /b "%OUT%"
