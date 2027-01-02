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
; The host runs the plugins it ships with from beside its own executable.
Source: "{#BuildDir}\ene-web-search.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#CrtDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion
; The repository's assets folder ships as is: characters and motions.
Source: "..\..\assets\*"; DestDir: "{app}\assets"; Flags: ignoreversion recursesubdirs
; Bundled desktop plugins sit beside the executable. The person turns them on in
; the settings, and only then is anything downloaded.
Source: "..\..\plugins\computer-use\*"; DestDir: "{app}\plugins\computer-use"; Flags: ignoreversion recursesubdirs
; Bundled host plugins sit beside the host executable. A folder holds what the
; host reads: the program its plugin.json names is installed next to the host,
; as a bare command name is looked for there first.
Source: "..\..\host-plugins\web-search\plugin.json"; DestDir: "{app}\host-plugins\web-search"; Flags: ignoreversion

; These folders hold only what a release ships, so an update starts them afresh
; and keeps nothing of the release before.
[InstallDelete]
Type: filesandordirs; Name: "{app}\assets"
Type: filesandordirs; Name: "{app}\plugins"
Type: filesandordirs; Name: "{app}\host-plugins"

[Icons]
Name: "{autoprograms}\ene"; Filename: "{app}\ene-client.exe"; WorkingDir: "{app}"

[Run]
Filename: "{app}\ene-client.exe"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,ene}"; Flags: nowait postinstall skipifsilent
