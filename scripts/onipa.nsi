; Onipa Router NSIS Windows Installer
; Build with: makensis scripts/onipa.nsi (requires target\release\onipa.exe or -DEXE_PATH=...)

!ifndef EXE_PATH
  !define EXE_PATH "..\target\release\onipa.exe"
!endif

!ifndef VERSION
  !define VERSION "1.0.0"
!endif

Name "Onipa Router ${VERSION}"
OutFile "..\onipa-setup-${VERSION}.exe"
InstallDir "$LOCALAPPDATA\Onipa"
RequestExecutionLevel user

Page directory
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Section "Onipa Router"
  SetOutPath "$INSTDIR\bin"
  File "/oname=onipa.exe" "${EXE_PATH}"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Add $INSTDIR\bin to user PATH via PowerShell to avoid truncating long PATH values
  nsExec::ExecToLog 'powershell -NoProfile -Command "$p = [Environment]::GetEnvironmentVariable(\"Path\", \"User\"); if (($p -split \";\") -notcontains \"$INSTDIR\bin\") { [Environment]::SetEnvironmentVariable(\"Path\", \"$p;$INSTDIR\bin\".TrimStart(\";\"), \"User\") }"'

  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\OnipaRouter" "DisplayName" "Onipa Router"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\OnipaRouter" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\OnipaRouter" "UninstallString" "$INSTDIR\uninstall.exe"
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\bin\onipa.exe"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR\bin"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\OnipaRouter"
SectionEnd
