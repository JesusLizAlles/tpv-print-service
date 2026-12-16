# Prueba completa en Windows (runner de GitHub Actions, como administrador):
#   1. Instala el .exe en silencio y comprueba que el servicio arranca, registrado por el propio
#      ejecutable (sin WinSW) y con las acciones de recuperación de Windows.
#   2. Llama a /health por HTTPS validando el certificado con el almacén de Windows, y con Edge.
#   3. Crea una impresora "Generic / Text Only" en pausa, la comparte como "tickets" e imprime por
#      nombre de Windows y por \\EQUIPO\tickets (lo que hay hoy en la base de datos). Comprueba en el
#      fichero .SPL de la cola que los bytes ESC/POS llegan en bruto.
#      El servicio corre como LocalSystem: así se prueba la cola de Windows con winspool.drv.
#   4. Mide la memoria del servicio en reposo y tras imprimir.
#   5. Desinstala y comprueba que no queda el servicio.
param([Parameter(Mandatory = $true)][string]$Installer)
$ErrorActionPreference = 'Stop'

function Wait-Health([int]$Port, [int]$Seconds = 60) {
  $deadline = (Get-Date).AddSeconds($Seconds)
  while ((Get-Date) -lt $deadline) {
    try { return Invoke-RestMethod -Uri "https://127.0.0.1:$Port/health" -TimeoutSec 5 } catch { Start-Sleep -Seconds 2 }
  }
  Get-Content "$env:ProgramData\TPVPrint\logs\*.log" -Encoding UTF8 -ErrorAction SilentlyContinue | Select-Object -Last 50
  throw "El agente no responde en https://127.0.0.1:$Port/health (¿certificado no confiable o servicio parado?)"
}

function Send-Job($Connection, [string]$Text) {
  $body = @{ connection = $Connection; action = 'print'; lines = @(@{ type = 'text'; content = "$Text`n" }) } | ConvertTo-Json -Depth 5
  Invoke-RestMethod -Method Post -Uri 'https://127.0.0.1:3000/' -ContentType 'application/json' -Body $body -TimeoutSec 60
}

Write-Host '== Instalación silenciosa'
$p = Start-Process -FilePath $Installer -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/LOG=install.log' -Wait -PassThru
if ($p.ExitCode -ne 0) { Get-Content install.log | Select-Object -Last 40; throw "El instalador devolvió $($p.ExitCode)" }
$svc = Get-Service TPVPrintService
# El instalador termina con el servicio en StartPending; se da hasta 30 s para que pase a Running.
try { $svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(30)) } catch { throw "El servicio sigue en $((Get-Service TPVPrintService).Status)" }
$cim = Get-CimInstance Win32_Service -Filter "Name='TPVPrintService'"
Write-Host "Servicio: $($svc.Status) ($($cim.StartName)) $($cim.PathName)"
if ($cim.PathName -notmatch 'TPVPrintService\.exe"? --service$') { throw "El servicio no apunta al agente: $($cim.PathName)" }
if ($cim.StartMode -ne 'Auto') { throw "El servicio no arranca solo con el equipo ($($cim.StartMode))" }
$failure = sc.exe qfailure TPVPrintService | Out-String
if (($failure | Select-String -Pattern 'RESTART' -AllMatches).Matches.Count -lt 3) { Write-Host $failure; throw 'Faltan las acciones de recuperación (reiniciar si se cae)' }

function Show-Memory([string]$When) {
  $proc = Get-CimInstance Win32_Process -Filter "Name='TPVPrintService.exe'" | Select-Object -First 1
  if (-not $proc) { throw 'No se encuentra el proceso TPVPrintService.exe' }
  $p = Get-Process -Id $proc.ProcessId
  Write-Host ("Memoria del servicio ({0}): {1:N1} MB en uso (working set), {2:N1} MB privados, pico {3:N1} MB" -f $When, ($p.WorkingSet64 / 1MB), ($p.PrivateMemorySize64 / 1MB), ($p.PeakWorkingSet64 / 1MB))
}

Write-Host '== HTTPS con certificado de confianza'
$health = Wait-Health 3000
Write-Host ($health | ConvertTo-Json -Compress)
Start-Sleep -Seconds 3
Show-Memory 'en reposo'

Write-Host '== HTTPS en Chromium (Edge): su lector de certificados es más estricto que el de Windows'
$edge = @("${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe", "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $edge) { throw 'No se encuentra Edge en el runner' }
$profileDir = Join-Path $env:RUNNER_TEMP 'edge-e2e'
$errFile = Join-Path $env:RUNNER_TEMP 'edge-e2e.err'
$dom = & $edge --headless=new --disable-gpu --no-first-run "--user-data-dir=$profileDir" --enable-logging=stderr --dump-dom https://127.0.0.1:3000/health 2> $errFile | Out-String
$netError = Select-String -Path $errFile -Pattern 'net_error -\d+|net::ERR_\w+' | Select-Object -First 1
if ($netError -or $dom -notmatch '"ok":true') { Get-Content $errFile | Select-Object -Last 20; throw "Edge no acepta la conexión HTTPS con el agente: $netError" }
Write-Host 'Edge abre https://127.0.0.1:3000 sin errores de certificado'

Write-Host '== Icono de la bandeja'
$tray = "${env:ProgramFiles}\TPV Print Service\TPVPrintTray.exe"
if (-not (Test-Path $tray)) { throw 'No se ha instalado TPVPrintTray.exe' }
$p = Start-Process -FilePath $tray -ArgumentList '--check' -Wait -PassThru
if ($p.ExitCode -ne 0) { throw "TPVPrintTray --check devolvió $($p.ExitCode): el icono no puede leer el estado del agente (TLS, certificado o JSON)" }
if (-not (Get-ScheduledTask -TaskName 'TPVPrintServiceTray' -ErrorAction SilentlyContinue)) { throw 'No se registró la tarea que abre el icono en las sesiones' }
$run = Get-ItemProperty 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Run' -Name TPVPrintServiceTray -ErrorAction SilentlyContinue
if (-not $run) { throw 'No se registró el icono en el inicio de sesión (clave Run)' }
Write-Host "Icono: --check correcto; arranque en sesión registrado ($($run.TPVPrintServiceTray))"

Write-Host '== Permisos: credentials y clave TLS fuera del alcance de Usuarios'
$acl = (Get-Acl "$env:ProgramData\TPVPrint\private").Access | ForEach-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value }
if ($acl -contains 'S-1-5-32-545') { throw 'private\ es legible por Usuarios' }

Write-Host '== Impresora de Windows (en pausa: los trabajos se quedan en la cola para leerlos)'
$out = 'C:\tpvprint-e2e\out.prn'
New-Item -ItemType Directory -Force -Path (Split-Path $out) | Out-Null
Get-Service Spooler | Where-Object Status -ne 'Running' | Start-Service
Add-PrinterDriver -Name 'Generic / Text Only'
Add-PrinterPort -Name $out
Add-Printer -Name 'TPV E2E' -DriverName 'Generic / Text Only' -PortName $out
Set-Printer -Name 'TPV E2E' -Shared $true -ShareName 'tickets'
Get-CimInstance Win32_Printer -Filter "Name='TPV E2E'" | Invoke-CimMethod -MethodName Pause | Out-Null
$spool = Join-Path $env:SystemRoot 'System32\spool\PRINTERS'

function Show-SpoolerState {
  Write-Host '-- Diagnóstico de la cola'
  Get-Printer -Name 'TPV E2E' | Format-List Name, ShareName, PortName, DriverName, PrinterStatus, Datatype | Out-String | Write-Host
  Get-PrintJob -PrinterName 'TPV E2E' -ErrorAction SilentlyContinue | Format-Table Id, DocumentName, Datatype, Size, JobStatus | Out-String | Write-Host
  Get-ChildItem $spool -ErrorAction SilentlyContinue | Format-Table Name, Length, LastWriteTime | Out-String | Write-Host
  Get-WinEvent -LogName 'Microsoft-Windows-PrintService/Admin' -MaxEvents 10 -ErrorAction SilentlyContinue | Format-List TimeCreated, Id, Message | Out-String | Write-Host
}

# El trabajo debe aparecer en la cola de "TPV E2E" con los bytes ESC/POS tal cual (RAW) en su .SPL.
function Assert-Spooled([string]$Marker, [string]$What) {
  $deadline = (Get-Date).AddSeconds(20)
  $found = $false
  do {
    Start-Sleep -Seconds 1
    foreach ($f in Get-ChildItem $spool -Filter '*.SPL' -ErrorAction SilentlyContinue) {
      $bytes = [IO.File]::ReadAllBytes($f.FullName)
      $text = [Text.Encoding]::GetEncoding(28591).GetString($bytes)
      if ($text.Contains($Marker)) {
        if (-not $text.StartsWith([string][char]0x1b + '@')) { Show-SpoolerState; throw "Impresión $What`: los bytes no llegan en bruto (falta ESC @ al principio)" }
        Write-Host "Impresión $What`: $($bytes.Length) bytes en bruto en la cola ($($f.Name))"
        $found = $true
        break
      }
    }
  } while (-not $found -and (Get-Date) -lt $deadline)
  if (-not $found) { Show-SpoolerState; throw "La impresión $What no llegó a la cola de Windows" }
  Get-PrintJob -PrinterName 'TPV E2E' | Remove-PrintJob
  Start-Sleep -Seconds 1
}

$r = Send-Job @{ type = 'windows'; params = 'TPV E2E' } 'POR-NOMBRE'
Write-Host ($r | ConvertTo-Json -Compress)
Assert-Spooled 'POR-NOMBRE' 'por nombre de Windows'

$r = Send-Job @{ type = 'file'; params = "\\$env:COMPUTERNAME\tickets" } 'POR-RECURSO-COMPARTIDO'
Write-Host ($r | ConvertTo-Json -Compress)
Assert-Spooled 'POR-RECURSO-COMPARTIDO' 'por \\EQUIPO\recurso'

Write-Host '== Imagen en el ticket (PNG y JPEG grandes descargados por http)'
$imgDir = Join-Path $env:RUNNER_TEMP 'imgs'
New-Item -ItemType Directory -Force -Path $imgDir | Out-Null
Add-Type -AssemblyName System.Drawing
$bmp = New-Object System.Drawing.Bitmap 1600, 1200
$g = [System.Drawing.Graphics]::FromImage($bmp)
$brush = New-Object System.Drawing.Drawing2D.LinearGradientBrush (New-Object System.Drawing.Rectangle 0, 0, 1600, 1200), ([System.Drawing.Color]::Navy), ([System.Drawing.Color]::Orange), 45
$g.FillRectangle($brush, 0, 0, 1600, 1200)
$bmp.Save((Join-Path $imgDir 'foto.jpg'), [System.Drawing.Imaging.ImageFormat]::Jpeg)
$bmp.Save((Join-Path $imgDir 'logo.png'), [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
$listener = New-Object System.Net.HttpListener
$listener.Prefixes.Add('http://127.0.0.1:8765/')
$listener.Start()
$server = Start-ThreadJob -ArgumentList $listener, $imgDir -ScriptBlock {
  param($listener, $dir)
  while ($listener.IsListening) {
    try { $ctx = $listener.GetContext() } catch { break }
    $bytes = [IO.File]::ReadAllBytes((Join-Path $dir ($ctx.Request.Url.AbsolutePath.TrimStart('/'))))
    $ctx.Response.OutputStream.Write($bytes, 0, $bytes.Length)
    $ctx.Response.Close()
  }
}
foreach ($img in 'logo.png', 'foto.jpg') {
  $body = @{ connection = @{ type = 'windows'; params = 'TPV E2E' }; lines = @(@{ type = 'url_image'; content = "http://127.0.0.1:8765/$img" }, @{ type = 'text'; content = "IMAGEN-$img`n" }) } | ConvertTo-Json -Depth 5
  $r = Invoke-RestMethod -Method Post -Uri 'https://127.0.0.1:3000/' -ContentType 'application/json' -Body $body -TimeoutSec 60
  Write-Host "$img impreso en $($r.ms) ms"
  Assert-Spooled "IMAGEN-$img" "con imagen $img"
}
$listener.Stop(); Remove-Job $server -Force
Show-Memory 'tras imprimir texto e imágenes'

Write-Host '== Historial, vista previa y modo simulación'
$adminHeaders = @{ Origin = 'https://127.0.0.1:3000' }
$jobs = (Invoke-RestMethod https://127.0.0.1:3000/api/admin/jobs).jobs
if (@($jobs | Where-Object { $_.ok -and -not $_.simulated }).Count -lt 2) { throw 'El historial no recoge las impresiones' }
$porJob = $jobs | Where-Object { $_.title -like 'POR-*' } | Select-Object -First 1
$detail = Invoke-RestMethod ("https://127.0.0.1:3000/api/admin/jobs/" + $porJob.id)
if (-not (@($detail.ops) | Where-Object { $_.op -eq 'text' -and $_.text -like 'POR-*' })) { throw 'La vista previa no reconstruye el texto del ticket' }
$imgJob = $jobs | Where-Object { $_.title -eq 'Ticket en imagen' } | Select-Object -First 1
$imgDetail = Invoke-RestMethod ("https://127.0.0.1:3000/api/admin/jobs/" + $imgJob.id)
$imgOp = @($imgDetail.ops) | Where-Object { $_.op -eq 'image' } | Select-Object -First 1
if (-not $imgOp -or $imgOp.width -ne 576) { throw 'La vista previa no reconstruye la imagen del ticket a 576 puntos' }
Invoke-RestMethod -Method Post https://127.0.0.1:3000/api/admin/simulate -Headers $adminHeaders -ContentType 'application/json' -Body '{"minutes":30}' | Out-Null
$before = @(Get-ChildItem $spool -Filter '*.SPL' -ErrorAction SilentlyContinue).Count
$r = Send-Job @{ type = 'windows'; params = 'TPV E2E' } 'SIMULADO'
if (-not $r.simulated) { throw 'En modo simulación la respuesta no lo indica' }
Start-Sleep -Seconds 2
if (@(Get-ChildItem $spool -Filter '*.SPL' -ErrorAction SilentlyContinue).Count -ne $before) { throw 'En modo simulación ha llegado un trabajo a la cola de Windows' }
Invoke-RestMethod -Method Post https://127.0.0.1:3000/api/admin/simulate -Headers $adminHeaders -ContentType 'application/json' -Body '{"minutes":0}' | Out-Null
Write-Host 'Historial con vista previa; en simulación no llega nada a la impresora'

Write-Host '== Reinicio del servicio y acentos en el registro'
Restart-Service TPVPrintService
(Get-Service TPVPrintService).WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
Wait-Health 3000 | Out-Null
$log = Get-Content "$env:ProgramData\TPVPrint\logs\agent.log" -Raw -Encoding UTF8
if ($log -notmatch 'señal de parada') { Write-Host $log; throw 'El registro no muestra bien los acentos (se esperaba «señal de parada»)' }
Write-Host 'Registro en UTF-8 correcto tras reiniciar'

Write-Host '== Desinstalación'
$uninstaller = Get-ChildItem "${env:ProgramFiles}\TPV Print Service\unins*.exe" | Select-Object -First 1
$p = Start-Process -FilePath $uninstaller.FullName -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait -PassThru
if (Get-Service TPVPrintService -ErrorAction SilentlyContinue) { throw 'El servicio sigue registrado tras desinstalar' }
if (Get-ScheduledTask -TaskName 'TPVPrintServiceTray' -ErrorAction SilentlyContinue) { throw 'La tarea del icono sigue registrada tras desinstalar' }
if (Get-ItemProperty 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Run' -Name TPVPrintServiceTray -ErrorAction SilentlyContinue) { throw 'El icono sigue en el inicio de sesión tras desinstalar' }
Write-Host 'OK'
