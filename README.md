# icloud-mcp

Servidor MCP local, en Rust, para usar **Correo, Calendario, Contactos, Drive y Notas de iCloud** desde Claude u
otro cliente MCP. Le hablas a Claude en lenguaje normal y él usa las herramientas:

> ¿Qué tengo esta semana en mi calendario de iCloud?

Se ejecuta en tu equipo y se conecta directamente con Apple, sin servidores intermedios. Lo que Claude lee con
estas herramientas (correos, eventos, archivos, notas) pasa a formar parte de la conversación.

Proyecto no oficial, sin relación con Apple.

- [Requisitos](#requisitos)
- [Instalación](#instalación)
- [Cómo se usa](#cómo-se-usa)
- [Autorizaciones](#autorizaciones)
- [Herramientas](#herramientas)
- [Problemas frecuentes](#problemas-frecuentes)
- [Seguridad y privacidad](#seguridad-y-privacidad)
- [Límites](#límites)
- [Desarrollo](#desarrollo)

## Requisitos

- Linux con escritorio y un llavero compatible con Secret Service, como GNOME Keyring. No se ha probado en macOS ni
  Windows.
- [Rust](https://rustup.rs) para compilarlo. Probado con la versión 1.100.
- Una cuenta de Apple con autenticación de dos factores.
- `zenity`, para pedir autorización si tu cliente MCP no muestra formularios.

## Instalación

### 1. Compilar

```bash
git clone https://github.com/jaeirc/icloud-mcp.git
cd icloud-mcp
cargo build --release
```

### 2. Conectar Correo, Calendario y Contactos

Crea una **contraseña específica de app** en <https://account.apple.com>, en *Inicio de sesión y seguridad >
Contraseñas específicas de apps*. Tiene la forma `abcd-efgh-ijkl-mnop`. Luego ejecuta:

```bash
./target/release/icloud-mcp login
```

Te pedirá tres datos:

| Dato | Qué escribir |
|---|---|
| Cuenta de Apple | El correo con el que entras a tu cuenta; puede ser de Gmail u otro proveedor |
| Dirección @icloud.com | Tu dirección de iCloud (`@icloud.com`, `@me.com` o `@mac.com`) |
| Contraseña específica de app | La que acabas de crear. No se ve al escribirla |

### 3. Conectar Drive y Notas (opcional)

```bash
./target/release/icloud-mcp login-drive
```

Aquí se usa la contraseña **normal** de tu cuenta de Apple, no la específica de app. La misma sesión sirve para Drive y Notas. Después pide un código de 6
dígitos. Puedes escribir el que aparezca en tus dispositivos, recibirlo por SMS con `s1` (o `s2`, según el teléfono) o
crearlo en el iPhone, en *Ajustes > tu nombre > Inicio de sesión y seguridad > Obtener código de verificación*.

### 4. Agregarlo a Claude

En Claude Code:

```bash
claude mcp add --scope user icloud -- "$PWD/target/release/icloud-mcp"
```

Abre una sesión nueva para que cargue las herramientas. En otros clientes MCP, configúralo como servidor `stdio`:

```json
{
  "mcpServers": {
    "icloud": { "command": "/ruta/a/icloud-mcp/target/release/icloud-mcp" }
  }
}
```

### 5. Comprobar

```bash
./target/release/icloud-mcp status
```

```text
✓ Correo: conectado
✓ Calendario: 2 calendarios
✓ Contactos: 120 contactos
✓ Drive: 16 elementos en la raíz
✓ Notas: 40 notas
```

## Cómo se usa

Pide lo que necesitas. Si también tienes conectados Gmail o Google Calendar, di «de iCloud» para evitar confusiones.

**Correo**
- «Muéstrame los correos sin leer de iCloud»
- «Busca el correo del banco de noviembre y guarda el adjunto»
- «Prepara un borrador para responderle a Ana»
- «Envía este archivo a ana@example.com»

**Calendario**
- «¿Qué tengo mañana en iCloud?»
- «Crea un evento el viernes a las 15:00: dentista»
- «Mueve la reunión del martes a las 11»

**Contactos**
- «¿Cuál es el teléfono de Ana Pérez?»
- «Agrega este correo al contacto de Ana»

**Drive**
- «Lista mi carpeta Documents de iCloud Drive»
- «Busca el contrato de arriendo y descárgalo»
- «Sube /home/ana/informe.pdf a Documents»

**Notas**
- «Busca en mis notas la receta del pan»
- «¿Qué me falta en la lista de compras?»
- «Crea una nota con las tareas de esta semana, como lista de pendientes»

Los adjuntos y las descargas quedan en la carpeta `icloud-mcp`, dentro de tu carpeta de Descargas.

### Comandos

| Comando | Qué hace |
|---|---|
| `icloud-mcp login` | Conecta Correo, Calendario y Contactos |
| `icloud-mcp login-drive` | Abre la sesión de Drive y Notas |
| `icloud-mcp status` | Comprueba la conexión con cada servicio |
| `icloud-mcp logout` | Cierra la sesión de Drive y Notas, y borra tus datos de este equipo |
| `icloud-mcp` | Inicia el servidor; lo ejecuta el cliente MCP, no tú |

## Autorizaciones

Enviar y borrar siempre requieren tu aprobación. Aparece un formulario en el cliente MCP o una ventana de escritorio con
el detalle de la acción. Claude no puede aprobarla por ti y, si no respondes en 3 minutos, no se hace nada.

También se pide para editar eventos con invitados y para subir o mover archivos si hay carpetas compartidas.

El resto de los cambios, como crear un evento o una nota, editar un contacto o renombrar un archivo, **no pasa por esta
autorización**. Tu cliente MCP puede pedir su propio permiso antes de usar cada herramienta.

## Herramientas

| Servicio | Leer | Escribir | Piden autorización |
|---|---|---|---|
| Correo | `mail_folders` `mail_search` `mail_read` | `mail_draft` `mail_mark` `mail_move` `mail_save_attachment` | `mail_send` `mail_delete` |
| Calendario | `calendar_list` `calendar_events` | `calendar_create` `calendar_update` | `calendar_delete`, y `calendar_update` si hay invitados |
| Contactos | `contacts_search` | `contacts_create` `contacts_update` | `contacts_delete` |
| Drive | `drive_list` `drive_search` `drive_read` `drive_trash_list` | `drive_download` `drive_upload` `drive_create_folder` `drive_rename` `drive_move` `drive_restore` | `drive_trash` `drive_delete_forever`, y `drive_upload` o `drive_move` si hay carpetas compartidas |
| Notas | `notes_folders` `notes_search` `notes_read` | `notes_create` `notes_move` | `notes_trash` |

## Problemas frecuentes

**«Eso no es una contraseña específica de app»**: `login` no acepta la contraseña normal de tu cuenta. Crea una
específica como se indica en el paso 2.

**Todos los servicios salen con ✗ en `login`**: la contraseña específica no corresponde a esa cuenta o fue revocada.
Al cambiar la contraseña de tu cuenta de Apple se anulan todas las específicas; crea otra.

**Solo falla Correo**: revisa la dirección @icloud.com. Si nunca activaste el correo de iCloud, los demás servicios
funcionan igual.

**«Apple rechazó el correo o la contraseña» en `login-drive`**: usa la contraseña normal. No insistas muchas veces
seguidas, porque Apple puede bloquear la cuenta.

**Drive o Notas piden iniciar sesión otra vez**: la sesión caducó y no se pudo renovar. Repite `login-drive`.

**Con la Protección avanzada de datos activada**: `login-drive` te pedirá aprobar el acceso en uno de tus dispositivos.

**Claude no ve las herramientas**: abre una sesión nueva y revisa la conexión con `claude mcp get icloud`.

## Seguridad y privacidad

- La contraseña específica de app se guarda en el llavero del sistema. `~/.config/icloud-mcp/config.json` contiene solo
  tus direcciones.
- La contraseña de tu cuenta de Apple se usa solo durante `login-drive` y no se guarda.
- La sesión de Drive y Notas se guarda cifrada en `~/.config/icloud-mcp/drive-session.bin`, con la clave en el llavero. Da acceso a
  tu cuenta en icloud.com hasta que caduque o ejecutes `icloud-mcp logout`.
- Las credenciales y la sesión solo se envían, cifradas, a servidores de Apple.
- No se adjuntan ni se suben archivos ocultos ni de carpetas ocultas, como `~/.ssh` o `.env`.
- Los correos, eventos, archivos y notas compartidas pueden contener texto que intente dar órdenes a Claude. Lee el detalle antes de
  autorizar un envío o un borrado.

## Límites

- **Drive y Notas no tienen API pública.** Se usa la misma API privada que icloud.com, y Apple puede cambiarla sin aviso. Correo,
  Calendario y Contactos usan protocolos estándar (IMAP/SMTP, CalDAV y CardDAV) y no dependen de ella.
- Correo: hasta 20 MB de adjuntos por mensaje, en texto plano.
- Calendario: en eventos repetidos, editar y borrar afectan a toda la serie. No crea eventos con invitados.
- Drive: sube archivos de hasta 200 MB y no sobrescribe. La búsqueda es por nombre, no por contenido. No admite llaves de
  seguridad físicas ni cuentas de China continental.
- Notas: no edita notas existentes. Las bloqueadas con contraseña aparecen sin su contenido, y las imágenes, tablas y dibujos
  solo se indican. No escribe en carpetas compartidas ni mueve notas compartidas. No muestra las notas que otra persona
  comparte contigo.
- Fotos y Recordatorios no están incluidos.

## Desarrollo

```bash
python3 -m venv /tmp/lab
/tmp/lab/bin/pip install radicale pymap aiosmtpd srp pyicloud
ICLOUD_TEST_BIN=/tmp/lab/bin cargo test -- --include-ignored
```

Las pruebas usan servidores locales y un iCloud simulado, no tu cuenta. Dos de ellas crean y borran una entrada temporal
en tu llavero. Python solo se usa para esos servidores.

## Créditos

El inicio de sesión web y los protocolos de Drive y Notas están portados de [pyicloud](https://github.com/timlaing/pyicloud),
con licencia MIT. Ver [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES).
