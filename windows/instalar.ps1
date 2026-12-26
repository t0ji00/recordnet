# Instala RecordNet y Cobros (versión Rust) en este servidor Windows.
# Ejecutar en PowerShell como administrador desde la carpeta del paquete:
#   powershell -ExecutionPolicy Bypass -File .\instalar.ps1            instala o actualiza
#   powershell -ExecutionPolicy Bypass -File .\instalar.ps1 -Volver    regresa a la versión anterior con los datos al día
# Si algo falla durante la instalación, vuelve sola a la versión anterior.
param(
  [string]$Destino = (Join-Path ([Environment]::GetFolderPath('MyDocuments')) 'Recordnet'),
  [string]$Anterior = 'C:\RecordNet',
  [string]$CobrosAnterior = 'C:\Cobros',
  [string]$IP = '10.8.0.3',
  [string]$RedVPN = '10.8.0.0/24',
  [string[]]$EquiposCobros = @('10.8.0.2', '10.8.0.4', '10.8.0.3'),
  [string[]]$RedesClientes = @('192.168.0.0/16', '172.16.0.0/12', '10.0.0.0/8'),
  [switch]$Volver
)
$ErrorActionPreference = 'Stop'
$Tareas = 'RecordNet', 'Cobros'
$Copias = Join-Path $Destino 'respaldos\tareas-anteriores'
$Admins = '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-18:(OI)(CI)F'   # Administradores y SYSTEM

function Parar([string]$Mensaje) { Write-Host "ALTO: $Mensaje No se cambió nada."; exit 1 }
function Escuchando([int]$Puerto) { [bool](Get-NetTCPConnection -LocalPort $Puerto -State Listen -ErrorAction SilentlyContinue) }
function Esperar([scriptblock]$Condicion, [int]$Segundos) {
  for ($i = 0; $i -lt $Segundos; $i++) { if (& $Condicion) { return $true }; Start-Sleep -Seconds 1 }
  return [bool](& $Condicion)
}
function Detener {
  foreach ($t in $Tareas) { Stop-ScheduledTask -TaskName $t -ErrorAction SilentlyContinue }
  Start-Sleep -Seconds 2
  # Python deja procesos hijos: se cierran solo los que salen de estas carpetas.
  $rutas = "$Anterior\.venv\", "$Destino\recordnet.exe", "$Destino\cobros.exe"
  Get-CimInstance Win32_Process | Where-Object { $p = $_; $p.ExecutablePath -and ($rutas | Where-Object { $p.ExecutablePath.StartsWith($_, [StringComparison]::OrdinalIgnoreCase) -or "$($p.CommandLine)".TrimStart('"').StartsWith($_, [StringComparison]::OrdinalIgnoreCase) }) } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  if (-not (Esperar { -not (Escuchando 5176) -and -not (Escuchando 5180) } 20)) { throw 'Los programas anteriores no se cerraron.' }
}
function Copiar-Datos([string]$De, [string]$A) {
  # Con el programa detenido, la carpeta completa (base de datos, claves y conexiones) es una copia coherente.
  robocopy $De $A /E /COPY:DAT /R:2 /W:1 /NFL /NDL /NJH /NJS /NP | Out-Null
  if ($LASTEXITCODE -ge 8) { throw "No se pudieron copiar los datos de $De." }
  $global:LASTEXITCODE = 0
}
function Proteger-Datos([string]$Carpeta) {
  icacls $Carpeta /inheritance:r /grant:r $Admins | Out-Null
  if ($LASTEXITCODE -ne 0) { throw "No se pudieron proteger los datos de $Carpeta." }
}
function Restaurar-Tareas {
  foreach ($t in $Tareas) {
    $xml = Join-Path $Copias "$t.xml"
    if (Test-Path $xml) {
      Register-ScheduledTask -TaskName $t -Xml (Get-Content $xml -Raw) -Force | Out-Null
      Start-ScheduledTask -TaskName $t
    } else { Unregister-ScheduledTask -TaskName $t -Confirm:$false -ErrorAction SilentlyContinue }
  }
}
function Responde([string]$Url) { try { $null = Invoke-RestMethod $Url -TimeoutSec 5; $true } catch { $false } }

$yo = New-Object Security.Principal.WindowsPrincipal ([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $yo.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { Parar 'Abre PowerShell como administrador.' }

if ($Volver) {
  if (-not (Test-Path (Join-Path $Copias 'RecordNet.xml'))) { Parar 'No hay una versión anterior guardada.' }
  Detener
  # Si la versión anterior se archivó dentro de la carpeta nueva, primero vuelve a su sitio.
  $archivo = Join-Path $Destino 'respaldos\version-python'
  foreach ($par in @(@("$archivo\RecordNet", $Anterior), @("$archivo\Cobros", $CobrosAnterior))) {
    if ((Test-Path $par[0]) -and -not (Test-Path $par[1])) { Move-Item $par[0] $par[1] }
  }
  $sello = Get-Date -Format 'yyyyMMdd-HHmmss'
  foreach ($par in @(@("$Destino\.local", "$Anterior\.local"), @("$Destino\cobros-datos", "$CobrosAnterior\datos"))) {
    if ((Test-Path $par[0]) -and (Test-Path $par[1])) {
      Rename-Item $par[1] ((Split-Path $par[1] -Leaf) + "-antes-$sello")
      Copiar-Datos $par[0] $par[1]
    }
  }
  Proteger-Datos "$Anterior\.local"
  Restaurar-Tareas
  Write-Host 'Volvió a funcionar la versión anterior, con los datos al día.'
  exit 0
}

# ---------------------------------------------------------------- comprobaciones, antes de tocar nada
foreach ($f in 'recordnet.exe', 'cobros.exe', 'local\index.html') { if (-not (Test-Path (Join-Path $PSScriptRoot $f))) { Parar "Falta $f junto a este instalador." } }
$Destino = [IO.Path]::GetFullPath($Destino)
foreach ($nube in @($env:OneDrive, $env:OneDriveConsumer, $env:OneDriveCommercial) | Where-Object { $_ }) {
  if ($Destino.StartsWith($nube, [StringComparison]::OrdinalIgnoreCase)) { Parar "$Destino se sincroniza con OneDrive y eso puede dañar la base de datos. Elige otra carpeta con -Destino." }
}
if ($Destino -eq [IO.Path]::GetFullPath($PSScriptRoot)) { Parar 'Descomprime el paquete en otra carpeta y ejecútalo desde ahí.' }
if ($Destino -eq [IO.Path]::GetFullPath($Anterior)) { Parar 'La carpeta nueva debe ser distinta de la anterior.' }

New-Item -ItemType Directory -Force $Destino, $Copias | Out-Null
foreach ($t in $Tareas) {
  $xml = Join-Path $Copias "$t.xml"
  $tarea = Get-ScheduledTask -TaskName $t -ErrorAction SilentlyContinue
  # Solo se guarda la versión anterior de verdad, no la de esta misma carpeta al actualizar.
  if ($tarea -and -not (Test-Path $xml) -and "$($tarea.Actions.Execute)" -notlike "*$Destino*") { Export-ScheduledTask -TaskName $t | Set-Content $xml -Encoding Unicode }
}

try {
  Detener

  # ---------------------------------------------------------------- programa y datos
  $previo = Join-Path $Destino 'respaldos\programa-anterior'
  if (Test-Path "$Destino\recordnet.exe") {
    New-Item -ItemType Directory -Force $previo | Out-Null
    Copy-Item "$Destino\recordnet.exe", "$Destino\cobros.exe" $previo -Force
  }
  Copy-Item "$PSScriptRoot\recordnet.exe", "$PSScriptRoot\cobros.exe" $Destino -Force
  Copy-Item "$PSScriptRoot\local" $Destino -Recurse -Force
  if (-not (Test-Path "$Destino\.local") -and (Test-Path "$Anterior\.local")) { Copiar-Datos "$Anterior\.local" "$Destino\.local" }
  if (-not (Test-Path "$Destino\cobros-datos") -and (Test-Path "$CobrosAnterior\datos")) { Copiar-Datos "$CobrosAnterior\datos" "$Destino\cobros-datos" }
  New-Item -ItemType Directory -Force "$Destino\.local", "$Destino\cobros-datos" | Out-Null
  if (Test-Path "$PSScriptRoot\red.json") { Copy-Item "$PSScriptRoot\red.json" "$Destino\.local\red.json" -Force }

  # El programa corre como SYSTEM: solo un administrador puede cambiarlo. Los datos, además, solo los lee un administrador.
  icacls $Destino /inheritance:r /grant:r $Admins '*S-1-5-32-545:(OI)(CI)RX' | Out-Null
  if ($LASTEXITCODE -ne 0) { throw 'No se pudieron ajustar los permisos de la carpeta.' }
  Proteger-Datos "$Destino\.local"
  Proteger-Datos "$Destino\cobros-datos"

  # ---------------------------------------------------------------- tareas: arrancan con Windows, sin iniciar sesión
  $ajustes = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -StartWhenAvailable
  $cuenta = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
  $inicio = New-ScheduledTaskTrigger -AtStartup
  $panel = New-ScheduledTaskAction -Execute "$Destino\recordnet.exe" -Argument "servicio --bind $IP" -WorkingDirectory $Destino
  $cobros = New-ScheduledTaskAction -Execute "$Destino\cobros.exe" -WorkingDirectory $Destino
  Register-ScheduledTask -TaskName 'RecordNet' -Action $panel -Trigger $inicio -Settings $ajustes -Principal $cuenta -Force | Out-Null
  Register-ScheduledTask -TaskName 'Cobros' -Action $cobros -Trigger $inicio -Settings $ajustes -Principal $cuenta -Force | Out-Null

  # ---------------------------------------------------------------- firewall
  $reglas = @(
    @{ DisplayName = 'RecordNet (VPN)'; LocalPort = 5176; LocalAddress = $IP; RemoteAddress = $RedVPN },
    @{ DisplayName = 'RecordNet aviso morosos'; LocalPort = 8090; RemoteAddress = $RedesClientes },
    @{ DisplayName = 'Cobros 5180'; LocalPort = 5180; RemoteAddress = $EquiposCobros })
  foreach ($r in $reglas) {
    Get-NetFirewallRule -DisplayName $r.DisplayName -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    New-NetFirewallRule @r -Direction Inbound -Protocol TCP -Action Allow -Profile Any | Out-Null
  }

  foreach ($t in $Tareas) { Start-ScheduledTask -TaskName $t }
  if (-not (Esperar { Responde "http://${IP}:5176/api/status" } 45)) { throw 'RecordNet no responde.' }
  if (-not (Esperar { Responde 'http://127.0.0.1:5180/api/salud' } 20)) { throw 'Cobros no responde.' }
} catch {
  Write-Host "FALLO: $($_.Exception.Message)"
  if (Test-Path (Join-Path $Copias 'RecordNet.xml')) {
    foreach ($t in $Tareas) { Stop-ScheduledTask -TaskName $t -ErrorAction SilentlyContinue }
    Restaurar-Tareas
    Write-Host "Se volvió a poner en marcha la versión anterior. Los datos de $Anterior no se tocaron."
  }
  exit 1
}
Write-Host "RecordNet: http://${IP}:5176   Cobros: http://${IP}:5180   Carpeta: $Destino"
Write-Host "Página de aviso: $(if (Escuchando 8090) { 'en marcha' } else { 'NO responde, revisa .local\service.log' })"
Write-Host "La versión anterior sigue en $Anterior. Para regresar a ella: .\instalar.ps1 -Volver"
