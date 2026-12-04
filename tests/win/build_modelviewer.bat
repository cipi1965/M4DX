@echo off
rem SPDX-License-Identifier: LGPL-3.0-or-later
set W=D:\m4dx-work
if not exist %W%	oolchainscpkgcpkg.exe (
  git clone -q https://github.com/microsoft/vcpkg.git %W%\toolchains\vcpkg
  call %W%\toolchains\vcpkg\bootstrap-vcpkg.bat -disableMetrics
)
set VCPKG_ROOT=%W%\toolchains\vcpkg
cd /d %W%\src\DirectX-Graphics-Samples\MiniEngine\ModelViewer
"C:\Program Files\Microsoft Visual Studio\18\Community\MSBuild\Current\Bin\MSBuild.exe" ModelViewer.vcxproj /m /v:minimal /p:Configuration=Release /p:Platform=x64 /p:PlatformToolset=v145 /p:WindowsTargetPlatformVersion=10.0.26100.0
echo ModelViewer rc=%ERRORLEVEL%
