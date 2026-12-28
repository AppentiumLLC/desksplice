!macro NSIS_HOOK_POSTINSTALL
  ; Install bundled WinFsp native disk driver automatically if not already installed.
  IfFileExists "$PROGRAMFILES32\WinFsp\bin\winfsp-x64.dll" winfsp_done
  IfFileExists "$PROGRAMFILES64\WinFsp\bin\winfsp-x64.dll" winfsp_done
  IfFileExists "$INSTDIR\resources\winfsp.msi" 0 winfsp_done
    DetailPrint "Installing DeskSplice native disk driver (WinFsp)..."
    ExecWait 'msiexec /i "$INSTDIR\resources\winfsp.msi" /passive /norestart'
  winfsp_done:
!macroend
