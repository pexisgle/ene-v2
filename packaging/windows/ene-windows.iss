[Setup]
AppId={{1E690152-860A-4B7F-AE2E-FC5467BD4280}
AppName=ene
AppVersion={#AppVersion}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
PrivilegesRequired=lowest
DefaultDirName={userpf}\ene
DisableProgramGroupPage=yes
UninstallDisplayIcon={app}\ene-client.exe
OutputDir=..\..\target\installer
OutputBaseFilename=ene-{#AppVersion}-windows-x64-setup
WizardStyle=modern
Compression=lzma2
SolidCompression=yes

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "ja"; MessagesFile: "compiler:Languages\Japanese.isl"

[Files]
Source: "{#BuildDir}\ene-client.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDir}\ene-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#CrtDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion
; The repository's assets folder ships as is: characters and motions.
Source: "..\..\assets\*"; DestDir: "{app}\assets"; Flags: ignoreversion recursesubdirs

[InstallDelete]
Type: files; Name: "{app}\ene-desktop.exe"
Type: files; Name: "{app}\ene-avatar.exe"
; Earlier releases shipped Wasm provider plugins here; none are bundled now.
Type: filesandordirs; Name: "{app}\plugins"
Type: files; Name: "{app}\ene-bundled-files.txt"
; The default character moved to assets\characters\ene and motions to assets\motions.
Type: files; Name: "{app}\assets\ENE.vrm"
Type: filesandordirs; Name: "{app}\assets\vrma"

[Icons]
Name: "{autoprograms}\ene"; Filename: "{app}\ene-client.exe"; WorkingDir: "{app}"

[Run]
Filename: "{app}\ene-client.exe"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,ene}"; Flags: nowait postinstall skipifsilent
