; Pi-Wm Standard Windows x64 Installer Script (NSIS 3 + Modern UI 2)
Unicode True
ManifestDPIAware true

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.2.0"
!endif
!ifndef SOURCE_DIR
  !define SOURCE_DIR "..\dist\Pi-Wm-Rust-windows-x64"
!endif
!ifndef ICON_FILE
  !define ICON_FILE "..\assets\wuming-clover.ico"
!endif
!ifndef OUTPUT_FILE
  !define OUTPUT_FILE "..\dist\Pi-Wm-${APP_VERSION}-Setup-x64.exe"
!endif

!define APP_NAME "Pi-Wm"
!define APP_PUBLISHER "Pi-Wm"
!define APP_EXE "wuming-desktop.exe"
!define CLI_EXE "wuming.exe"
!define ICON_INSTALLED "wuming-clover.ico"
!define UNINST_EXE "Uninstall Pi-Wm.exe"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pi-Wm"
!define INSTALL_KEY "Software\Pi-Wm"

Name "${APP_NAME} ${APP_VERSION}"
OutFile "${OUTPUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "${INSTALL_KEY}" "InstallDir"
RequestExecutionLevel user
BrandingText "${APP_NAME} ${APP_VERSION}"

SetCompressor /SOLID lzma
SetCompressorDictSize 32

VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey /LANG=2052 "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=2052 "FileDescription" "${APP_NAME} 安装程序"
VIAddVersionKey /LANG=2052 "FileVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=2052 "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=2052 "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=2052 "LegalCopyright" "Copyright (c) ${APP_PUBLISHER}"

!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!define MUI_ABORTWARNING
!define MUI_UNABORTWARNING

!define MUI_WELCOMEPAGE_TITLE "欢迎安装 ${APP_NAME}"
!define MUI_WELCOMEPAGE_TEXT "本向导将把 ${APP_NAME} ${APP_VERSION} 安装到您的电脑中。$\r$\n$\r$\n${APP_NAME} 是一款轻巧快速的本地优先 AI 工作台，内置分屏浏览器、多模型对话与桌面协同功能。$\r$\n$\r$\n如果此前已安装过旧版本，本次安装将自动升级并完整保留您的聊天记录与配置。"

!define MUI_COMPONENTSPAGE_SMALLDESC

!define MUI_FINISHPAGE_TITLE "${APP_NAME} 安装完成"
!define MUI_FINISHPAGE_TEXT "${APP_NAME} ${APP_VERSION} 已成功安装到您的电脑。$\r$\n$\r$\n点击“完成”关闭向导。"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "立即启动 ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

!macro EnsureAppClosed ACTION_LABEL
  nsExec::ExecToStack '"$SYSDIR\cmd.exe" /C tasklist /FI "IMAGENAME eq ${APP_EXE}" /NH | find /I "${APP_EXE}" >NUL'
  Pop $0
  Pop $1
  ${If} $0 == 0
    ${IfNot} ${Silent}
      MessageBox MB_ICONQUESTION|MB_OKCANCEL|MB_DEFBUTTON1 "检测到 ${APP_NAME} 正在运行。$\r$\n$\r$\n点击“确定”将自动关闭程序并继续${ACTION_LABEL}；点击“取消”退出。" IDOK +2
      Abort
    ${EndIf}
    nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /T /IM "${APP_EXE}"'
    nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /T /IM "${CLI_EXE}"'
    Sleep 800
  ${Else}
    nsExec::ExecToStack '"$SYSDIR\cmd.exe" /C tasklist /FI "IMAGENAME eq ${CLI_EXE}" /NH | find /I "${CLI_EXE}" >NUL'
    Pop $0
    Pop $1
    ${If} $0 == 0
      nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /T /IM "${CLI_EXE}"'
      Sleep 500
    ${EndIf}
  ${EndIf}
!macroend

!macro CheckWebView2Runtime
  StrCpy $0 ""
  SetRegView 64
  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${If} $0 == ""
    ReadRegStr $0 HKLM "SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${EndIf}
  ${If} $0 == ""
    ReadRegStr $0 HKCU "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${EndIf}
  ${If} $0 == ""
    ${IfNot} ${Silent}
      MessageBox MB_ICONEXCLAMATION|MB_YESNO|MB_DEFBUTTON1 "未检测到 Microsoft Edge WebView2 运行环境（${APP_NAME} 界面显示必需组件）。$\r$\n$\r$\n点击“是”先打开微软官方下载页并退出安装；点击“否”继续安装（稍后可手动安装 WebView2）。" IDNO +3
      ExecShell "open" "https://developer.microsoft.com/zh-cn/microsoft-edge/webview2/"
      Abort
    ${EndIf}
  ${EndIf}
!macroend

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP|MB_OK "${APP_NAME} 仅支持 64 位 Windows 系统。"
    Abort
  ${EndIf}
  SetRegView 64
  !insertmacro CheckWebView2Runtime
  !insertmacro EnsureAppClosed "安装"
FunctionEnd

Function un.onInit
  SetRegView 64
  !insertmacro EnsureAppClosed "卸载"
FunctionEnd

Section "${APP_NAME} 主程序（必选）" SecCore
  SectionIn RO
  SetOutPath "$INSTDIR"

  File "${SOURCE_DIR}\${APP_EXE}"
  File "${SOURCE_DIR}\${CLI_EXE}"
  File /oname=${ICON_INSTALLED} "${ICON_FILE}"
  File /nonfatal "${SOURCE_DIR}\README.md"
  File /nonfatal "${SOURCE_DIR}\THIRD_PARTY_NOTICES.md"

  WriteUninstaller "$INSTDIR\${UNINST_EXE}"

  WriteRegStr HKCU "${INSTALL_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${INSTALL_KEY}" "Version" "${APP_VERSION}"

  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${ICON_INSTALLED}"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\${UNINST_EXE}"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\${UNINST_EXE}" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "创建桌面快捷方式" SecDesktop
  SetOutPath "$INSTDIR"
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${ICON_INSTALLED}" 0 SW_SHOWNORMAL "" "${APP_NAME} 本地优先 AI 工作台"
SectionEnd

Section "创建开始菜单快捷方式" SecStartMenu
  SetOutPath "$INSTDIR"
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${ICON_INSTALLED}" 0 SW_SHOWNORMAL "" "${APP_NAME} 本地优先 AI 工作台"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\卸载 ${APP_NAME}.lnk" "$INSTDIR\${UNINST_EXE}" "" "$INSTDIR\${ICON_INSTALLED}" 0
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} "安装 ${APP_NAME} 桌面端主程序与命令行工具，并在系统“应用与功能”中注册卸载入口。"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "在 Windows 桌面创建 ${APP_NAME} 图标，方便随时双击打开。"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecStartMenu} "在开始菜单创建 ${APP_NAME} 启动和卸载快捷方式。"
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\卸载 ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\${CLI_EXE}"
  Delete "$INSTDIR\${ICON_INSTALLED}"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\THIRD_PARTY_NOTICES.md"
  Delete "$INSTDIR\${UNINST_EXE}"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "${INSTALL_KEY}"
SectionEnd
