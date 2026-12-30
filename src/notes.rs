//! Notas de iCloud, por la misma API privada (CloudKit) que usa icloud.com.
//!
//! El texto de cada nota es un protobuf comprimido. El formato está portado de pyicloud (licencia
//! MIT). Las notas existentes nunca se reescriben: moverlas solo cambia su carpeta.
use crate::web::Web;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use reqwest::Method;
use serde_json::{Value, json};
use std::{collections::HashMap, io::{Read, Write}};
use tokio::sync::Mutex;

const BASE: &str = "/database/1/com.apple.notes/production/private";
const DEFAULT: &str = "DefaultFolder-CloudKit";
const TRASH: &str = "TrashFolder-CloudKit";
const MAX_DOCUMENT: u64 = 20 * 1024 * 1024;
const MAX_NEW: usize = 64 * 1024;
const OBJECT: char = '\u{fffc}';
const LOCKED: &str = "PasswordProtectedNote";

// Estilos de párrafo de Apple.
const TITLE: u64 = 0;
const BODY: u64 = 3;
const BULLET: u64 = 100;
const DASH: u64 = 101;
const NUMBER: u64 = 102;
const CHECK: u64 = 103;

/// Texto de las notas ya leídas, por id, con su versión.
pub type Cache = Mutex<HashMap<String, (String, String)>>;

// ---- CloudKit ----

async fn post(web: &Web, path: &str, body: &Value) -> Result<Value> {
    let extra = [("remapEnums", "true".to_string()), ("getCurrentSyncToken", "true".to_string())];
    web.call(Method::POST, "ckdatabasews", &format!("{BASE}{path}"), &extra, Some(body), false).await
}

/// CloudKit responde 200 aunque un elemento falle; el error va dentro.
fn failure(item: &Value) -> Option<String> {
    let code = item["serverErrorCode"].as_str()?;
    Some(match code {
        "NOT_FOUND" | "UNKNOWN_ITEM" => "ese elemento ya no existe en Notas".into(),
        "CONFLICT" => "la nota cambió mientras tanto; vuelve a leerla e inténtalo de nuevo".into(),
        "ZONE_NOT_FOUND" => "tu cuenta no tiene notas en iCloud".into(),
        code => format!("Notas respondió {code}"),
    })
}

/// Todos los elementos de los tipos pedidos, incluidas las subcarpetas.
async fn all(web: &Web, types: &[&str], keys: &[&str]) -> Result<Vec<Value>> {
    let mut found: HashMap<String, Value> = HashMap::new();
    let mut token = Value::Null;
    for _ in 0..200 {
        let mut zone = json!({
            "zoneID": {"zoneName": "Notes", "zoneType": "REGULAR_CUSTOM_ZONE"},
            "desiredRecordTypes": types, "desiredKeys": keys, "reverse": false,
        });
        if !token.is_null() {
            zone["syncToken"] = token.clone();
        }
        let mut reply = post(web, "/changes/zone", &json!({"zones": [zone]})).await?;
        let mut zone = reply["zones"][0].take();
        if let Some(error) = failure(&zone) {
            bail!(error);
        }
        for record in zone["records"].as_array_mut().context("iCloud no entregó las notas")?.drain(..) {
            if let Some(error) = failure(&record) {
                bail!(error);
            }
            let id = record["recordName"].as_str().unwrap_or_default().to_string();
            // Un mismo elemento puede llegar varias veces; vale la última.
            if record["deleted"] == json!(true) {
                found.remove(&id);
            } else if types.iter().any(|t| record["recordType"] == json!(t)) {
                found.insert(id, record);
            }
        }
        if zone["moreComing"] != json!(true) {
            return Ok(found.into_values().collect());
        }
        if zone["syncToken"] == token {
            break;
        }
        token = zone["syncToken"].take();
    }
    bail!("iCloud no terminó de entregar las notas")
}

async fn lookup(web: &Web, ids: &[String]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for chunk in ids.chunks(100) {
        let records: Vec<Value> = chunk.iter().map(|id| json!({"recordName": id})).collect();
        let mut reply = post(web, "/records/lookup", &json!({"records": records, "zoneID": {"zoneName": "Notes"}})).await?;
        out.append(reply["records"].as_array_mut().context("iCloud no entregó las notas")?);
    }
    Ok(out)
}

async fn one(web: &Web, id: &str) -> Result<Value> {
    let record = lookup(web, &[id.to_string()]).await?.into_iter().next().context("ese elemento ya no existe en Notas")?;
    match failure(&record) {
        Some(error) => bail!(error),
        None if record["deleted"] == json!(true) => bail!("ese elemento ya no existe en Notas"),
        None => Ok(record),
    }
}

async fn modify(web: &Web, operation: Value) -> Result<Value> {
    let mut reply = post(web, "/records/modify", &json!({"operations": [operation], "zoneID": {"zoneName": "Notes"}})).await?;
    let record = reply["records"][0].take();
    match failure(&record) {
        Some(error) => bail!(error),
        None if record["recordName"].is_null() => bail!("iCloud no confirmó el cambio; revisa la nota antes de repetirlo"),
        None => Ok(record),
    }
}

fn field<'a>(record: &'a Value, name: &str) -> &'a Value {
    &record["fields"][name]["value"]
}

/// Los campos «Encrypted» llegan ya descifrados, en base64.
fn plain(record: &Value, name: &str) -> Option<String> {
    String::from_utf8(B64.decode(field(record, name).as_str()?).ok()?).ok()
}

fn folder_of(record: &Value) -> Option<&str> {
    field(record, "Folder")["recordName"].as_str().or_else(|| field(record, "Folders")[0]["recordName"].as_str())
}

fn deleted(record: &Value) -> bool {
    field(record, "Deleted").as_i64().is_some_and(|d| d != 0)
}

fn is_shared(record: &Value) -> bool {
    !record["share"].is_null() || record["participants"].as_array().is_some_and(|p| !p.is_empty())
}

fn date(record: &Value, name: &str) -> Option<String> {
    let date = chrono::DateTime::from_timestamp_millis(field(record, name).as_i64()?)?;
    Some(date.with_timezone(&chrono::Local).to_rfc3339_opts(chrono::SecondsFormat::Secs, false))
}

// ---- Protobuf mínimo ----

enum Wire<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

struct Fields<'a>(&'a [u8]);

fn varint(data: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (first, rest) = data.split_first()?;
        *data = rest;
        value |= u64::from(first & 0x7f) << shift;
        if first & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

impl<'a> Iterator for Fields<'a> {
    type Item = Option<(u64, Wire<'a>)>;

    /// `Some(None)` indica datos dañados.
    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let mut read = || {
            let key = varint(&mut self.0)?;
            let size = match key & 7 {
                0 => return Some((key >> 3, Wire::Number(varint(&mut self.0)?))),
                1 => 8,
                2 => usize::try_from(varint(&mut self.0)?).ok()?,
                5 => 4,
                _ => return None,
            };
            let (value, rest) = self.0.split_at_checked(size)?;
            self.0 = rest;
            Some((key >> 3, Wire::Bytes(value)))
        };
        let item = read();
        if item.is_none() {
            self.0 = &[];
        }
        Some(item)
    }
}

fn fields(data: &[u8]) -> Result<Vec<(u64, Wire<'_>)>> {
    Fields(data).collect::<Option<_>>().context("la nota tiene un formato que no reconozco")
}

fn message(data: &[u8], number: u64) -> Result<&[u8]> {
    fields(data)?
        .into_iter()
        .find_map(|(n, w)| match w {
            Wire::Bytes(b) if n == number => Some(b),
            _ => None,
        })
        .context("la nota tiene un formato que no reconozco")
}

#[derive(Default)]
struct Message(Vec<u8>);

impl Message {
    fn varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.0.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn number(mut self, field: u64, value: u64) -> Self {
        self.varint(field << 3);
        self.varint(value);
        self
    }

    fn bytes(mut self, field: u64, value: &[u8]) -> Self {
        self.varint(field << 3 | 2);
        self.varint(value.len() as u64);
        self.0.extend(value);
        self
    }
}

// ---- Leer el texto ----

#[derive(Clone, Default)]
struct Style {
    kind: Option<u64>,
    indent: usize,
    done: bool,
}

/// Tramo de texto con el mismo formato. `length` está en unidades UTF-16.
struct Run {
    length: usize,
    style: Style,
    link: Option<String>,
    object: Option<(String, String)>,
}

fn run(data: &[u8]) -> Result<Run> {
    let string = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let mut run = Run { length: 0, style: Style::default(), link: None, object: None };
    for item in fields(data)? {
        match item {
            (1, Wire::Number(n)) => run.length = n as usize,
            (2, Wire::Bytes(style)) => {
                for item in fields(style)? {
                    match item {
                        (1, Wire::Number(n)) => run.style.kind = Some(n),
                        (4, Wire::Number(n)) => run.style.indent = n.min(10) as usize,
                        (5, Wire::Bytes(check)) => {
                            run.style.done = fields(check)?.iter().any(|f| matches!(f, (2, Wire::Number(1))));
                        }
                        _ => {}
                    }
                }
            }
            (9, Wire::Bytes(link)) => run.link = Some(string(link)),
            (12, Wire::Bytes(info)) => {
                let (mut id, mut kind) = (String::new(), String::new());
                for item in fields(info)? {
                    match item {
                        (1, Wire::Bytes(b)) => id = string(b),
                        (2, Wire::Bytes(b)) => kind = string(b),
                        _ => {}
                    }
                }
                run.object = Some((id, kind));
            }
            _ => {}
        }
    }
    Ok(run)
}

pub struct Document {
    text: Vec<u16>,
    runs: Vec<Run>,
}

impl Document {
    pub fn parse(compressed: &[u8]) -> Result<Self> {
        let mut data = Vec::new();
        let read = if compressed.starts_with(&[0x1f, 0x8b]) {
            flate2::read::GzDecoder::new(compressed).take(MAX_DOCUMENT + 1).read_to_end(&mut data)
        } else {
            flate2::read::ZlibDecoder::new(compressed).take(MAX_DOCUMENT + 1).read_to_end(&mut data)
        };
        read.context("no pude descomprimir la nota")?;
        if data.len() as u64 > MAX_DOCUMENT {
            bail!("la nota es demasiado grande");
        }
        let note = message(message(&data, 2)?, 3)?;
        let (mut text, mut runs) = (Vec::new(), Vec::new());
        for item in fields(note)? {
            match item {
                (2, Wire::Bytes(b)) => text = String::from_utf8_lossy(b).encode_utf16().collect(),
                (5, Wire::Bytes(b)) => runs.push(run(b)?),
                _ => {}
            }
        }
        Ok(Self { text, runs })
    }

    /// Etiquetas y menciones, cuyo texto se guarda aparte.
    fn tokens(&self) -> Vec<String> {
        self.runs.iter().filter_map(|r| r.object.as_ref()).filter(|(_, kind)| kind.contains("inlinetextattachment")).map(|(id, _)| id.clone()).collect()
    }

    /// Texto con las listas al estilo Markdown. `labels` traduce los objetos incrustados.
    pub fn render(&self, labels: &HashMap<String, String>) -> String {
        let mut out = String::new();
        let mut counters = [0usize; 11];
        let (mut position, mut line_start) = (0, true);
        for run in &self.runs {
            let end = (position + run.length).min(self.text.len());
            let piece = String::from_utf16_lossy(&self.text[position..end]);
            position = end;
            for (i, part) in piece.split_inclusive('\n').enumerate() {
                if line_start {
                    let indent = run.style.indent;
                    if run.style.kind != Some(NUMBER) {
                        counters = [0; 11];
                    }
                    let mark = match run.style.kind {
                        Some(BULLET | DASH) => "- ".into(),
                        Some(NUMBER) => {
                            counters[indent] += 1;
                            counters[indent + 1..].fill(0);
                            format!("{}. ", counters[indent])
                        }
                        Some(CHECK) => if run.style.done { "- [x] " } else { "- [ ] " }.into(),
                        _ => String::new(),
                    };
                    if !mark.is_empty() {
                        out += &"  ".repeat(indent);
                        out += &mark;
                    }
                }
                let label = run.object.as_ref().map(|(id, kind)| labels.get(id).cloned().unwrap_or_else(|| describe(kind)));
                out += &part.replace(OBJECT, label.as_deref().unwrap_or("[adjunto]")).replace('\u{2028}', "\n");
                line_start = part.ends_with('\n');
                if let Some(link) = run.link.as_ref().filter(|l| i == 0 && part.trim() != l.as_str() && !part.trim().is_empty()) {
                    let cut = out.trim_end_matches('\n').len();
                    out.insert_str(cut, &format!(" ({link})"));
                }
            }
        }
        // Texto que ningún tramo describe: se muestra igual, sin formato.
        out += &String::from_utf16_lossy(&self.text[position..]);
        out.trim_end().to_string()
    }
}

fn describe(kind: &str) -> String {
    match kind {
        "com.apple.notes.table" => "[tabla]",
        "public.url" => "[enlace]",
        k if k.contains("drawing") || k.contains("paper") => "[dibujo]",
        k if k.contains("inlinetextattachment") => "[etiqueta]",
        k if ["jpeg", "png", "heic", "image", "gif", "tiff"].iter().any(|i| k.contains(i)) => "[imagen]",
        k if k.contains("pdf") => "[PDF]",
        k if k.contains("audio") || k.contains("m4a") => "[audio]",
        k if k.contains("gallery") => "[documento escaneado]",
        _ => "[adjunto]",
    }
    .into()
}

/// Descarga y convierte el texto de una nota sin bloquear.
async fn body(web: &Web, record: &Value) -> Result<String> {
    let compressed = match field(record, "TextDataEncrypted").as_str() {
        Some(data) => B64.decode(data)?,
        // Las notas muy largas guardan el texto en un archivo aparte.
        None => match field(record, "TextDataAsset")["downloadURL"].as_str() {
            Some(url) => {
                let response = web.download(&url.replace("${f}", "nota")).await?;
                if response.content_length().is_some_and(|n| n > MAX_DOCUMENT) {
                    bail!("la nota es demasiado grande");
                }
                response.bytes().await?.to_vec()
            }
            None => return Ok(String::new()),
        },
    };
    let document = Document::parse(&compressed)?;
    let mut labels = HashMap::new();
    let tokens = document.tokens();
    if !tokens.is_empty() {
        for token in lookup(web, &tokens).await? {
            if let (Some(id), Some(text)) = (token["recordName"].as_str(), plain(&token, "AltTextEncrypted")) {
                labels.insert(id.to_string(), text);
            }
        }
    }
    Ok(document.render(&labels))
}

// ---- Escribir una nota nueva ----

/// Reconoce al inicio de la línea `- [ ]`, `- [x]`, `- ` y `# `; dos espacios son un nivel de lista.
fn line_style(line: &str) -> (Style, &str) {
    let text = line.trim_start_matches(' ');
    let indent = ((line.len() - text.len()) / 2).min(8);
    let style = |kind, done| Style { kind: Some(kind), indent, done };
    for (mark, kind, done) in [("- [ ] ", CHECK, false), ("- [x] ", CHECK, true), ("- [X] ", CHECK, true), ("- ", DASH, false)] {
        if let Some(rest) = text.strip_prefix(mark).filter(|r| !r.trim().is_empty()) {
            return (style(kind, done), rest);
        }
    }
    (Style { kind: Some(BODY), ..Default::default() }, line)
}

/// Devuelve el documento comprimido y el resumen que muestra la lista de notas.
pub fn compose(title: &str, text: &str) -> Result<(Vec<u8>, String)> {
    let text = text.replace("\r\n", "\n");
    if title.trim().is_empty() || title.contains('\n') {
        bail!("el título debe ser una sola línea, no vacía");
    }
    if title.chars().chain(text.chars()).any(|c| c == OBJECT || (c.is_control() && !matches!(c, '\n' | '\t'))) {
        bail!("el texto contiene caracteres de control que Notas no admite");
    }
    if title.len() + text.len() > MAX_NEW {
        bail!("la nota supera los 64 KB");
    }
    let mut lines = vec![(Style { kind: Some(TITLE), ..Default::default() }, title)];
    let text = text.trim_end_matches('\n');
    if !text.is_empty() {
        lines.push((Style { kind: Some(BODY), ..Default::default() }, ""));
        lines.extend(text.split('\n').map(line_style));
    }
    let snippet = lines.iter().skip(1).flat_map(|(_, l)| l.split_whitespace()).collect::<Vec<_>>().join(" ");
    let snippet = if snippet.is_empty() { "No additional text".into() } else { snippet.chars().take(200).collect() };

    let content: String = lines.iter().map(|(_, l)| format!("{l}\n")).collect();
    let mut note = Message::default().bytes(2, content.as_bytes());
    let length = content.encode_utf16().count() as u64;
    // Historial inicial: comienzo, contenido y fin.
    for (replica, clock, size, child) in [(0, 0, 0, Some(1)), (1, 0, length, Some(2)), (0, u64::from(u32::MAX), 0, None)] {
        let id = Message::default().number(1, replica).number(2, clock).0;
        let mut span = Message::default().bytes(1, &id).number(2, size).bytes(3, &id);
        if let Some(child) = child {
            span = span.number(5, child);
        }
        note = note.bytes(3, &span.0);
    }
    let clock = |n| Message::default().number(1, n).0;
    let replica = Message::default().bytes(1, uuid::Uuid::new_v4().as_bytes()).bytes(2, &clock(length)).bytes(2, &clock(1)).0;
    note = note.bytes(4, &Message::default().bytes(1, &replica).0);
    for (style, line) in &lines {
        let kind = style.kind.unwrap();
        let mut paragraph = Message::default().number(1, kind).number(2, 4);
        if style.indent > 0 {
            paragraph = paragraph.number(4, style.indent as u64);
        }
        if kind == CHECK {
            let check = Message::default().bytes(1, uuid::Uuid::new_v4().as_bytes()).number(2, style.done.into());
            paragraph = paragraph.bytes(5, &check.0);
        }
        note = note.bytes(5, &Message::default().number(1, line.encode_utf16().count() as u64 + 1).bytes(2, &paragraph.0).0);
    }
    let document = Message::default().number(1, 0).number(2, 0).bytes(3, &note.0);
    let store = Message::default().number(1, 0).bytes(2, &document.0);
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    zlib.write_all(&store.0)?;
    Ok((zlib.finish()?, snippet))
}

// ---- Carpetas ----

struct Folders(HashMap<String, Value>);

impl Folders {
    async fn load(web: &Web) -> Result<Self> {
        let records = all(web, &["Folder"], &["TitleEncrypted", "ParentFolder", "Deleted"]).await?;
        Ok(Self(records.into_iter().filter(|r| !deleted(r)).map(|r| (r["recordName"].as_str().unwrap_or_default().to_string(), r)).collect()))
    }

    /// La carpeta y las que la contienen, de adentro hacia afuera.
    fn chain(&self, id: &str) -> Vec<&Value> {
        let mut out: Vec<&Value> = Vec::new();
        let mut next = Some(id);
        while let Some(record) = next.and_then(|id| self.0.get(id)).filter(|_| out.len() < 32) {
            out.push(record);
            next = field(record, "ParentFolder")["recordName"].as_str();
        }
        out
    }

    fn path(&self, id: &str) -> String {
        let label = |r: &Value| match r["recordName"].as_str() {
            Some(TRASH) => "Eliminadas recientemente".into(),
            Some(DEFAULT) => "Notas".into(),
            _ => plain(r, "TitleEncrypted").unwrap_or_else(|| "(sin nombre)".into()),
        };
        match id {
            TRASH => return "Eliminadas recientemente".into(),
            DEFAULT => return "Notas".into(),
            _ => {}
        }
        let names: Vec<String> = self.chain(id).into_iter().rev().map(label).collect();
        if names.is_empty() { "(carpeta desconocida)".into() } else { names.join("/") }
    }

    /// Una carpeta propia y no compartida donde se puede escribir.
    fn target(&self, id: &str) -> Result<()> {
        if id == TRASH {
            bail!("para eliminar una nota usa notes_trash");
        }
        if !self.0.contains_key(id) {
            bail!("esa carpeta no existe; usa el folder_id que devuelve notes_folders");
        }
        if self.chain(id).into_iter().any(is_shared) {
            bail!("esa carpeta está compartida y este programa no escribe en carpetas compartidas de Notas");
        }
        Ok(())
    }
}

const SUMMARY: [&str; 7] = ["TitleEncrypted", "SnippetEncrypted", "ModificationDate", "Deleted", "Folder", "Folders", "IsPinned"];

pub async fn folders(web: &Web) -> Result<Value> {
    let folders = Folders::load(web).await?;
    let notes = all(web, &["Note", LOCKED], &["Folder", "Folders", "Deleted"]).await?;
    let mut count: HashMap<&str, usize> = HashMap::new();
    for note in notes.iter().filter(|n| !deleted(n)) {
        *count.entry(folder_of(note).unwrap_or("")).or_default() += 1;
    }
    let mut out: Vec<Value> = folders
        .0
        .iter()
        .map(|(id, r)| json!({"folder_id": id, "path": folders.path(id), "notes": count.get(id.as_str()).unwrap_or(&0), "shared": folders.chain(id).into_iter().any(is_shared) || is_shared(r)}))
        .collect();
    out.sort_by_key(|f| (f["folder_id"] == json!(TRASH), f["path"].as_str().unwrap_or("").to_lowercase()));
    Ok(json!(out))
}

fn summary(note: &Value, folders: &Folders) -> Value {
    json!({
        "note_id": note["recordName"], "title": plain(note, "TitleEncrypted"), "snippet": plain(note, "SnippetEncrypted"),
        "folder": folder_of(note).map(|f| folders.path(f)), "modified": date(note, "ModificationDate"),
        "locked": note["recordType"] == json!(LOCKED), "shared": is_shared(note),
    })
}

/// Sin `query`, las más recientes. Con ella, busca todas las palabras en el título y el texto.
pub async fn search(web: &Web, cache: &Cache, query: &str, folder: Option<&str>, limit: usize) -> Result<Value> {
    let folders = Folders::load(web).await?;
    let mut notes = all(web, &["Note", LOCKED], &SUMMARY).await?;
    notes.retain(|n| {
        let at = folder_of(n).unwrap_or("");
        // La papelera solo aparece si se pide.
        !deleted(n) && folder.map_or(at != TRASH, |f| folders.chain(at).iter().any(|r| r["recordName"] == json!(f)) || at == f)
    });
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(Into::into).collect();
    let mut unread = 0;
    if !words.is_empty() {
        let mut cache = cache.lock().await;
        let version = |n: &Value| n["recordChangeTag"].as_str().unwrap_or_default().to_string();
        let id = |n: &Value| n["recordName"].as_str().unwrap_or_default().to_string();
        let missing: Vec<String> = notes
            .iter()
            .filter(|n| n["recordType"] != json!(LOCKED) && cache.get(&id(n)).is_none_or(|(tag, _)| *tag != version(n)))
            .map(id)
            .collect();
        for record in lookup(web, &missing).await? {
            match body(web, &record).await {
                Ok(text) if failure(&record).is_none() => {
                    cache.insert(id(&record), (version(&record), text));
                }
                _ => unread += 1,
            }
        }
        notes.retain(|n| {
            let text = cache.get(&id(n)).map_or("", |(_, t)| t.as_str());
            let text = format!("{} {text}", plain(n, "TitleEncrypted").unwrap_or_default()).to_lowercase();
            words.iter().all(|w| text.contains(w))
        });
    }
    notes.sort_by_key(|n| std::cmp::Reverse(field(n, "ModificationDate").as_i64()));
    let shown: Vec<Value> = notes.iter().take(limit).map(|n| summary(n, &folders)).collect();
    Ok(json!({"total": notes.len(), "unreadable": unread, "notes": shown}))
}

fn note(record: Value) -> Result<Value> {
    if record["recordType"] != json!("Note") && record["recordType"] != json!(LOCKED) || deleted(&record) {
        bail!("ese id no corresponde a una nota; usa el que devuelve notes_search");
    }
    Ok(record)
}

pub async fn read(web: &Web, id: &str, max_chars: usize) -> Result<Value> {
    let record = note(one(web, id).await?)?;
    let folders = Folders::load(web).await?;
    let mut out = summary(&record, &folders);
    out["created"] = json!(date(&record, "CreationDate"));
    if record["recordType"] == json!(LOCKED) {
        out["text"] = Value::Null;
        out["notice"] = json!("La nota está bloqueada con contraseña; ábrela en tu iPhone o Mac.");
        return Ok(out);
    }
    let text = body(web, &record).await?;
    out["truncated"] = json!(text.chars().count() > max_chars);
    out["text"] = json!(text.chars().take(max_chars).collect::<String>());
    Ok(out)
}

fn reference(folder: &str) -> Value {
    json!({"recordName": folder, "action": "VALIDATE", "zoneID": {"zoneName": "Notes"}})
}

pub async fn create(web: &Web, title: &str, text: &str, folder: Option<&str>) -> Result<Value> {
    let folder = folder.unwrap_or(DEFAULT);
    let (document, snippet) = compose(title, text)?;
    let folders = Folders::load(web).await?;
    folders.target(folder)?;
    let (id, now) = (uuid::Uuid::new_v4().to_string(), chrono::Utc::now().timestamp_millis());
    let operation = json!({"operationType": "create", "record": {
        "recordName": id, "recordType": "Note", "createShortGUID": true, "parent": {"recordName": folder},
        "fields": {
            "CreationDate": {"value": now}, "ModificationDate": {"value": now},
            "TitleEncrypted": {"value": B64.encode(title)}, "SnippetEncrypted": {"value": B64.encode(snippet)},
            "TextDataEncrypted": {"value": B64.encode(document)},
            "Folder": {"value": reference(folder)}, "Folders": {"value": [reference(folder)]},
            "FirstAttachmentThumbnail": {}, "FirstAttachmentUTIEncrypted": {}, "TextDataAsset": {},
        },
    }});
    if let Err(error) = modify(web, operation).await {
        // Si se cortó la conexión, la nota pudo quedar creada: se comprueba para no duplicarla.
        if one(web, &id).await.is_err() {
            return Err(error.context("no pude confirmar que la nota se creara; búscala antes de repetir"));
        }
    }
    Ok(json!({"created": id, "title": title, "folder": folders.path(folder)}))
}

pub struct Move {
    record: Value,
    target: String,
    from: String,
    to: String,
}

impl Move {
    /// `target` vacío es la papelera.
    pub async fn prepare(web: &Web, id: &str, target: Option<&str>) -> Result<Self> {
        let record = note(one(web, id).await?)?;
        let folders = Folders::load(web).await?;
        let source = folder_of(&record).context("iCloud no informó la carpeta de la nota")?;
        if record["recordType"] == json!(LOCKED) {
            bail!("la nota está bloqueada con contraseña; muévela desde tu iPhone o Mac");
        }
        if is_shared(&record) || folders.chain(source).into_iter().any(is_shared) {
            bail!("la nota está compartida; muévela desde tu iPhone o Mac");
        }
        if let Some(target) = target {
            folders.target(target)?;
        }
        let target = target.unwrap_or(TRASH);
        if source == target {
            bail!("la nota ya está en {}", folders.path(target));
        }
        Ok(Self { from: folders.path(source), to: folders.path(target), target: target.into(), record })
    }

    pub fn summary(&self) -> String {
        let text = |name| plain(&self.record, name).unwrap_or_default();
        format!("Nota: {}\nCarpeta: {}\nComienza: {}", text("TitleEncrypted"), self.from, text("SnippetEncrypted"))
    }

    /// Cambia solo la carpeta; el contenido de la nota no se envía ni se toca.
    pub async fn run(self, web: &Web) -> Result<Value> {
        let mut record = json!({
            "recordName": self.record["recordName"], "recordType": "Note", "recordChangeTag": self.record["recordChangeTag"],
            "parent": {"recordName": self.target},
            "fields": {
                "Folder": {"value": reference(&self.target)}, "Folders": {"value": [reference(&self.target)]},
                "FoldersModificationDate": {"value": chrono::Utc::now().timestamp_millis()},
            },
        });
        if !self.record["shortGUID"].is_null() {
            record["shortGUID"] = self.record["shortGUID"].clone();
        }
        modify(web, json!({"operationType": "update", "record": record})).await?;
        let now = one(web, self.record["recordName"].as_str().unwrap_or_default()).await?;
        if folder_of(&now) != Some(&self.target) {
            bail!("iCloud no movió la nota");
        }
        if field(&now, "TextDataEncrypted") != field(&self.record, "TextDataEncrypted") {
            bail!("la nota se movió, pero su texto cambió al mismo tiempo; revísala");
        }
        Ok(json!({"title": plain(&self.record, "TitleEncrypted"), "from": self.from, "to": self.to}))
    }
}
