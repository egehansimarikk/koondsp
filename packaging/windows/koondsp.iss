; SPDX-License-Identifier: GPL-3.0-or-later
; Installer for Windows, made with Inno Setup 6 from the release build:
;   cargo build --release --locked -p koondsp-ui -p koondsp-apo
;   ISCC /DVersion=0.1.2 packaging\windows\koondsp.iss
; /DBuild=... names another directory with the programs.
;
; It only copies files. The application itself changes the settings of the audio service, once the
; user has chosen an output, and keeps what was there before. The uninstaller has it undo that.

#ifndef Version
  #error Say which version this is: /DVersion=1.2.3
#endif
#ifndef Build
  #define Build "..\..\target\release"
#endif
; Versions such as 1.0.0-rc.1 are pre-releases, but those of files consist of numbers alone.
#if Pos("-", Version) > 0
  #define FileVersion Copy(Version, 1, Pos("-", Version) - 1)
#else
  #define FileVersion Version
#endif
#define Name "Kōon DSP"
#define Program "koondsp.exe"
#define Library "koondsp_apo.dll"
#define Url "https://github.com/egehansimarikk/koondsp"

[Setup]
AppId={{5B0C6E0B-6C0D-4C51-9C1E-7D1B0B5C2F4A}
AppName={#Name}
AppVersion={#Version}
AppPublisher=The Kōon DSP contributors
AppPublisherURL={#Url}
AppSupportURL={#Url}/issues
AppUpdatesURL={#Url}/releases
VersionInfoVersion={#FileVersion}
DefaultDirName={autopf}\KoonDSP
DisableProgramGroupPage=yes
DisableDirPage=auto
LicenseFile=..\..\LICENSE
OutputDir=..\..\dist
OutputBaseFilename=KoonDSP-Setup
UninstallDisplayIcon={app}\{#Program}
UninstallDisplayName={#Name}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; The audio service loads the library, so nobody else may be able to replace it.
PrivilegesRequired=admin
; The library has to have the architecture of the audio service.
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.22000
; Held by the application while it runs; see koondsp-windows/src/instance.rs.
AppMutex=KoonDSP
CloseApplications=no

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "tr"; MessagesFile: "compiler:Languages\Turkish.isl"

[CustomMessages]
en.NotRestored=The settings of the audio service could not be restored (error %1). If you go on, the affected output may stay silent or without its effects until its driver is installed again.%n%nRemove Kōon DSP anyway?
tr.NotRestored=Ses hizmetinin ayarları geri yüklenemedi (hata %1). Devam ederseniz ilgili çıkış, sürücüsü yeniden kurulana kadar sessiz veya efektsiz kalabilir.%n%nKōon DSP yine de kaldırılsın mı?

[Dirs]
; The audio service and every user exchange the sound here.
Name: "{commonappdata}\KoonDSP"; Permissions: everyone-modify

[Files]
Source: "{#Build}\koondsp-ui.exe"; DestDir: "{app}"; DestName: "{#Program}"; Flags: ignoreversion
Source: "{#Build}\{#Library}"; DestDir: "{app}"; Flags: ignoreversion restartreplace uninsrestartdelete
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#Name}"; Filename: "{app}\{#Program}"

[Run]
Filename: "{app}\{#Program}"; Description: "{cm:LaunchProgram,{#Name}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: filesandordirs; Name: "{commonappdata}\KoonDSP"

[Code]
var
  IsReplacing: Boolean;

function LibraryPath: String;
begin
  Result := ExpandConstant('{app}\{#Library}');
end;

function OldLibraryPath: String;
begin
  Result := LibraryPath + '.old';
end;

{ The audio service may be using an earlier version, which can be renamed but not overwritten. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  if FileExists(LibraryPath) then begin
    DeleteFile(OldLibraryPath);
    IsReplacing := RenameFile(LibraryPath, OldLibraryPath);
  end;
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if (CurStep = ssPostInstall) and IsReplacing then begin
    IsReplacing := False;
    Exec(ExpandConstant('{app}\{#Program}'), '--apo reload', '', SW_HIDE, ewWaitUntilTerminated,
      Code);
    if not DeleteFile(OldLibraryPath) then
      { Still in use. Windows removes it when it starts. }
      RestartReplace(OldLibraryPath, '');
  end;
end;

{ Also called if the installation was cancelled or has failed. }
procedure DeinitializeSetup;
begin
  if IsReplacing and not FileExists(LibraryPath) then
    RenameFile(OldLibraryPath, LibraryPath);
end;

procedure RestoreAudio;
var
  Code: Integer;
begin
  if not Exec(ExpandConstant('{app}\{#Program}'), '--apo restore', '', SW_HIDE,
    ewWaitUntilTerminated, Code) then
    { Code then says why the program could not be started. }
    Code := -1;
  if Code = 0 then
    { Empty now. After a failure, it is the only record of what was there before. }
    RegDeleteKeyIncludingSubkeys(HKLM, 'SOFTWARE\KoonDSP')
  else if SuppressibleMsgBox(FmtMessage(CustomMessage('NotRestored'), [IntToStr(Code)]),
    mbError, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDNO then
    Abort;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then begin
    { Before any file is removed. Also makes the service let go of the library. }
    RestoreAudio;
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'KoonDSP');
  end;
end;
