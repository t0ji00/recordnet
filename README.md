# RecordNet (versión pública)

> 🌐 **Este es el repositorio PÚBLICO.** Contiene el código sin datos de ninguna red real: las direcciones, los nombres de equipos y las cuentas de banco son de ejemplo. El desarrollo y la configuración de producción están en un repositorio privado aparte.

Panel de administración para un ISP pequeño de fibra (EPON) con una RouterBOARD MikroTik (RouterOS 7) y una OLT HiOSO. Corre en un servidor Windows de la red y se abre desde el navegador a través de la VPN.

Sin frameworks ni dependencias de JavaScript: Python 3 en el servidor (biblioteca estándar más `cryptography`) y un frontend en HTML, CSS y JavaScript sin compilar. El mapa usa [Leaflet](https://leafletjs.com), incluido en `local/vendor/`.

## Qué hace

- **Resumen en tiempo real**: clientes conectados, ONUs, señal, routers que no responden y facturas pendientes.
- **Líneas de internet**: tráfico y ping de cada línea cada 2 segundos, y cambio de la línea de salida de cada cliente.
- **Clientes PPPoE**: alta, edición, planes (perfil o Simple Queue), zona de pago, filtros que se conservan y exportación a CSV.
- **Consumo y caídas**: bajada y subida de cada cliente cada 2 segundos, consumo y caídas (sesión PPPoE y fibra) por día, semana o mes, motivo de cada caída (sin corriente, fibra, router, corte general o hecho desde el panel), lista estable que se ordena al pedirlo, clientes seguidos con gráfica y porcentaje del plan.
- **Mapa de red**:
  - **Mapa real**: calles (OpenStreetMap) o satélite (Esri), con la ubicación de cada cliente y su estado.
  - **Esquema**: recorrido línea → RB → OLT → PON → ONU → cliente.
- **Fibra y equipo**: datos de la ONU (señal, caídas) leídos de la OLT y acceso al router del cliente.
- **Cobros y cortes**:
  - Ciclos por zona (día 15 / día 30), prórrogas con días variables, corte automático a la hora configurada.
  - Página de aviso para los suspendidos, con las cuentas de banco.
- **Facturación y WhatsApp** (opcional): facturas mensuales y plantillas de recordatorio para la API de WhatsApp Cloud.
- **Alertas, tareas programadas y accesos VPN** (WireGuard) a la RB.

## Capturas

Hechas con datos de demostración: los clientes, teléfonos y direcciones son inventados, y algunos datos del equipo están tapados.

**Resumen**

![Resumen con clientes, líneas de internet, RB y OLT](docs/capturas/resumen.png)

**Clientes PPPoE, cobros y cortes**

![Lista de clientes con zona, estado de pago y plan](docs/capturas/clientes.png)

**Consumo y caídas**

![Consumo en vivo, clientes seguidos y motivo de la última caída](docs/capturas/consumo-y-caidas.png)

**Ficha del cliente**

![Ficha del cliente con cobro, línea de internet y consumo](docs/capturas/ficha-cliente.png)

![Consumo por día y motivo de cada caída](docs/capturas/ficha-consumo.png)

**Esquema de red**

![Recorrido de internet a la RB, la OLT, los PON y cada cliente](docs/capturas/esquema-de-red.png)

## Estructura

| Archivo | Para qué |
|---|---|
| `server.py` | Servidor HTTP local y API (`/api/...`) |
| `devices.py` | Lectura de la RB y la OLT, tráfico en vivo, pings |
| `client_usage.py` | Historial de consumo por cliente y totales diarios |
| `client_contacts.py` | Teléfono, dirección y ubicación de cada cliente |
| `service_cuts.py`, `notice_page.py` | Cortes por falta de pago y página de aviso |
| `billing*.py`, `message_templates.py`, `whatsapp_sender.py` | Facturación y mensajes |
| `local/` | Interfaz web (`index.html`, `app.js`, `styles.css`) |
| `windows/` | Instalación como tarea programada en Windows |
| `tests/` | Pruebas (`python -m pytest tests`) |

## Instalar

1. Copia el proyecto en `C:\RecordNet` del servidor Windows (con Python 3.11 o más reciente).
2. En PowerShell como administrador: `powershell -ExecutionPolicy Bypass -File C:\RecordNet\windows\instalar.ps1`.
3. Abre `http://<IP-del-servidor>:5176` desde un equipo de la VPN y conecta la RB en **Conexión MikroTik**.

Antes de usarlo, cambia las direcciones de ejemplo por las de tu red en `windows/instalar.ps1`, `windows/run_service.py`, `server.py`, `rb_access.py`, `devices.py` y `local/app.js` (la VPN de ejemplo es `10.8.0.0/24`).

Para desarrollo: `python run_local.py` reinicia el servidor al guardar cambios.

## Datos y secretos

Todo lo que es de tu red queda fuera del repositorio, en `.local/` (ignorada por git):

- La conexión a la RB y a la OLT, cifradas.
- La base de datos SQLite con clientes, cobros y consumo.
- Las llaves y la configuración de la VPN.

Los logos de los bancos de la página de aviso no se incluyen; ver `bank_logos.py`.

## Pruebas

```
python -m pytest tests
```

## Licencia

**Uso no comercial.** Puedes ver, usar, modificar y compartir este código para fines no comerciales, según la [PolyForm Noncommercial License 1.0.0](LICENSE.md). No se permite usarlo con fines comerciales, por ejemplo para administrar un ISP que cobra por su servicio, venderlo u ofrecerlo como servicio de pago. Para un uso comercial, pide permiso al autor.

Si compartes el código, incluye la licencia y el aviso del archivo [NOTICE](NOTICE). Este resumen es orientativo: lo que vale es el texto de la licencia.

Leaflet (`local/vendor/`) es de sus autores y conserva su propia licencia, [BSD de 2 cláusulas](local/vendor/LEAFLET-LICENSE.txt).
