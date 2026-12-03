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
Source: "{#BuildDir}\ene-bundled-files.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BundleDir}\*"; DestDir: "{app}\plugins"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#BuildDir}\ene-client.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDir}\ene-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#CrtDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\assets\ENE.vrm"; DestDir: "{app}\assets"; Flags: ignoreversion
Source: "..\..\assets\vrma\*.vrma"; DestDir: "{app}\assets\vrma"; Flags: ignoreversion

[InstallDelete]
Type: files; Name: "{app}\ene-desktop.exe"
Type: files; Name: "{app}\ene-avatar.exe"

[Icons]
Name: "{autoprograms}\ene"; Filename: "{app}\ene-client.exe"; WorkingDir: "{app}"

[Run]
Filename: "{app}\ene-client.exe"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,ene}"; Flags: nowait postinstall skipifsilent

[Code]
var
  PreviousBundleFiles: TArrayOfString;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Inventory, Relative, Filename: String;
  CurrentFiles: TArrayOfString;
  I, J: Integer;
  Keep: Boolean;
begin
  Inventory := ExpandConstant('{app}\ene-bundled-files.txt');
  if CurStep = ssInstall then
    LoadStringsFromFile(Inventory, PreviousBundleFiles);
  if CurStep <> ssPostInstall then Exit;
  if not LoadStringsFromFile(Inventory, CurrentFiles) then Exit;
  for I := 0 to GetArrayLength(PreviousBundleFiles) - 1 do begin
    Relative := PreviousBundleFiles[I];
    if (Relative = '') or (Pos('/', Relative) <= 1) or
       (Pos('..', Relative) > 0) or (Pos(':', Relative) > 0) or
       (Pos('\', Relative) > 0) then Continue;
    Keep := False;
    for J := 0 to GetArrayLength(CurrentFiles) - 1 do
      if CompareText(CurrentFiles[J], Relative) = 0 then Keep := True;
    if not Keep then begin
      StringChangeEx(Relative, '/', '\', True);
      Filename := ExpandConstant('{app}\plugins\') + Relative;
      DeleteFile(Filename);
      RemoveDir(ExtractFileDir(Filename));
    end;
  end;
end;
