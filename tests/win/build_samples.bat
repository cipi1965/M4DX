@echo off
rem SPDX-License-Identifier: LGPL-2.1-or-later
rem Build D3D12HelloTriangle, D3D12HelloTexture and MiniEngine ModelViewer (x64 Release, MSVC v145)
set W=D:\m4dx-work
set D=%W%\src\DirectX-Graphics-Samples
set MSB="C:\Program Files\Microsoft Visual Studio\18\Community\MSBuild\Current\Bin\MSBuild.exe"
set P=/m /v:minimal /p:Configuration=Release /p:Platform=x64 /p:PlatformToolset=v145 /p:WindowsTargetPlatformVersion=10.0.26100.0
for %%S in (HelloTriangle HelloTexture) do (
  %W%\toolchains\nuget\nuget.exe restore %D%\Samples\Desktop\D3D12HelloWorld\src\%%S\packages.config -PackagesDirectory %D%\Samples\Desktop\D3D12HelloWorld\src\packages -NonInteractive
  %MSB% %D%\Samples\Desktop\D3D12HelloWorld\src\%%S\D3D12%%S.vcxproj %P%
  echo %%S rc=%ERRORLEVEL%
)
cd /d %D%\MiniEngine\ModelViewer
%W%\toolchains\nuget\nuget.exe restore packages.config -PackagesDirectory ..\Packages -NonInteractive
%MSB% ModelViewer.vcxproj %P%
echo ModelViewer rc=%ERRORLEVEL%
