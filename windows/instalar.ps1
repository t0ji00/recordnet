# Instala RecordNet en este servidor Windows. Ejecutar en PowerShell como administrador, desde C:\RecordNet.
$ErrorActionPreference = 'Stop'
$root = 'C:\RecordNet'
Set-Location $root

# 1. Entorno de Python con las dependencias
$py = (Get-Command py -ErrorAction SilentlyContinue).Source
if ($py) { & $py -3 -m venv "$root\.venv" } else { python -m venv "$root\.venv" }
& "$root\.venv\Scripts\python.exe" -m pip install --upgrade pip
& "$root\.venv\Scripts\python.exe" -m pip install -r "$root\requirements.txt"

# 2. La carpeta con secretos (.local): solo Administradores y SYSTEM
icacls "$root\.local" /inheritance:r /grant:r "*S-1-5-32-544:(OI)(CI)F" "*S-1-5-18:(OI)(CI)F" | Out-Null

# 3. Tarea programada: arranca al encender el servidor (sin iniciar sesión) y se reinicia si falla
$action = New-ScheduledTaskAction -Execute "$root\.venv\Scripts\python.exe" -Argument "`"$root\windows\run_service.py`"" -WorkingDirectory $root
$trigger = New-ScheduledTaskTrigger -AtStartup
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -StartWhenAvailable
$principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
Register-ScheduledTask -TaskName 'RecordNet' -Action $action -Trigger $trigger -Settings $settings -Principal $principal -Force | Out-Null

# 4. Firewall de Windows: el puerto de RecordNet solo desde la VPN
Get-NetFirewallRule -DisplayName 'RecordNet (VPN)' -ErrorAction SilentlyContinue | Remove-NetFirewallRule
New-NetFirewallRule -DisplayName 'RecordNet (VPN)' -Direction Inbound -Protocol TCP -LocalPort 5176 -LocalAddress 10.8.0.3 -RemoteAddress 10.8.0.0/24 -Action Allow | Out-Null

Start-ScheduledTask -TaskName 'RecordNet'
Write-Host 'RecordNet instalado. Abre http://10.8.0.3:5176 desde un equipo conectado a la VPN.'
