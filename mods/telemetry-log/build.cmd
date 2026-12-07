@echo off
setlocal
if not defined VSDEVCMD set "VSDEVCMD=D:\VS2026\Common7\Tools\VsDevCmd.bat"
call "%VSDEVCMD%" -arch=x86 -host_arch=x64 >nul
if errorlevel 1 exit /b 1
set HERE=%~dp0
set OUT=%HERE%build\x86
if not exist "%OUT%" mkdir "%OUT%"
cl /nologo /O2 /W4 /D_CRT_SECURE_NO_WARNINGS /LD "%HERE%logdll.c" /Fo:"%OUT%\\" /Fe:"%OUT%\telemetry-log.dll" /link ws2_32.lib
if errorlevel 1 exit /b 1
cl /nologo /O2 /W4 "%HERE%inject.c" /Fo:"%OUT%\\" /Fe:"%OUT%\inject.exe"
if errorlevel 1 exit /b 1
cl /nologo /O2 /W4 "%HERE%inject_pid.c" /Fo:"%OUT%\\" /Fe:"%OUT%\inject_pid.exe"
if errorlevel 1 exit /b 1
cl /nologo /O2 /W4 "%HERE%testapp.c" /Fo:"%OUT%\\" /Fe:"%OUT%\testapp.exe"
if errorlevel 1 exit /b 1
dir /b "%OUT%"
