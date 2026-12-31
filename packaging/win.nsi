; Self-extracting installer, built by packaging/win.sh (`make win`), which
; defines VERSION, BIN_DIR, ROOT and OUT.
;
; The target is the e200 toolchain's own folder, beside the
; vcan-rs programs. The uninstaller names each file it removes: neither part may
; ever delete a folder with something else in it.
;
; Silent install: setup.exe /S [/D=C:\some\folder]

Unicode true
SetCompressor /SOLID lzma
ManifestDPIAware true
!include LogicLib.nsh
!include MUI2.nsh

!define PROGRAM "devkit-mpc5744p-sil"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PROGRAM}"
!define SHORTCUT "$SMPROGRAMS\DEVKIT-MPC5744P SIL.lnk"

Name "DEVKIT-MPC5744P SIL ${VERSION}"
OutFile "${OUT}"
InstallDir "C:\e200-toolchain"
; Folders below C:\ are writable without elevation by default.
RequestExecutionLevel user

VIProductVersion "${VERSION}.0"
VIAddVersionKey ProductName "DEVKIT-MPC5744P SIL"
VIAddVersionKey ProductVersion "${VERSION}"
VIAddVersionKey FileVersion "${VERSION}"
VIAddVersionKey FileDescription "DEVKIT-MPC5744P SIL installer"
VIAddVersionKey LegalCopyright ""

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

!macro EachExample ACTION FOLDER
  !insertmacro ${ACTION} "${FOLDER}" "attach.toml"
  !insertmacro ${ACTION} "${FOLDER}" "calibration.toml"
  !insertmacro ${ACTION} "${FOLDER}" "full.toml"
  !insertmacro ${ACTION} "${FOLDER}" "read_h5.m"
  !insertmacro ${ACTION} "${FOLDER}" "read_h5.py"
  !insertmacro ${ACTION} "${FOLDER}" "record.toml"
  !insertmacro ${ACTION} "${FOLDER}" "screenshot.toml"
  !insertmacro ${ACTION} "${FOLDER}" "serve.toml"
  !insertmacro ${ACTION} "${FOLDER}" "two_boards.toml"
  !insertmacro ${ACTION} "${FOLDER}" "video.toml"
!macroend

!macro Pack FOLDER FILE
  File "${FOLDER}\${FILE}"
!macroend

!macro Remove FOLDER FILE
  Delete "${FOLDER}\${FILE}"
!macroend

; Windows locks a running program: change nothing until it is closed.
!macro RequireFree FILE
  ${Do}
    ${IfNot} ${FileExists} "${FILE}"
      ${ExitDo}
    ${EndIf}
    ClearErrors
    FileOpen $1 "${FILE}" a
    ${IfNot} ${Errors}
      FileClose $1
      ${ExitDo}
    ${EndIf}
    ${If} ${Cmd} `MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "${FILE} is running, or cannot be written. Close every board window, then choose Retry." /SD IDCANCEL IDCANCEL`
      SetErrorLevel 2
      Abort "${FILE} is in use. Nothing was changed."
    ${EndIf}
  ${Loop}
!macroend

Section "Install"
  !insertmacro RequireFree "$INSTDIR\bin\${PROGRAM}.exe"
  ClearErrors
  SetOutPath "$INSTDIR\bin"
  File "${BIN_DIR}\${PROGRAM}.exe"
  SetOutPath "$INSTDIR\share\${PROGRAM}"
  File "${ROOT}\README.md"
  SetOutPath "$INSTDIR\share\${PROGRAM}\examples"
  !insertmacro EachExample Pack "${ROOT}\examples"
  ; The demo, where the program and the examples look for it.
  SetOutPath "$INSTDIR\share\${PROGRAM}\Hello_World_FreeRTOS"
  File "${ROOT}\docs\wasm\programs\Hello_World_FreeRTOS.elf"
  WriteUninstaller "$INSTDIR\share\${PROGRAM}\uninstall.exe"
  ${If} ${Errors}
    SetErrorLevel 2
    Abort "Could not write to $INSTDIR. Check the permissions of the folder and try again."
  ${EndIf}

  SetOutPath "$INSTDIR\bin"
  CreateShortcut "${SHORTCUT}" "$INSTDIR\bin\${PROGRAM}.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "DEVKIT-MPC5744P SIL"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\bin\${PROGRAM}.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\share\${PROGRAM}\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\share\${PROGRAM}\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  ; The uninstaller is in share\<program>. Go up to the install folder.
  GetFullPathName $0 "$INSTDIR\..\.."
  !insertmacro RequireFree "$0\bin\${PROGRAM}.exe"
  SetOutPath "$TEMP"
  Delete "$0\bin\${PROGRAM}.exe"
  !insertmacro EachExample Remove "$0\share\${PROGRAM}\examples"
  Delete "$0\share\${PROGRAM}\Hello_World_FreeRTOS\Hello_World_FreeRTOS.elf"
  Delete "$0\share\${PROGRAM}\README.md"
  Delete "$0\share\${PROGRAM}\uninstall.exe"
  ; RMDir without /r removes a folder only when it is empty.
  RMDir "$0\share\${PROGRAM}\Hello_World_FreeRTOS"
  RMDir "$0\share\${PROGRAM}\examples"
  RMDir "$0\share\${PROGRAM}"
  RMDir "$0\share"
  RMDir "$0\bin"
  RMDir "$0"
  Delete "${SHORTCUT}"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd
