; Instalador de TPV Print Service (Inno Setup 6).
; Lo compila scripts/make-installer.ps1, que define AppVersion, StageDir y OutputDir.
;
; Instalación silenciosa (la usa la actualización automática):
;   tpv-print-service-X.Y.Z-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART [/PORT=3000]
; En una actualización se conserva la configuración (puerto, vinculación) y no se pregunta nada.
;
; Desde la 0.4.0 el agente es un único ejecutable (Rust) que se registra él mismo como servicio:
; ya no lleva node.exe, koffi ni WinSW.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef StageDir
  #define StageDir "..\build\stage"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

#define AppName "TPV Print Service"
#define ServiceId "TPVPrintService"
#define ServiceExe "TPVPrintService.exe"
#define TrayExe "TPVPrintTray.exe"
#define DataDir "{commonappdata}\TPVPrint"

[Setup]
AppId={{1102425C-EB60-45A7-8C15-41C3BC83FF7F}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Set Hotels
AppPublisherURL=https://github.com/JesusLizAlles/tpv-print-service
AppSupportURL=https://github.com/JesusLizAlles/tpv-print-service/issues
VersionInfoVersion={#AppVersion}
DefaultDirName={autopf}\TPV Print Service
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=no
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutputDir}
OutputBaseFilename=tpv-print-service-{#AppVersion}-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=no
SetupLogging=yes
SetupIconFile={#StageDir}\tpvprint.ico
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\{#ServiceExe}
LicenseFile={#StageDir}\LICENSE.txt

[Languages]
Name: "es"; MessagesFile: "compiler:Languages\Spanish.isl"

[Dirs]
Name: "{#DataDir}"
Name: "{#DataDir}\private"
Name: "{#DataDir}\logs"
Name: "{#DataDir}\updates"

[InstallDelete]
; Restos de la versión en Node (0.1.0-0.3.0): node.exe, el agente en JavaScript, koffi, WinSW y el
; icono en C#.
Type: filesandordirs; Name: "{app}\node"
Type: filesandordirs; Name: "{app}\app"
Type: filesandordirs; Name: "{app}\tray"
Type: files; Name: "{app}\TPVPrintService.xml"
Type: files; Name: "{#DataDir}\logs\TPVPrintService.*.log"

[Files]
Source: "{#StageDir}\{#ServiceExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\{#TrayExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\tray-task.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\TPV Print Service\Configurar impresión"; Filename: "{app}\{#TrayExe}"; Parameters: "--open-panel"
Name: "{autoprograms}\TPV Print Service\Icono de estado"; Filename: "{app}\{#TrayExe}"

[Registry]
; Icono junto al reloj en cada inicio de sesión (todos los usuarios).
Root: HKLM; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "TPVPrintServiceTray"; ValueData: """{app}\{#TrayExe}"""; Flags: uninsdeletevalue

[Run]
; Permisos de los datos (SID, para que funcione con Windows en cualquier idioma):
;   TPVPrint\          SYSTEM y Administradores: control total; Usuarios: solo lectura
;   TPVPrint\private\  solo SYSTEM y Administradores (token del agente y clave TLS)
Filename: "{sys}\icacls.exe"; Parameters: """{#DataDir}"" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *S-1-5-32-545:(OI)(CI)RX"; Flags: runhidden waituntilterminated; StatusMsg: "Ajustando permisos…"
Filename: "{sys}\icacls.exe"; Parameters: """{#DataDir}\private"" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F"; Flags: runhidden waituntilterminated
; Configuración, certificado HTTPS y confianza en su CA.
Filename: "{app}\{#ServiceExe}"; Parameters: "setup {code:PortArg}"; Flags: runhidden waituntilterminated; StatusMsg: "Generando la configuración y el certificado…"
; Registrar el servicio (o actualizar su configuración) y arrancarlo.
Filename: "{app}\{#ServiceExe}"; Parameters: "service install"; Flags: runhidden waituntilterminated; StatusMsg: "Registrando el servicio…"
Filename: "{app}\{#ServiceExe}"; Parameters: "service start"; Flags: runhidden waituntilterminated; StatusMsg: "Arrancando el servicio…"
; Icono junto al reloj en las sesiones abiertas (también tras una actualización automática).
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File ""{app}\tray-task.ps1"" -Exe ""{app}\{#TrayExe}"""; Flags: runhidden waituntilterminated; StatusMsg: "Mostrando el icono de estado…"
Filename: "{app}\{#TrayExe}"; Parameters: "--open-panel"; Description: "Abrir el panel de configuración"; Flags: postinstall nowait skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM {#TrayExe}"; Flags: runhidden waituntilterminated; RunOnceId: "KillTray"
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File ""{app}\tray-task.ps1"" -Exe x -Remove"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveTrayTask"
Filename: "{app}\{#ServiceExe}"; Parameters: "service uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallService"
Filename: "{app}\{#ServiceExe}"; Parameters: "teardown"; Flags: runhidden waituntilterminated; RunOnceId: "Teardown"
Filename: "{sys}\schtasks.exe"; Parameters: "/Delete /TN TPVPrintServiceUpdate /F"; Flags: runhidden waituntilterminated; RunOnceId: "DeleteUpdateTask"

[UninstallDelete]
Type: filesandordirs; Name: "{#DataDir}"

[Code]
var
  PortPage: TInputQueryWizardPage;

function ConfigExists: Boolean;
begin
  Result := FileExists(ExpandConstant('{#DataDir}\config.json'));
end;

function ServiceInstalled: Boolean;
var
  ResultCode: Integer;
begin
  Result := Exec(ExpandConstant('{sys}\sc.exe'), 'query {#ServiceId}', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0);
end;

procedure InitializeWizard;
begin
  PortPage := CreateInputQueryPage(wpLicense,
    'Puerto del servicio',
    'Puerto en el que escucha el agente en este equipo.',
    'La web del TPV imprime llamando a https://127.0.0.1:<puerto>. Déjalo en 3000 salvo que esté ocupado. ' +
    'Si lo cambias, pon el mismo valor en «Servicio IP» del terminal en el admin del TPV.');
  PortPage.Add('Puerto:', False);
  PortPage.Values[0] := ExpandConstant('{param:PORT|3000}');
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  // En una actualización se conserva el puerto configurado.
  Result := (PageID = PortPage.ID) and ConfigExists;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  Port: Integer;
begin
  Result := True;
  if CurPageID = PortPage.ID then
  begin
    Port := StrToIntDef(Trim(PortPage.Values[0]), 0);
    if (Port < 1) or (Port > 65535) then
    begin
      MsgBox('El puerto tiene que ser un número entre 1 y 65535.', mbError, MB_OK);
      Result := False;
    end;
  end;
end;

function PortArg(Param: String): String;
begin
  if ConfigExists and (ExpandConstant('{param:PORT|}') = '') then
    Result := ''
  else
    Result := '--port ' + IntToStr(StrToIntDef(Trim(PortPage.Values[0]), 3000));
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  // El icono de la bandeja tiene su .exe abierto: se cierra en todas las sesiones y se vuelve a
  // abrir al terminar (tray-task.ps1).
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM {#TrayExe}', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  // Actualización: parar el servicio para poder sustituir el ejecutable. «net stop» espera a que
  // se pare, sea cual sea el ejecutable instalado (también el WinSW de las versiones en Node).
  if ServiceInstalled then
  begin
    Exec(ExpandConstant('{sys}\net.exe'), 'stop {#ServiceId}', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Sleep(1000);
  end;
end;
