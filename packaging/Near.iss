; Near's setup (UTF-8 with BOM, for the translated messages). Built by Release.ps1, which passes the defines below:
;   AppVersion  the version from app\Cargo.toml
;   BundleDir   the release folder (Near.exe, NearService.exe, native DLLs, models, licenses)
;   UsbipSetup  the official usbip-win2 installer, checked against its pinned SHA-256
#ifndef AppVersion
  #error Build this with packaging\Release.ps1
#endif
#define UsbipName ExtractFileName(UsbipSetup)
#define RunKey "Software\Microsoft\Windows\CurrentVersion\Run"

[Setup]
AppId={{3CF9F6CC-05C1-4346-8ACB-464F3436FDD5}
AppName=Near
AppVersion={#AppVersion}
AppVerName=Near {#AppVersion}
AppPublisher=Near
AppPublisherURL=https://github.com/jlbjulio/Near
AppSupportURL=https://github.com/jlbjulio/Near/issues
AppUpdatesURL=https://github.com/jlbjulio/Near/releases
VersionInfoVersion={#AppVersion}
DefaultDirName={autopf}\Near
DisableProgramGroupPage=yes
DisableWelcomePage=no
LicenseFile=..\LICENSE
InfoBeforeFile=setup-before-en.txt
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
SetupIconFile=..\assets\near.ico
UninstallDisplayIcon={app}\Near.exe
UninstallDisplayName=Near
WizardStyle=modern dynamic
WizardBackColor=#f3f5ef
WizardBackColorDynamicDark=#111917
WizardImageFile=..\assets\setup-side.png
WizardImageFileDynamicDark=..\assets\setup-side.png
WizardSmallImageFile=..\assets\setup-mark.png
WizardSmallImageFileDynamicDark=..\assets\setup-mark.png
ShowLanguageDialog=auto
LanguageDetectionMethod=uilanguage
; Near.exe is closed by PrepareToInstall; the service is stopped there too.
CloseApplications=no
Compression=lzma2/max
SolidCompression=yes

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "es"; MessagesFile: "compiler:Languages\Spanish.isl"; InfoBeforeFile: "setup-before-es.txt"
Name: "ar"; MessagesFile: "compiler:Languages\Arabic.isl"
Name: "hy"; MessagesFile: "compiler:Languages\Armenian.isl"
Name: "ptbr"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"
Name: "bg"; MessagesFile: "compiler:Languages\Bulgarian.isl"
Name: "ca"; MessagesFile: "compiler:Languages\Catalan.isl"
Name: "co"; MessagesFile: "compiler:Languages\Corsican.isl"
Name: "cs"; MessagesFile: "compiler:Languages\Czech.isl"
Name: "da"; MessagesFile: "compiler:Languages\Danish.isl"
Name: "nl"; MessagesFile: "compiler:Languages\Dutch.isl"
Name: "fi"; MessagesFile: "compiler:Languages\Finnish.isl"
Name: "fr"; MessagesFile: "compiler:Languages\French.isl"
Name: "de"; MessagesFile: "compiler:Languages\German.isl"
Name: "he"; MessagesFile: "compiler:Languages\Hebrew.isl"
Name: "hu"; MessagesFile: "compiler:Languages\Hungarian.isl"
Name: "it"; MessagesFile: "compiler:Languages\Italian.isl"
Name: "ja"; MessagesFile: "compiler:Languages\Japanese.isl"
Name: "ko"; MessagesFile: "compiler:Languages\Korean.isl"
Name: "no"; MessagesFile: "compiler:Languages\Norwegian.isl"
Name: "pl"; MessagesFile: "compiler:Languages\Polish.isl"
Name: "pt"; MessagesFile: "compiler:Languages\Portuguese.isl"
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "sk"; MessagesFile: "compiler:Languages\Slovak.isl"
Name: "sl"; MessagesFile: "compiler:Languages\Slovenian.isl"
Name: "sv"; MessagesFile: "compiler:Languages\Swedish.isl"
Name: "ta"; MessagesFile: "compiler:Languages\Tamil.isl"
Name: "th"; MessagesFile: "compiler:Languages\Thai.isl"
Name: "tr"; MessagesFile: "compiler:Languages\Turkish.isl"
Name: "uk"; MessagesFile: "compiler:Languages\Ukrainian.isl"

[CustomMessages]
StartWithWindows=Start Near when I sign in to Windows
InstallingUsbip=Installing the usbip-win2 USB drivers...
StartingService=Starting the Near Bluetooth Service...
StopFailed=Near's service could not be stopped (code %1). Restart Windows and run this setup again.
UsbipFailed=The usbip-win2 USB drivers could not be installed (code %1). Near needs them: install usbip-win2 from github.com/vadimgrn/usbip-win2 and Near picks it up on its own.
ServiceFailed=The Near Bluetooth Service could not be set up (code %1). Run "NearService.exe --install" as administrator in %2.
RestoreLater=Restart Windows to give your Bluetooth adapter back to Windows' own driver.
es.StartWithWindows=Abrir Near al iniciar sesión en Windows
es.InstallingUsbip=Instalando los controladores USB de usbip-win2...
es.StartingService=Iniciando el servicio de Bluetooth de Near...
es.StopFailed=No se pudo detener el servicio de Near (código %1). Reinicia Windows y vuelve a abrir este instalador.
es.UsbipFailed=No se pudieron instalar los controladores USB de usbip-win2 (código %1). Near los necesita: instala usbip-win2 desde github.com/vadimgrn/usbip-win2 y Near lo detecta solo.
es.ServiceFailed=No se pudo configurar el servicio de Bluetooth de Near (código %1). Ejecuta "NearService.exe --install" como administrador en %2.
es.RestoreLater=Reinicia Windows para devolver tu adaptador Bluetooth al controlador propio de Windows.

[Tasks]
; Fresh installs only: on an update, Near's own "Start with Windows" switch keeps the choice.
Name: "startup"; Description: "{cm:StartWithWindows}"; Check: not IsUpgrade
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#BundleDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs
; Run from {tmp} before the files are replaced, to stop the service of an earlier copy wherever it lives.
Source: "{#BundleDir}\NearService.exe"; DestName: "NearService-setup.exe"; Flags: dontcopy
Source: "{#UsbipSetup}"; Flags: dontcopy

[Icons]
Name: "{autoprograms}\Near"; Filename: "{app}\Near.exe"
Name: "{autodesktop}\Near"; Filename: "{app}\Near.exe"; Tasks: desktopicon

[Run]
; The signed-in user's own Run key, as Near's "Start with Windows" switch writes it.
Filename: "{sys}\reg.exe"; Parameters: "add HKCU\{#RunKey} /v Near /t REG_SZ /d ""\""{app}\Near.exe\"" --startup"" /f"; Flags: runhidden runasoriginaluser; Tasks: startup
Filename: "{app}\Near.exe"; Description: "{cm:LaunchProgram,Near}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[Code]
var
  RestartNeeded: Boolean;
  UninstallRestartNeeded: Boolean;

function IsUpgrade: Boolean;
begin
  Result := RegKeyExists(HKLM, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#SetupSetting("AppId")}_is1');
end;

procedure CloseNear;
var
  Code: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM Near.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  CloseNear;
  // Keeps the adapter on its USB driver while stopped, so the new service takes it straight back.
  ExtractTemporaryFile('NearService-setup.exe');
  if not Exec(ExpandConstant('{tmp}\NearService-setup.exe'), '--stop', '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
    Result := FmtMessage(CustomMessage('StopFailed'), [IntToStr(Code)]);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
  Params: String;
begin
  // At ssInstall, not ssPostInstall: Setup asks NeedRestart before ssPostInstall. The same check as the service's:
  // usbip.exe in Program Files\USBip. Its installer always asks for a restart (AlwaysRestart), reported as 3010.
  // Only its tools and drivers: no GUI, so no desktop icon or Start menu entry (its Visual C++ runtime task stays on).
  if (CurStep = ssInstall) and not FileExists(ExpandConstant('{commonpf64}\USBip\usbip.exe')) then
  begin
    WizardForm.StatusLabel.Caption := CustomMessage('InstallingUsbip');
    ExtractTemporaryFile('{#UsbipName}');
    if Exec(ExpandConstant('{tmp}\{#UsbipName}'), '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /RESTARTEXITCODE=3010 /COMPONENTS="main,client"', '', SW_HIDE, ewWaitUntilTerminated, Code) and ((Code = 0) or (Code = 3010)) then
      RestartNeeded := Code = 3010
    else
      SuppressibleMsgBox(FmtMessage(CustomMessage('UsbipFailed'), [IntToStr(Code)]), mbError, MB_OK, IDOK);
  end;
  if CurStep <> ssPostInstall then
    Exit;
  WizardForm.StatusLabel.Caption := CustomMessage('StartingService');
  Params := '--install';
  // usbip-win2's drivers load after the restart; the service starts on its own then.
  if RestartNeeded then
    Params := Params + ' --no-start';
  if not Exec(ExpandConstant('{app}\NearService.exe'), Params, '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
    SuppressibleMsgBox(FmtMessage(CustomMessage('ServiceFailed'), [IntToStr(Code), ExpandConstant('{app}')]), mbError, MB_OK, IDOK);
end;

function NeedRestart: Boolean;
begin
  Result := RestartNeeded;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
  Command: String;
begin
  if CurUninstallStep <> usUninstall then
    Exit;
  CloseNear;
  // Stops the service, gives the adapter back to Windows' driver and deletes the service. usbip-win2 stays.
  if not Exec(ExpandConstant('{app}\NearService.exe'), '--uninstall', '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
  begin
    UninstallRestartNeeded := True;
    SuppressibleMsgBox(CustomMessage('RestoreLater'), mbInformation, MB_OK, IDOK);
  end;
  if RegQueryStringValue(HKCU, '{#RunKey}', 'Near', Command) and (Pos(Lowercase(ExpandConstant('{app}')), Lowercase(Command)) > 0) then
    RegDeleteValue(HKCU, '{#RunKey}', 'Near');
end;

function UninstallNeedRestart: Boolean;
begin
  Result := UninstallRestartNeeded;
end;
