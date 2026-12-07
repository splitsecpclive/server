# Build the 32-bit telemetry logger and its loader.
#
# Uses the Visual Studio x86 toolchain through build.cmd; set VSDEVCMD to the
# VsDevCmd.bat path if it is not D:\VS2026\Common7\Tools\VsDevCmd.bat.
$ErrorActionPreference = 'Stop'

$here = Split-Path -Parent $MyInvocation.MyCommand.Path
& cmd /c "`"$here\build.cmd`""
if ($LASTEXITCODE -ne 0) { throw "build failed" }
Get-ChildItem (Join-Path $here 'build\x86') | Select-Object Name, Length
