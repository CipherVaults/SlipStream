; SlipStream Per-User Windows Installer (NSIS 3 Unicode)
Unicode true

!ifndef VERSION
  !define VERSION "4.2.0"
!endif
!ifndef STAGE_DIR
  !error "STAGE_DIR must be defined (/DSTAGE_DIR=path)"
!endif
!ifndef OUTFILE
  !error "OUTFILE must be defined (/DOUTFILE=path)"
!endif

!include "MUI2.nsh"
!include "FileFunc.nsh"

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "SlipStream"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "SlipStream Setup"
VIAddVersionKey "CompanyName" "CipherVaults"
VIAddVersionKey "LegalCopyright" "Mohamed Sayed"

Name "SlipStream ${VERSION}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\SlipStream"
InstallDirRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "InstallLocation"
RequestExecutionLevel user
ShowInstDetails nevershow
ShowUnInstDetails nevershow
SetCompressor /SOLID lzma

!define MUI_ICON "..\icons\icon.ico"
!define MUI_UNICON "..\icons\icon.ico"
!define MUI_ABORTWARNING

; Modern UI pages
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\SlipStream.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch SlipStream"
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Var IsUpdateMode
Var ShouldRelaunch
Var PurgeData

Function .onInit
  StrCpy $IsUpdateMode "0"
  StrCpy $ShouldRelaunch "0"
  ${GetParameters} $R0

  ClearErrors
  ${GetOptions} $R0 "/UPDATE" $R1
  ${IfNot} ${Errors}
  ${AndIf} $R1 == ""
    StrCpy $IsUpdateMode "1"
  ${EndIf}

  ClearErrors
  ${GetOptions} $R0 "/P" $R2
  ${IfNot} ${Errors}
  ${AndIf} $R2 == ""
    SetSilent silent
  ${EndIf}

  ClearErrors
  ${GetOptions} $R0 "/R" $R3
  ${IfNot} ${Errors}
  ${AndIf} $R3 == ""
    StrCpy $ShouldRelaunch "1"
  ${EndIf}

  ${If} $INSTDIR == ""
    StrCpy $INSTDIR "$LOCALAPPDATA\SlipStream"
  ${EndIf}
FunctionEnd

!macro Maintenance action
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File /oname=installer-maintenance.ps1 "installer-maintenance.ps1"
  SetOutPath "$TEMP"
  StrCpy $1 $INSTDIR
  System::Call 'Kernel32::SetEnvironmentVariableW(w "SLIPSTREAM_INSTDIR", w r1) i.r0'
  ${If} $0 == 0
    ReadEnvStr $2 SLIPSTREAM_INSTALLER_LOG
    ${If} $2 != ""
      FileOpen $3 $2 a
      ${IfNot} ${Errors}
        FileSeek $3 0 END
        FileWrite $3 "Maintenance ${action}: SetEnvironmentVariableW failed$\r$\n"
        FileClose $3
      ${EndIf}
    ${EndIf}
    SetErrorLevel 1
    Abort "Could not configure SlipStream installer maintenance."
  ${EndIf}
  ${If} ${FileExists} "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
    StrCpy $1 "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
  ${Else}
    StrCpy $1 "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe"
  ${EndIf}
  nsExec::ExecToStack /TIMEOUT=60000 '"$1" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\installer-maintenance.ps1" -Action ${action}'
  Pop $0
  Pop $1
  System::Call 'Kernel32::SetEnvironmentVariableW(w "SLIPSTREAM_INSTDIR", p 0)'
  ${If} $0 != "0"
    ReadEnvStr $2 SLIPSTREAM_INSTALLER_LOG
    ${If} $2 != ""
      FileOpen $3 $2 a
      ${IfNot} ${Errors}
        FileSeek $3 0 END
        FileWrite $3 "Maintenance ${action} failed (code=$0):$\r$\n$1$\r$\n"
        FileClose $3
      ${EndIf}
    ${EndIf}
    SetErrorLevel 1
    IfSilent +2
    MessageBox MB_OK|MB_ICONSTOP "SlipStream maintenance failed. Close SlipStream and check that the installation files are accessible, then try again."
    Abort
  ${EndIf}
!macroend

Function un.onInit
  StrCpy $PurgeData "0"
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/PURGE" $R1
  ${IfNot} ${Errors}
  ${AndIf} $R1 == ""
    StrCpy $PurgeData "1"
  ${EndIf}
FunctionEnd

Section "SlipStream" SecMain
  SectionIn RO

  !insertmacro Maintenance Unlock

  SetOutPath "$INSTDIR"
  File "${STAGE_DIR}\SlipStream.exe"
  File /nonfatal "${STAGE_DIR}\geoip.csv.gz"
  File "${STAGE_DIR}\THIRD_PARTY_NOTICES.md"

  SetOutPath "$INSTDIR\bin"
  File "${STAGE_DIR}\bin\slipstream-native-host.exe"
  File "${STAGE_DIR}\bin\yt-dlp.exe"
  File "${STAGE_DIR}\bin\ffmpeg.exe"
  File "${STAGE_DIR}\bin\ffprobe.exe"
  File "${STAGE_DIR}\bin\yt-dlp-LICENSE.txt"
  File "${STAGE_DIR}\bin\ffmpeg-LICENSE.txt"
  File "${STAGE_DIR}\bin\ffmpeg-README.txt"

  ; Install Chrome and Firefox extensions cleanly without deleting non-owned directories/files
  SetOutPath "$INSTDIR\extensions\chrome"
  File "${STAGE_DIR}\extensions\chrome\manifest.json"
  File "${STAGE_DIR}\extensions\chrome\popup.html"
  File "${STAGE_DIR}\extensions\chrome\early.js"
  File "${STAGE_DIR}\extensions\chrome\background.js"
  File "${STAGE_DIR}\extensions\chrome\content.js"
  File "${STAGE_DIR}\extensions\chrome\tldts-LICENSE.txt"
  File "${STAGE_DIR}\extensions\chrome\tldts-core-LICENSE.txt"
  SetOutPath "$INSTDIR\extensions\chrome\assets"
  File "${STAGE_DIR}\extensions\chrome\assets\popup-*.js"
  File "${STAGE_DIR}\extensions\chrome\assets\popup-*.css"
  SetOutPath "$INSTDIR\extensions\chrome\icons"
  File "${STAGE_DIR}\extensions\chrome\icons\icon16.png"
  File "${STAGE_DIR}\extensions\chrome\icons\icon32.png"
  File "${STAGE_DIR}\extensions\chrome\icons\icon48.png"
  File "${STAGE_DIR}\extensions\chrome\icons\icon128.png"

  SetOutPath "$INSTDIR\extensions\firefox"
  File "${STAGE_DIR}\extensions\firefox\manifest.json"
  File "${STAGE_DIR}\extensions\firefox\popup.html"
  File "${STAGE_DIR}\extensions\firefox\early.js"
  File "${STAGE_DIR}\extensions\firefox\background.js"
  File "${STAGE_DIR}\extensions\firefox\content.js"
  File "${STAGE_DIR}\extensions\firefox\tldts-LICENSE.txt"
  File "${STAGE_DIR}\extensions\firefox\tldts-core-LICENSE.txt"
  SetOutPath "$INSTDIR\extensions\firefox\assets"
  File "${STAGE_DIR}\extensions\firefox\assets\popup-*.js"
  File "${STAGE_DIR}\extensions\firefox\assets\popup-*.css"
  SetOutPath "$INSTDIR\extensions\firefox\icons"
  File "${STAGE_DIR}\extensions\firefox\icons\icon16.png"
  File "${STAGE_DIR}\extensions\firefox\icons\icon32.png"
  File "${STAGE_DIR}\extensions\firefox\icons\icon48.png"
  File "${STAGE_DIR}\extensions\firefox\icons\icon128.png"

  ; Remove the legacy desktop binary after replacement
  ${If} ${FileExists} "$INSTDIR\slipstream-desktop.exe"
    Delete "$INSTDIR\slipstream-desktop.exe"
  ${EndIf}

  SetOutPath "$INSTDIR"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  !insertmacro Maintenance Record
  SetOutPath "$INSTDIR"

  ; Write Add/Remove Programs metadata (per-user HKCU)
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "DisplayName" "SlipStream"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "Publisher" "CipherVaults"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "DisplayIcon" "$INSTDIR\SlipStream.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "NoRepair" 1

  StrCpy $1 '"$INSTDIR\SlipStream.exe" "%1"'
  ReadRegStr $2 HKCU "Software\Classes\SlipStream.Magnet\shell\open\command" ""
  ClearErrors
  ReadRegStr $0 HKCU "Software\Classes\magnet\shell\open\command" ""
  ${IfNot} ${Errors}
  ${AndIf} $0 != $1
    ${If} $2 == ""
    ${OrIf} $0 != $2
      WriteRegStr HKCU "Software\SlipStream" "PrevMagnetCommand" "$0"
    ${EndIf}
  ${EndIf}

  WriteRegStr HKCU "Software\Classes\SlipStream.Magnet" "" "URL:Magnet Protocol"
  WriteRegStr HKCU "Software\Classes\SlipStream.Magnet" "URL Protocol" ""
  WriteRegStr HKCU "Software\Classes\SlipStream.Magnet\shell\open\command" "" "$1"
  ; Preserve an existing protocol marker and remember if we add one.
  ClearErrors
  ReadRegStr $0 HKCU "Software\Classes\magnet" "URL Protocol"
  ${If} ${Errors}
    WriteRegStr HKCU "Software\Classes\magnet" "URL Protocol" ""
    WriteRegDWORD HKCU "Software\SlipStream" "MagnetAddedUrlProtocol" 1
  ${EndIf}
  WriteRegStr HKCU "Software\Classes\magnet\shell\open\command" "" "$1"

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "EstimatedSize" "$0"

  ; Update Start Menu and Desktop shortcuts to point to SlipStream.exe
  CreateDirectory "$SMPROGRAMS\SlipStream"
  CreateShortCut "$SMPROGRAMS\SlipStream\SlipStream.lnk" "$INSTDIR\SlipStream.exe" "" "$INSTDIR\SlipStream.exe" 0
  CreateShortCut "$SMPROGRAMS\SlipStream\Uninstall SlipStream.lnk" "$INSTDIR\Uninstall.exe" "" "$INSTDIR\Uninstall.exe" 0
  ${If} $IsUpdateMode != "1"
    CreateShortCut "$DESKTOP\SlipStream.lnk" "$INSTDIR\SlipStream.exe" "" "$INSTDIR\SlipStream.exe" 0
  ${ElseIf} ${FileExists} "$DESKTOP\SlipStream.lnk"
    CreateShortCut "$DESKTOP\SlipStream.lnk" "$INSTDIR\SlipStream.exe" "" "$INSTDIR\SlipStream.exe" 0
  ${EndIf}

  ; Relaunch whenever /R was passed (covers both v1.3.0 /P and v2.0.0 /S unattended updates)
  ${If} $ShouldRelaunch == "1"
    Exec '"$INSTDIR\SlipStream.exe"'
  ${EndIf}
SectionEnd

Section "Uninstall"
  ${If} $PurgeData != "1"
    IfSilent +3
    MessageBox MB_YESNO|MB_DEFBUTTON2|MB_ICONQUESTION \
      "Also remove SlipStream settings, transfer history, saved credentials and caches? Personal downloads are kept." IDNO +2
    StrCpy $PurgeData "1"
  ${EndIf}

  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream" "InstallLocation"
  ${If} $0 != "$INSTDIR"
    ${AndIf} $0 != "$INSTDIR\"
    SetErrorLevel 1
    IfSilent +2
    MessageBox MB_OK|MB_ICONSTOP "This uninstaller is outside the registered SlipStream installation."
    Abort
  ${EndIf}

  !insertmacro Maintenance Unlock
  !insertmacro Maintenance Remove
  ${If} $PurgeData == "1"
    !insertmacro Maintenance Purge
  ${EndIf}

  Delete "$SMPROGRAMS\SlipStream\SlipStream.lnk"
  Delete "$SMPROGRAMS\SlipStream\Uninstall SlipStream.lnk"
  RMDir "$SMPROGRAMS\SlipStream"
  Delete "$DESKTOP\SlipStream.lnk"

  SetOutPath "$TEMP"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SlipStream"
  DeleteRegKey HKCU "Software\Classes\SlipStream.Magnet"
  ReadRegStr $0 HKCU "Software\Classes\magnet\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\SlipStream.exe" "%1"'
    ClearErrors
    ReadRegStr $0 HKCU "Software\SlipStream" "PrevMagnetCommand"
    ${If} ${Errors}
      DeleteRegValue HKCU "Software\Classes\magnet\shell\open\command" ""
      DeleteRegKey /ifempty HKCU "Software\Classes\magnet\shell\open\command"
      DeleteRegKey /ifempty HKCU "Software\Classes\magnet\shell\open"
      DeleteRegKey /ifempty HKCU "Software\Classes\magnet\shell"
    ${Else}
      WriteRegStr HKCU "Software\Classes\magnet\shell\open\command" "" "$0"
    ${EndIf}
    ReadRegDWORD $0 HKCU "Software\SlipStream" "MagnetAddedUrlProtocol"
    ${If} $0 == 1
      ReadRegStr $0 HKCU "Software\Classes\magnet" "URL Protocol"
      ${If} $0 == ""
        DeleteRegValue HKCU "Software\Classes\magnet" "URL Protocol"
      ${EndIf}
    ${EndIf}
    DeleteRegKey /ifempty HKCU "Software\Classes\magnet"
  ${EndIf}
  DeleteRegValue HKCU "Software\SlipStream" "PrevMagnetCommand"
  DeleteRegValue HKCU "Software\SlipStream" "MagnetAddedUrlProtocol"
  DeleteRegKey /ifempty HKCU "Software\SlipStream"
SectionEnd
