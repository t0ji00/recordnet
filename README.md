# RecordNet (versión pública)

> 🌐 **Este es el repositorio PÚBLICO.** Contiene el código sin datos de ninguna red real: las direcciones, los nombres de equipos y las cuentas de banco son de ejemplo. El desarrollo y la configuración de producción están en un repositorio privado aparte.

Panel de administración para un ISP pequeño de fibra (EPON) con una RouterBOARD MikroTik (RouterOS 7) y una OLT HiOSO. Corre en un servidor Windows de la red y se abre desde el navegador a través de la VPN.

El servidor es un único programa en Rust, sin nada más que instalar, y el frontend es HTML, CSS y JavaScript sin compilar ni frameworks. El mapa usa [Leaflet](https://leafletjs.com), incluido en `local/vendor/`.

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
| `src/main.rs`, `src/service.rs`, `src/tools.rs` | Órdenes de `recordnet`: servidor, servicio de Windows y herramientas |
| `src/server.rs`, `src/http.rs` | Servidor HTTP y API (`/api/...`) |
| `src/router.rs` | Conexión HTTPS con la RB y lista de escrituras permitidas |
| `src/devices.rs`, `src/network.rs`, `src/olt.rs` | Lectura de la RB y la OLT, tráfico en vivo, pings |
| `src/client_usage.rs` | Consumo y caídas de cada cliente |
| `src/service_cuts.rs`, `src/notice_page.rs` | Cortes por falta de pago y página de aviso |
| `src/billing*.rs`, `src/message_templates.rs`, `src/whatsapp_sender.rs` | Facturación y mensajes |
| `src/store.rs`, `src/schema.sql`, `src/connection_vault.rs` | Base de datos SQLite y conexiones cifradas |
| `src/bin/cobros.rs`, `cobros/` | Cobros: libreta de pagos aparte, con su propia base de datos |
| `local/` | Interfaz web (`index.html`, `app.js`, `styles.css`) |
| `windows/instalar.ps1` | Instalación en Windows como tarea programada |

## Compilar

Con [Rust](https://rustup.rs):

```
cargo run                 # panel en http://127.0.0.1:5176
cargo test                # pruebas
node tests/test_local_ui.cjs
```

Para el servidor Windows, desde una Mac (una sola vez: `brew install mingw-w64` y `rustup target add x86_64-pc-windows-gnu`):

```
cargo build --release --target x86_64-pc-windows-gnu
```

## Instalar en Windows

1. Reúne en una carpeta `recordnet.exe`, `cobros.exe`, la carpeta `local/` y `windows/instalar.ps1` (y, si lo usas, `red.json`).
2. En PowerShell como administrador: `powershell -ExecutionPolicy Bypass -File .\instalar.ps1`. Instala en `Documentos\Recordnet`; con `-Destino` eliges otra carpeta (no la pongas en OneDrive: puede dañar la base de datos).
3. Abre `http://<IP-del-servidor>:5176` desde un equipo de la VPN y conecta la RB en **Conexión MikroTik**.

Si había una versión anterior en `C:\RecordNet`, copia sus datos sin borrarla. Si la nueva no arranca, vuelve sola a la anterior; con `-Volver` regresas cuando quieras, con los datos al día. Para archivarla dentro de la carpeta nueva, muévela a `respaldos\version-python\` y `-Volver` la devuelve a su sitio. Antes comprueba que la VPN no lea su archivo `.conf` de la carpeta que mueves. Las direcciones de tu red son parámetros del instalador. Antes de usarlo, cambia también las de ejemplo en `src/rb_access.rs`, `src/devices.rs` y `local/app.js` (la VPN de ejemplo es `10.8.0.0/24`).

Herramientas de mantenimiento: `recordnet ayuda`.

## Datos y secretos

Todo lo que es de tu red queda fuera del repositorio, en `.local/` (ignorada por git):

- La conexión a la RB y a la OLT, cifradas.
- La base de datos SQLite con clientes, cobros y consumo.
- Las llaves y la configuración de la VPN.

Lo que identifica a tu red va en `.local/red.json` (opcional):

```json
{
  "hosts_rb": ["10.8.0.1", "tu-router.sn.mynetname.net"],
  "endpoint_vpn": "203.0.113.10:13231",
  "cuentas_aviso": [{"bank": "BHD", "number": "0000000001"}],
  "logos": {"BHD": "data:image/jpeg;base64,..."}
}
```

`hosts_rb` son las direcciones de tu RB que se validan con la CA guardada en `.local/router-ca.crt`; `logos` son los de los bancos de la página de aviso.

## Licencia

**Uso no comercial.** Puedes ver, usar, modificar y compartir este código para fines no comerciales, según la [PolyForm Noncommercial License 1.0.0](LICENSE.md). No se permite usarlo con fines comerciales, por ejemplo para administrar un ISP que cobra por su servicio, venderlo u ofrecerlo como servicio de pago. Para un uso comercial, pide permiso al autor.

Si compartes el código, incluye la licencia y el aviso del archivo [NOTICE](NOTICE). Este resumen es orientativo: lo que vale es el texto de la licencia.

Leaflet (`local/vendor/`) es de sus autores y conserva su propia licencia, [BSD de 2 cláusulas](local/vendor/LEAFLET-LICENSE.txt).
