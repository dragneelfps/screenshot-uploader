; Screenshot Uploader NSIS hooks.
;
; - Always removes the launch-at-login Run registration (and StartupApproved
;   entry) on final uninstall. It is created by tauri-plugin-autostart with app
;   name "Screenshot Uploader" (the Tauri product name) and is skipped for
;   /UPDATE uninstalls so upgrades preserve the user's setting.
; - On interactive uninstall, offers to also remove local app data, the
;   WebView2 profile, and stored Windows Credential Manager tokens. Silent and
;   passive uninstalls preserve user data unless /DELETEAPPDATA was passed.
; - Never touches user screenshots or anything already uploaded to Google Drive.

Var SuDeleteUserData

Function un.SuCleanupKeychain
  StrCpy $0 "$TEMP\screenshot-uploader-keychain.ps1"
  FileOpen $1 $0 w
  IfErrors SuCleanupKeychainDone
  FileWrite $1 'Add-Type -TypeDefinition @"'
  FileWrite $1 'using System;'
  FileWrite $1 'using System.Runtime.InteropServices;'
  FileWrite $1 'public static class SuCredCleanup {'
  FileWrite $1 '    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]'
  FileWrite $1 '    struct CREDENTIAL {'
  FileWrite $1 '        public uint Flags;'
  FileWrite $1 '        public uint Type;'
  FileWrite $1 '        public IntPtr TargetName;'
  FileWrite $1 '        public IntPtr Comment;'
  FileWrite $1 '        public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;'
  FileWrite $1 '        public uint CredentialBlobSize;'
  FileWrite $1 '        public IntPtr CredentialBlob;'
  FileWrite $1 '        public uint Persist;'
  FileWrite $1 '        public uint AttributeCount;'
  FileWrite $1 '        public IntPtr Attributes;'
  FileWrite $1 '        public IntPtr TargetAlias;'
  FileWrite $1 '        public IntPtr UserName;'
  FileWrite $1 '    }'
  FileWrite $1 '    [DllImport("advapi32.dll", EntryPoint = "CredEnumerateW", CharSet = CharSet.Unicode, SetLastError = true)]'
  FileWrite $1 '    static extern bool CredEnumerate(string filter, uint flags, out uint count, out IntPtr credentials);'
  FileWrite $1 '    [DllImport("advapi32.dll", EntryPoint = "CredDeleteW", CharSet = CharSet.Unicode, SetLastError = true)]'
  FileWrite $1 '    static extern bool CredDelete(string target, uint type, uint flags);'
  FileWrite $1 '    [DllImport("advapi32.dll")]'
  FileWrite $1 '    static extern void CredFree(IntPtr buffer);'
  FileWrite $1 '    public static void Run() {'
  FileWrite $1 '        uint count;'
  FileWrite $1 '        IntPtr list;'
  FileWrite $1 '        if (!CredEnumerate(null, 0, out count, out list)) return;'
  FileWrite $1 '        try {'
  FileWrite $1 '            for (uint i = 0; i < count; i++) {'
  FileWrite $1 '                IntPtr item = Marshal.ReadIntPtr(list, (int)(i * IntPtr.Size));'
  FileWrite $1 '                CREDENTIAL cred = (CREDENTIAL)Marshal.PtrToStructure(item, typeof(CREDENTIAL));'
  FileWrite $1 '                string target = Marshal.PtrToStringUni(cred.TargetName) ?? "";'
  FileWrite $1 '                if (target == "screenshot-uploader" || target.EndsWith(".screenshot-uploader") || target.StartsWith("screenshot-uploader.")) {'
  FileWrite $1 '                    CredDelete(target, cred.Type, 0);'
  FileWrite $1 '                }'
  FileWrite $1 '            }'
  FileWrite $1 '        } finally { CredFree(list); }'
  FileWrite $1 '    }'
  FileWrite $1 '}'
  FileWrite $1 '"@'
  FileWrite $1 '[SuCredCleanup]::Run()'
  FileClose $1
  nsExec::ExecToLog 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$0"'
  Pop $2
  Delete $0
  SuCleanupKeychainDone:
FunctionEnd

!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    ; Registered by tauri-plugin-autostart under the Tauri product name.
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Screenshot Uploader"
    DeleteRegValue HKLM "Software\Microsoft\Windows\CurrentVersion\Run" "Screenshot Uploader"
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "Screenshot Uploader"
    DeleteRegValue HKLM "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "Screenshot Uploader"
    ClearErrors
  ${EndIf}

  StrCpy $SuDeleteUserData 0
  ${If} $UpdateMode = 1
    Goto SuCleanupDone
  ${EndIf}
  ; Respect the uninstaller's "Delete the application data" checkbox or
  ; /DELETEAPPDATA flag when the host Tauri template provides it.
  ${If} $DeleteAppDataCheckboxState = 1
    StrCpy $SuDeleteUserData 1
    Goto SuCleanupDone
  ${EndIf}
  ; Silent and passive uninstalls default to preserving user data.
  IfSilent SuCleanupDone
  StrCmp $PassiveMode 1 SuCleanupDone
  MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "Also delete Screenshot Uploader local app data, the WebView2 profile, and stored Windows Credential Manager sign-in tokens? Files already uploaded to Google Drive and your original screenshots are not deleted." IDNO SuCleanupDone
  StrCpy $SuDeleteUserData 1
  SuCleanupDone:
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $SuDeleteUserData = 1
    RMDir /r "$APPDATA\screenshot-uploader"
    RMDir /r "$LOCALAPPDATA\screenshot-uploader"
    RMDir /r "$LOCALAPPDATA\io.github.screenshot-uploader"
    RMDir /r "$APPDATA\io.github.screenshot-uploader"
    Call un.SuCleanupKeychain
  ${EndIf}
!macroend
