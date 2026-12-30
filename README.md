# icloud-mcp

Servidor MCP local, en Rust, para usar Correo, Calendario, Contactos y Drive de iCloud desde Claude.

- Correo, Calendario y Contactos usan IMAP/SMTP, CalDAV y CardDAV con una contraseña específica de app.
- Drive no tiene API pública: usa la misma API privada que icloud.com, con tu cuenta de Apple y 2FA.
  Apple puede cambiarla sin aviso. El protocolo está portado de
  [pyicloud](https://github.com/timlaing/pyicloud) (licencia MIT, ver [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES)).

## Instalación

1. `cargo build --release`
2. Crea una contraseña específica de app en <https://account.apple.com> (Inicio de sesión y seguridad).
   Requiere autenticación de dos factores.
3. `./target/release/icloud-mcp login`, en tu terminal.
4. Opcional, para Drive: `./target/release/icloud-mcp login-drive`. Pide la contraseña de tu cuenta de Apple
   y un código de verificación.
5. `claude mcp add --scope user icloud -- "$PWD/target/release/icloud-mcp"`, y abre una sesión nueva.

`icloud-mcp status` comprueba la conexión y `icloud-mcp logout` borra los datos de este equipo.

## Herramientas

| Servicio | Leer | Escribir | Piden autorización |
|---|---|---|---|
| Correo | `mail_folders` `mail_search` `mail_read` | `mail_draft` `mail_mark` `mail_move` `mail_save_attachment` | `mail_send` `mail_delete` |
| Calendario | `calendar_list` `calendar_events` | `calendar_create` `calendar_update` | `calendar_delete`, y `calendar_update` si hay invitados |
| Contactos | `contacts_search` | `contacts_create` `contacts_update` | `contacts_delete` |
| Drive | `drive_list` `drive_search` `drive_read` `drive_trash_list` | `drive_download` `drive_upload` `drive_create_folder` `drive_rename` `drive_move` `drive_restore` | `drive_trash` `drive_delete_forever`, y `drive_upload` o `drive_move` si hay carpetas compartidas |

## Seguridad

- La contraseña queda en el llavero del sistema. `~/.config/icloud-mcp/config.json` solo guarda las direcciones.
- La autorización llega por un formulario del cliente MCP o, si no lo admite, por un diálogo de `zenity`.
  El modelo no puede darla con un argumento. Sin respuesta en 3 minutos, no se hace nada.
- La contraseña de tu cuenta de Apple se usa solo en `login-drive` y no se guarda. La sesión de Drive queda
  cifrada en `~/.config/icloud-mcp/drive-session.bin`, con la clave en el llavero: da acceso a tu cuenta en icloud.com hasta que caduque o ejecutes `icloud-mcp logout`.
- La sesión de Drive solo se envía por HTTPS a dominios de Apple.
- Las credenciales DAV solo se envían por HTTPS a `*.icloud.com`.
- No se adjuntan ni se suben archivos ocultos ni de carpetas ocultas (`~/.ssh`, `.env`).

## Límites

- En eventos repetidos, editar y borrar afectan a toda la serie.
- No crea eventos con invitados.
- Drive: el código no llega solo a tus dispositivos; se pide por SMS o se genera en el iPhone. No admite llaves de
  seguridad físicas ni cuentas de China continental. Cuando la sesión caduque, repite `login-drive`.
- Fotos, Notas y Recordatorios no están incluidos.

## Pruebas

    python3 -m venv /tmp/lab && /tmp/lab/bin/pip install radicale pymap aiosmtpd srp
    ICLOUD_TEST_BIN=/tmp/lab/bin cargo test -- --include-ignored

Python solo se usa para los servidores simulados.
