use crate::config::Account;
use anyhow::{Context, Result, anyhow, bail};
use async_imap::{Session, types::Flag};
use base64::{Engine, alphabet, engine::{GeneralPurpose, GeneralPurposeConfig, DecodePaddingMode}};
use futures::TryStreamExt;
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Attachment, Mailbox, MultiPart, SinglePart, header::ContentType},
    transport::smtp::authentication::Credentials,
};
use mail_parser::MessageParser;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::{Component, Path, PathBuf}, sync::Arc, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite}, net::TcpStream};

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + std::fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + std::fmt::Debug> Stream for T {}
type Imap = Session<Box<dyn Stream>>;

const MAX_ATTACHMENTS: u64 = 20 * 1024 * 1024;

#[derive(Deserialize, schemars::JsonSchema, Default)]
pub struct Search {
    /// Carpeta tal como la devuelve mail_folders. Por defecto INBOX
    pub folder: Option<String>,
    /// Texto por buscar
    pub query: Option<String>,
    /// Dónde buscar `query`: `all` (por defecto), `from`, `to`, `subject` o `body`
    pub field: Option<String>,
    /// Desde esta fecha, AAAA-MM-DD
    pub since: Option<String>,
    /// Antes de esta fecha, AAAA-MM-DD
    pub before: Option<String>,
    #[serde(default)]
    pub unread_only: bool,
    /// Máximo de mensajes, del más nuevo al más antiguo (por defecto 20, máximo 100)
    pub limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema, Default)]
pub struct Compose {
    #[serde(default)]
    pub to: Vec<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    #[serde(default)]
    pub bcc: Vec<String>,
    /// Opcional al responder: por defecto usa el asunto original con «Re:»
    pub subject: Option<String>,
    /// Cuerpo en texto plano
    pub body: String,
    /// Rutas absolutas de archivos locales por adjuntar (20 MB en total)
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Para responder: uid del mensaje original
    pub reply_to_uid: Option<u32>,
    /// Carpeta del mensaje original. Por defecto INBOX
    pub reply_to_folder: Option<String>,
}

pub struct Prepared {
    message: Message,
    pub summary: String,
}

// ---- Nombres de carpeta en UTF-7 modificado (RFC 3501 §5.1.3) ----

fn utf7() -> GeneralPurpose {
    let alphabet = alphabet::Alphabet::new("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,").unwrap();
    let config = GeneralPurposeConfig::new().with_encode_padding(false).with_decode_padding_mode(DecodePaddingMode::RequireNone);
    GeneralPurpose::new(&alphabet, config)
}

pub fn encode_folder(name: &str) -> String {
    let mut out = String::new();
    let mut pending = String::new();
    let flush = |pending: &mut String, out: &mut String| {
        if !pending.is_empty() {
            let bytes: Vec<u8> = pending.encode_utf16().flat_map(u16::to_be_bytes).collect();
            out.push_str(&format!("&{}-", utf7().encode(bytes)));
            pending.clear();
        }
    };
    for c in name.chars() {
        if matches!(c, ' '..='~') {
            flush(&mut pending, &mut out);
            out.push(c);
            if c == '&' {
                out.push('-');
            }
        } else {
            pending.push(c);
        }
    }
    flush(&mut pending, &mut out);
    out
}

pub fn decode_folder(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let Some(length) = rest[start..].find('-') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let code = &rest[start + 1..start + length];
        if code.is_empty() {
            out.push('&');
        } else if let Ok(bytes) = utf7().decode(code) {
            let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|b| u16::from_be_bytes(*b)).collect();
            out.push_str(&String::from_utf16_lossy(&units));
        } else {
            out.push_str(&rest[start..=start + length]);
        }
        rest = &rest[start + length + 1..];
    }
    out + rest
}

// ---- IMAP ----

async fn connect(account: &Account) -> Result<Imap> {
    let (host, port) = &account.endpoints.imap;
    let tcp = tokio::time::timeout(Duration::from_secs(20), TcpStream::connect((host.as_str(), *port)))
        .await
        .context("tiempo de espera agotado al conectar con el correo")??;
    let stream: Box<dyn Stream> = if account.endpoints.plaintext {
        Box::new(tcp)
    } else {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        #[allow(deprecated)] // usa el proveedor instalado en main
        let config = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(host.clone())?;
        Box::new(tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await?)
    };
    let mut client = async_imap::Client::new(stream);
    client.read_response().await?.context("el servidor de correo cerró la conexión")?;
    client.login(&account.config.mail_address, &account.password).await.map_err(|(error, _)| {
        anyhow!("iCloud rechazó el acceso al correo ({error}); revisa la dirección y la contraseña específica de app con `icloud-mcp login`")
    })
}

/// Abre sesión, ejecuta la operación con un tope de tiempo y cierra.
macro_rules! session {
    ($account:expr, |$imap:ident| $body:expr) => {
        tokio::time::timeout(Duration::from_secs(120), async {
            let mut $imap = connect($account).await?;
            let result: Result<_> = async { $body }.await;
            let _ = $imap.logout().await;
            result
        })
        .await
        .context("tiempo de espera agotado con el correo")?
    };
}

pub async fn check(account: &Account) -> Result<()> {
    session!(account, |imap| Ok(imap.noop().await?))
}

async fn list(imap: &mut Imap) -> Result<Vec<(String, String)>> {
    let names: Vec<_> = imap.list(None, Some("*")).await?.try_collect().await?;
    Ok(names.iter().map(|n| (n.name().to_string(), format!("{:?}", n.attributes()))).collect())
}

/// Carpeta especial según su atributo SPECIAL-USE o, si falta, los nombres que usa iCloud.
async fn special(imap: &mut Imap, attribute: &str, names: &[&str]) -> Result<String> {
    let folders = list(imap).await?;
    folders
        .iter()
        .find(|(_, attributes)| attributes.contains(attribute))
        .or_else(|| names.iter().find_map(|n| folders.iter().find(|(f, _)| f.eq_ignore_ascii_case(n))))
        .map(|(name, _)| name.clone())
        .with_context(|| format!("no encontré la carpeta {attribute}"))
}

async fn trash(imap: &mut Imap) -> Result<String> {
    special(imap, "Trash", &["Deleted Messages", "Trash"]).await
}

pub async fn folders(account: &Account) -> Result<Value> {
    session!(account, |imap| {
        let folders = list(&mut imap).await?;
        Ok(json!(folders.iter().map(|(name, _)| decode_folder(name)).collect::<Vec<_>>()))
    })
}

fn imap_date(text: &str) -> Result<String> {
    let date: chrono::NaiveDate = text.parse().with_context(|| format!("fecha no válida: {text}; usa AAAA-MM-DD"))?;
    Ok(date.format("%d-%b-%Y").to_string())
}

fn criteria(search: &Search, literal_plus: bool) -> Result<String> {
    let mut parts = Vec::new();
    if search.unread_only {
        parts.push("UNSEEN".to_string());
    }
    for (key, date) in [("SINCE", &search.since), ("BEFORE", &search.before)] {
        if let Some(date) = date {
            parts.push(format!("{key} {}", imap_date(date)?));
        }
    }
    let mut prefix = "";
    if let Some(query) = search.query.as_deref().filter(|q| !q.is_empty()) {
        if query.chars().any(char::is_control) {
            bail!("la búsqueda no puede contener saltos de línea");
        }
        let key = match search.field.as_deref().unwrap_or("all") {
            "all" => "TEXT",
            "from" => "FROM",
            "to" => "TO",
            "subject" => "SUBJECT",
            "body" => "BODY",
            other => bail!("campo desconocido: {other}"),
        };
        parts.push(if query.is_ascii() {
            format!("{key} \"{}\"", query.replace('\\', "\\\\").replace('"', "\\\""))
        } else {
            // Fuera de ASCII, IMAP exige un literal con su largo en bytes.
            prefix = "CHARSET UTF-8 ";
            format!("{key} {{{}{}}}\r\n{query}", query.len(), if literal_plus { "+" } else { "" })
        });
    }
    if parts.is_empty() {
        parts.push("ALL".into());
    }
    Ok(prefix.to_string() + &parts.join(" "))
}

fn addresses(list: Option<mail_parser::AddressList<'_>>) -> Vec<String> {
    let Some(list) = list else { return vec![] };
    list.mailboxes()
        .map(|m| match (m.name(), m.address()) {
            (Some(name), Some(address)) => format!("{name} <{address}>"),
            (name, address) => address.or(name).unwrap_or_default().to_string(),
        })
        .collect()
}

pub async fn search(account: &Account, search: &Search) -> Result<Value> {
    let folder = search.folder.as_deref().unwrap_or("INBOX");
    session!(account, |imap| {
        let literal_plus = imap.capabilities().await?.has_str("LITERAL+");
        imap.examine(encode_folder(folder)).await.with_context(|| format!("no pude abrir la carpeta {folder}"))?;
        let mut uids: Vec<u32> = imap.uid_search(criteria(search, literal_plus)?).await?.into_iter().collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        let total = uids.len();
        uids.truncate(search.limit.unwrap_or(20).clamp(1, 100));
        let mut messages = Vec::new();
        if !uids.is_empty() {
            let set = uids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
            let fetched: Vec<_> = imap.uid_fetch(set, "(UID FLAGS BODY.PEEK[HEADER])").await?.try_collect().await?;
            for item in &fetched {
                let Some(uid) = item.uid else { continue };
                let header = item.header().unwrap_or_default();
                let Some(mail) = MessageParser::default().parse(header) else { continue };
                let flags: Vec<_> = item.flags().collect();
                messages.push(json!({
                    "uid": uid, "from": addresses(mail.from()), "to": addresses(mail.to()), "subject": mail.subject(),
                    "date": mail.date().map(|d| d.to_rfc3339()), "read": flags.contains(&Flag::Seen), "flagged": flags.contains(&Flag::Flagged),
                }));
            }
            messages.sort_by_key(|m| std::cmp::Reverse(m["uid"].as_u64()));
        }
        Ok(json!({"folder": folder, "total": total, "messages": messages}))
    })
}

async fn raw(imap: &mut Imap, uid: u32, part: &str) -> Result<Vec<u8>> {
    let items: Vec<_> = imap.uid_fetch(uid.to_string(), format!("(UID {part})")).await?.try_collect().await?;
    items
        .iter()
        .find(|i| i.uid == Some(uid))
        .and_then(|i| i.body().or_else(|| i.header()))
        .map(<[u8]>::to_vec)
        .with_context(|| format!("no existe el mensaje {uid} en esa carpeta"))
}

async fn fetch(account: &Account, folder: &str, uid: u32, part: &str) -> Result<Vec<u8>> {
    session!(account, |imap| {
        imap.examine(encode_folder(folder)).await?;
        raw(&mut imap, uid, part).await
    })
}

pub async fn read(account: &Account, folder: &str, uid: u32, max_chars: usize) -> Result<Value> {
    let data = fetch(account, folder, uid, "BODY.PEEK[]").await?;
    let mail = MessageParser::default().parse(data.as_slice()).context("mensaje ilegible")?;
    let body = mail.body_text(0).unwrap_or_default();
    let attachments: Vec<_> = mail
        .attachments()
        .enumerate()
        .map(|(i, a)| json!({"index": i, "name": a.attachment_name(), "bytes": a.decoded_len()}))
        .collect();
    Ok(json!({
        "uid": uid, "folder": folder, "from": addresses(mail.from()), "to": addresses(mail.to()), "cc": addresses(mail.cc()),
        "subject": mail.subject(), "date": mail.date().map(|d| d.to_rfc3339()),
        "body": body.chars().take(max_chars).collect::<String>(), "truncated": body.chars().count() > max_chars,
        "attachments": attachments,
    }))
}

/// Guarda un adjunto en `directory` sin salir de ella ni sobrescribir.
pub async fn save_attachment(account: &Account, folder: &str, uid: u32, index: usize, directory: &Path) -> Result<Value> {
    let data = fetch(account, folder, uid, "BODY.PEEK[]").await?;
    let mail = MessageParser::default().parse(data.as_slice()).context("mensaje ilegible")?;
    let part = mail.attachments().nth(index).context("ese adjunto no existe")?;
    let path = write_new(directory, part.attachment_name().unwrap_or("adjunto"), &part.decoded())?;
    Ok(json!({"saved": path}))
}

pub fn write_new(directory: &Path, name: &str, content: &[u8]) -> Result<PathBuf> {
    let (mut file, path) = create_file(directory, name)?;
    std::io::Write::write_all(&mut file, content)?;
    Ok(path)
}

/// Crea un archivo nuevo dentro de `directory`, con otro nombre si ya existe.
pub fn create_file(directory: &Path, name: &str) -> Result<(std::fs::File, PathBuf)> {
    let clean: String = name.chars().map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c }).take(120).collect();
    let clean = clean.trim_start_matches(['.', ' ']).trim_end();
    let clean = if clean.is_empty() { "adjunto" } else { clean };
    let (stem, extension) = clean.rsplit_once('.').map_or((clean, String::new()), |(s, e)| (s, format!(".{e}")));
    std::fs::create_dir_all(directory)?;
    for n in 0..1000 {
        let name = if n == 0 { clean.to_string() } else { format!("{stem} ({n}){extension}") };
        let path = directory.join(name);
        match std::fs::File::create_new(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    bail!("demasiados archivos con ese nombre")
}

pub async fn set_flag(account: &Account, folder: &str, uids: &[u32], flag: &str, on: bool) -> Result<Value> {
    let set = uid_set(uids)?;
    session!(account, |imap| {
        imap.select(encode_folder(folder)).await?;
        let command = format!("{}FLAGS ({flag})", if on { "+" } else { "-" });
        let changed: Vec<_> = imap.uid_store(set, command).await?.try_collect().await?;
        Ok(json!({"updated": changed.len()}))
    })
}

fn uid_set(uids: &[u32]) -> Result<String> {
    if uids.is_empty() || uids.len() > 100 {
        bail!("indica entre 1 y 100 uids");
    }
    Ok(uids.iter().map(u32::to_string).collect::<Vec<_>>().join(","))
}

/// EXPUNGE sin UID borraría también mensajes marcados por otros programas.
async fn expunge(imap: &mut Imap, set: &str) -> Result<()> {
    if !imap.capabilities().await?.has_str("UIDPLUS") {
        bail!("el servidor no permite borrar mensajes individuales; no se borró nada");
    }
    let _: Vec<_> = imap.uid_store(set, "+FLAGS (\\Deleted)").await?.try_collect().await?;
    let _: Vec<_> = imap.uid_expunge(set).await?.try_collect().await?;
    Ok(())
}

async fn relocate(imap: &mut Imap, set: &str, target: &str) -> Result<()> {
    if imap.capabilities().await?.has_str("MOVE") {
        return Ok(imap.uid_mv(set, target).await?);
    }
    imap.uid_copy(set, target).await?;
    expunge(imap, set).await
}

pub async fn move_to(account: &Account, folder: &str, uids: &[u32], target: &str) -> Result<Value> {
    let set = uid_set(uids)?;
    session!(account, |imap| {
        imap.select(encode_folder(folder)).await?;
        relocate(&mut imap, &set, &encode_folder(target)).await?;
        Ok(json!({"moved": uids.len(), "to": target}))
    })
}

/// Descripción de lo que se borrará, y si es definitivo (los mensajes ya están en la papelera).
pub async fn describe_deletion(account: &Account, folder: &str, uids: &[u32]) -> Result<(String, bool)> {
    let set = uid_set(uids)?;
    session!(account, |imap| {
        let permanent = trash(&mut imap).await? == encode_folder(folder);
        imap.examine(encode_folder(folder)).await?;
        let items: Vec<_> = imap.uid_fetch(set, "(UID BODY.PEEK[HEADER])").await?.try_collect().await?;
        if items.len() != uids.len() {
            bail!("algunos de esos mensajes ya no están en {folder}; vuelve a buscar");
        }
        let mut text = if permanent {
            format!("Borrar DEFINITIVAMENTE {} mensaje(s) de la papelera. No se puede deshacer:\n", uids.len())
        } else {
            format!("Mover a la papelera {} mensaje(s) de {folder}:\n", uids.len())
        };
        for item in items.iter().take(15) {
            if let Some(mail) = MessageParser::default().parse(item.header().unwrap_or_default()) {
                text += &format!("• {}, de {}\n", mail.subject().unwrap_or("(sin asunto)"), addresses(mail.from()).join(", "));
            }
        }
        if items.len() > 15 {
            text += &format!("… y {} más\n", items.len() - 15);
        }
        Ok((text, permanent))
    })
}

pub async fn delete(account: &Account, folder: &str, uids: &[u32], permanent: bool) -> Result<Value> {
    let set = uid_set(uids)?;
    session!(account, |imap| {
        let trash = trash(&mut imap).await?;
        imap.select(encode_folder(folder)).await?;
        if permanent {
            expunge(&mut imap, &set).await?;
        } else {
            relocate(&mut imap, &set, &trash).await?;
        }
        Ok(json!({"deleted": uids.len(), "permanent": permanent}))
    })
}

// ---- Redacción y envío ----

/// Valida un archivo local que va a salir del equipo; devuelve su nombre y ruta real.
pub fn local_file(path: &str, max: u64) -> Result<(String, PathBuf)> {
    let path = Path::new(path);
    if !path.is_absolute() {
        bail!("usa rutas absolutas para los archivos locales");
    }
    let real = path.canonicalize().with_context(|| format!("no existe {}", path.display()))?;
    // Evita filtrar llaves y configuraciones (~/.ssh, ~/.config, .env...).
    if real.components().any(|c| matches!(c, Component::Normal(n) if n.to_string_lossy().starts_with('.'))) {
        bail!("no envío archivos ocultos ni de carpetas ocultas: {}", real.display());
    }
    let info = real.metadata()?;
    if !info.is_file() || info.len() > max {
        bail!("{} no es un archivo de hasta {} MB", real.display(), max / 1024 / 1024);
    }
    Ok((real.file_name().unwrap().to_string_lossy().into_owned(), real))
}

fn attachment(path: &str) -> Result<(String, Vec<u8>)> {
    let (name, real) = local_file(path, MAX_ATTACHMENTS)?;
    Ok((name, std::fs::read(real)?))
}

pub async fn prepare(account: &Account, compose: &Compose, draft: bool) -> Result<Prepared> {
    let me: Mailbox = account.config.mail_address.parse()?;
    let domain = me.email.domain().to_string();
    let mut builder = Message::builder()
        .from(me.clone())
        .message_id(Some(format!("<{}@{domain}>", uuid::Uuid::new_v4())))
        .date_now();
    let mut subject = compose.subject.clone();
    let mut to = compose.to.clone();

    if let Some(uid) = compose.reply_to_uid {
        let folder = compose.reply_to_folder.as_deref().unwrap_or("INBOX");
        let header = fetch(account, folder, uid, "BODY.PEEK[HEADER]").await?;
        let original = MessageParser::default().parse(header.as_slice()).context("mensaje original ilegible")?;
        if let Some(id) = original.message_id() {
            let id = format!("<{}>", id.trim_matches(['<', '>']));
            builder = builder.in_reply_to(id.clone()).references(id);
        }
        if subject.is_none() {
            let old = original.subject().unwrap_or("");
            subject = Some(if old.to_lowercase().starts_with("re:") { old.into() } else { format!("Re: {old}") });
        }
        if to.is_empty() {
            let list = original.reply_to().or_else(|| original.from());
            to = list.into_iter().flat_map(|l| l.mailboxes().filter_map(|m| m.address().map(String::from)).collect::<Vec<_>>()).collect();
        }
    }
    let subject = subject.context("falta el asunto")?;
    if !draft && to.is_empty() && compose.cc.is_empty() && compose.bcc.is_empty() {
        bail!("falta al menos un destinatario");
    }
    let parse = |a: &String| a.parse::<Mailbox>().with_context(|| format!("dirección no válida: {a}"));
    for address in &to {
        builder = builder.to(parse(address)?);
    }
    for address in &compose.cc {
        builder = builder.cc(parse(address)?);
    }
    for address in &compose.bcc {
        builder = builder.bcc(parse(address)?);
    }
    if draft {
        // Un borrador puede no tener destinatarios y debe conservar las copias ocultas.
        builder = builder.keep_bcc().envelope(lettre::address::Envelope::new(None, vec![me.email.clone()])?);
    }
    let files = compose.attachments.iter().map(|p| attachment(p)).collect::<Result<Vec<_>>>()?;
    if files.iter().map(|(_, d)| d.len() as u64).sum::<u64>() > MAX_ATTACHMENTS {
        bail!("los adjuntos superan 20 MB en total");
    }
    let mut summary = format!("Enviar correo desde {}\nPara: {}\n", account.config.mail_address, to.join(", "));
    for (label, list) in [("CC", &compose.cc), ("CCO", &compose.bcc), ("Adjuntos", &compose.attachments)] {
        if !list.is_empty() {
            summary += &format!("{label}: {}\n", list.join(", "));
        }
    }
    summary += &format!("Asunto: {subject}\n\n{}", compose.body.chars().take(4000).collect::<String>());
    if compose.body.chars().count() > 4000 {
        summary += "\n[… el texto continúa; aquí se muestran 4000 caracteres]";
    }

    let builder = builder.subject(subject);
    let message = if files.is_empty() {
        builder.singlepart(SinglePart::plain(compose.body.clone()))?
    } else {
        let mut parts = MultiPart::mixed().singlepart(SinglePart::plain(compose.body.clone()));
        for (name, data) in files {
            parts = parts.singlepart(Attachment::new(name).body(data, ContentType::parse("application/octet-stream")?));
        }
        builder.multipart(parts)?
    };
    Ok(Prepared { message, summary })
}

async fn append(account: &Account, special_use: &str, names: &[&str], flags: &str, content: Vec<u8>) -> Result<()> {
    session!(account, |imap| {
        let folder = special(&mut imap, special_use, names).await?;
        Ok(imap.append(folder, Some(flags), None, content).await?)
    })
}

pub async fn save_draft(account: &Account, prepared: Prepared) -> Result<Value> {
    append(account, "Drafts", &["Drafts"], "(\\Draft \\Seen)", prepared.message.formatted()).await?;
    Ok(json!({"draft_saved": true}))
}

pub async fn send(account: &Account, prepared: Prepared) -> Result<Value> {
    let (host, port) = &account.endpoints.smtp;
    let transport = if account.endpoints.plaintext {
        AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)?
            .credentials(Credentials::new(account.config.mail_address.clone(), account.password.clone()))
    };
    let transport = transport.port(*port).timeout(Some(Duration::from_secs(60))).build();
    let copy = prepared.message.formatted();
    transport.send(prepared.message).await.context("no pude enviar el correo")?;
    // El correo ya salió: un fallo al guardar la copia no debe parecer un fallo de envío.
    let saved = append(account, "Sent", &["Sent Messages", "Sent"], "(\\Seen)", copy).await;
    Ok(json!({"sent": true, "copy_in_sent": saved.is_ok(), "copy_error": saved.err().map(|e| e.to_string())}))
}

#[cfg(test)]
pub async fn test_create_folders(account: &Account, names: &[&str]) -> Result<()> {
    session!(account, |imap| {
        for name in names {
            imap.create(encode_folder(name)).await?;
        }
        Ok(())
    })
}
