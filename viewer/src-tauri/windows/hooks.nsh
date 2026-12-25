; The sign-in service runs its own copy of OpenDesk, so removing the app alone
; would leave it behind. "owned" exits with 31 only if this user set up the
; service that is there; without that nothing here asks anything.
;
; A newer setup.exe that replaces OpenDesk runs this uninstaller in place, from
; the install folder, while a normal uninstall runs a copy of it from the
; temporary folder. The "Uninstall" choice of the same setup.exe looks exactly
; like a replacement, so in place the user decides. Keeping it is the default:
; another version is the usual reason to be here.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    Push $0
    Push $1
    StrCpy $0 0
    ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --opendesk-sign-in-service owned' $0
    ${If} $0 = 31
      StrCpy $1 1
      ${If} $EXEDIR == $INSTDIR
        ${If} $PassiveMode = 1
          StrCpy $1 0
        ${Else}
          MessageBox MB_YESNO|MB_ICONQUESTION "OpenDesk also runs at the Windows sign-in screen. Keep that on?$\r$\n$\r$\nChoose Yes if you are installing another version of OpenDesk. Choose No if you are removing OpenDesk: otherwise people with your unattended access password can still connect to this computer." /SD IDYES IDNO opendesk_remove_service
          StrCpy $1 0
          opendesk_remove_service:
        ${EndIf}
      ${EndIf}
      ${If} $1 = 1
        ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --opendesk-sign-in-service uninstall' $0
        ${If} $0 <> 0
          MessageBox MB_OK|MB_ICONEXCLAMATION "The OpenDesk sign-in service is still on this computer. To remove it, open a Command Prompt as an administrator and run:$\r$\n$\r$\nsc stop OpenDeskSignIn$\r$\nsc delete OpenDeskSignIn" /SD IDOK
        ${EndIf}
      ${EndIf}
    ${EndIf}
    Pop $1
    Pop $0
  ${EndIf}
!macroend
