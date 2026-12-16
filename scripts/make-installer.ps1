# Prepara build\stage con lo que se instala y compila el instalador con Inno Setup (ISCC):
#   dist\tpv-print-service-<versión>-setup.exe
#
# Requiere Windows con Inno Setup 6 (ISCC en la variable ISCC, en el PATH o en su ruta por defecto)
# y los ejecutables ya compilados: cargo build --release --locked
param()
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$manifest = Join-Path $root 'Cargo.toml'

$version = (cargo metadata --color never --no-deps --format-version 1 --manifest-path $manifest | ConvertFrom-Json).packages[0].version
if ($LASTEXITCODE -ne 0) { throw 'cargo metadata ha fallado' }
$release = Join-Path $root 'target\release'
$stage = Join-Path $root 'build\stage'

Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item (Join-Path $release 'tpvprint-service.exe') (Join-Path $stage 'TPVPrintService.exe')
Copy-Item (Join-Path $release 'tpvprint-tray.exe') (Join-Path $stage 'TPVPrintTray.exe')
Copy-Item (Join-Path $root 'installer\tray-task.ps1') $stage
Copy-Item (Join-Path $root 'assets\tpvprint.ico') $stage
Copy-Item (Join-Path $root 'LICENSE') (Join-Path $stage 'LICENSE.txt')

# Licencias de las bibliotecas que van dentro de los .exe (dependencias normales para Windows; las
# de compilación y las macros no se distribuyen).
$meta = cargo metadata --color never --format-version 1 --locked --manifest-path $manifest | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw 'cargo metadata ha fallado' }
# Sin colores: el CI pone CARGO_TERM_COLOR=always y los códigos ANSI se colarían en los nombres.
$tree = cargo tree --locked --color never --manifest-path $manifest --target x86_64-pc-windows-msvc -e normal --prefix none --format '{p}'
if ($LASTEXITCODE -ne 0) { throw 'cargo tree ha fallado' }
$used = $tree | ForEach-Object { $_ -replace "`e\[[0-9;]*m", '' } | Where-Object { $_ -and $_ -notmatch 'proc-macro' } |
  ForEach-Object { ($_ -replace ' \(\*\)$', '') -replace ' \(.*\)$', '' } | Sort-Object -Unique

$sb = [System.Text.StringBuilder]::new()
[void]$sb.AppendLine("TPV Print Service $version incluye estas bibliotecas de código abierto, con sus licencias.")
$count = 0
foreach ($line in $used) {
  $name, $ver = $line -split ' v', 2
  if ($name -eq 'tpv-print-service') { continue }
  $pkg = $meta.packages | Where-Object { $_.name -eq $name -and $_.version -eq $ver } | Select-Object -First 1
  if (-not $pkg) { throw "No se encuentra $line en cargo metadata" }
  $count++
  [void]$sb.AppendLine('')
  [void]$sb.AppendLine('=' * 78)
  [void]$sb.AppendLine("$($pkg.name) $($pkg.version) - $($pkg.license)")
  if ($pkg.repository) { [void]$sb.AppendLine($pkg.repository) }
  [void]$sb.AppendLine('=' * 78)
  $dir = Split-Path $pkg.manifest_path -Parent
  $files = @(Get-ChildItem $dir -File | Where-Object { $_.Name -match '^(LICEN[CS]E|COPYING|NOTICE|COPYRIGHT)' } | Sort-Object Name)
  if ($pkg.license_file) { $files += Get-Item (Join-Path $dir $pkg.license_file) }
  foreach ($f in ($files | Sort-Object FullName -Unique)) {
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine("--- $($f.Name)")
    [void]$sb.AppendLine((Get-Content $f.FullName -Raw))
  }
  if (-not $files) { [void]$sb.AppendLine("(El paquete no incluye el texto de la licencia: $($pkg.license))") }
}
[IO.File]::WriteAllText((Join-Path $stage 'THIRD-PARTY-LICENSES.txt'), $sb.ToString(), [Text.UTF8Encoding]::new($false))
Write-Host "Licencias de $count bibliotecas en THIRD-PARTY-LICENSES.txt"

function Find-Iscc {
  if ($env:ISCC) { return $env:ISCC }
  $cmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
  if ($cmd) { return $cmd.Source }
  foreach ($p in @("${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe", "$env:ProgramFiles\Inno Setup 6\ISCC.exe")) {
    if (Test-Path $p) { return $p }
  }
  throw 'No se encuentra ISCC.exe (Inno Setup 6)'
}

$out = Join-Path $root 'dist'
& (Find-Iscc) "/DAppVersion=$version" "/DStageDir=$stage" "/DOutputDir=$out" (Join-Path $root 'installer\tpvprint.iss')
if ($LASTEXITCODE -ne 0) { throw "ISCC devolvió $LASTEXITCODE" }
$exe = Join-Path $out "tpv-print-service-$version-setup.exe"
Write-Host ("Instalador: dist\{0} ({1:N1} MB)" -f (Split-Path $exe -Leaf), ((Get-Item $exe).Length / 1MB))
