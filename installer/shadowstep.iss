; ShadowStep installer (Inno Setup 6). Built by CI: ISCC /DAppVer=<version> installer\shadowstep.iss
#ifndef AppVer
  #define AppVer "0.0.0"
#endif

#define AppName "ShadowStep"
#define AppExe "shadowstep.exe"
#define AppPublisher "yonechan09-hub"

[Setup]
AppId={{7F3C2A61-9D14-4B7E-9A2C-5E8B41D0C6A3}
AppName={#AppName}
AppVersion={#AppVer}
AppVerName={#AppName} {#AppVer}
AppPublisher={#AppPublisher}
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\{#AppExe}
OutputDir=Output
OutputBaseFilename=ShadowStep-setup-win64
SetupIconFile=..\assets\shadowstep.ico
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; per-user install by default, no admin prompt; the user can switch to all users on the first page
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "..\target\release\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs
Source: "..\extension\*"; DestDir: "{app}\extension"; Flags: ignoreversion recursesubdirs

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{group}\Browser extension folder"; Filename: "{app}\extension"
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\extension"; Description: "Open the browser extension folder"; Flags: shellexec postinstall skipifsilent unchecked

[UninstallDelete]
; the app keeps its data in %APPDATA%\ShadowStep, which is deliberately left alone on uninstall
Type: filesandordirs; Name: "{app}\licenses"
