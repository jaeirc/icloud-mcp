//! iCloud Drive por rutas (`/Documentos/informe.pdf`). Cada operación vuelve a leer las carpetas
//! del camino, así usa siempre la versión vigente de cada elemento.
use crate::{mail::{create_file, local_file}, web::Web};
use anyhow::{Context, Result, bail};
use futures::StreamExt;
use reqwest::Method;
use serde_json::{Value, json};
use std::{collections::VecDeque, io::Write, path::Path};
use unicode_normalization::UnicodeNormalization;

const ROOT: &str = "FOLDER::com.apple.CloudDocs::root";
const TRASH: &str = "FOLDER::com.apple.CloudDocs::TRASH_ROOT";
const MAX_UPLOAD: u64 = 200 * 1024 * 1024;
const MAX_DOWNLOAD: u64 = 2 * 1024 * 1024 * 1024;
const MAX_TEXT: u64 = 5 * 1024 * 1024;

pub struct Node {
    data: Value,
    path: String,
    /// El elemento o alguna carpeta del camino se comparte con otras personas.
    pub shared: bool,
}

fn text<'a>(data: &'a Value, key: &str) -> Result<&'a str> {
    data[key].as_str().with_context(|| format!("iCloud no informó {key}"))
}

fn name(data: &Value) -> String {
    let base = data["name"].as_str().unwrap_or("(sin nombre)");
    match data["extension"].as_str() {
        Some(extension) => format!("{base}.{extension}"),
        None => base.to_string(),
    }
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

/// macOS puede guardar los acentos descompuestos; se comparan normalizados.
fn same(a: &str, b: &str) -> bool {
    a.nfc().eq(b.nfc())
}

fn is_shared(data: &Value) -> bool {
    data["shareID"].is_object() || data["drivewsid"].as_str().is_some_and(|id| id.contains("SHARED"))
}

fn describe(data: &Value, path: String) -> Value {
    json!({
        "path": path, "type": data["type"].as_str().unwrap_or("").to_lowercase(), "bytes": number(&data["size"]),
        "modified": data["dateModified"], "shared": is_shared(data),
    })
}

fn join(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

fn valid_name(name: &str) -> Result<&str> {
    if name.trim().is_empty() || name == "." || name == ".." || name.contains('/') || name.chars().any(char::is_control) || name.len() > 255 {
        bail!("nombre no válido: {name:?}");
    }
    Ok(name)
}

/// Apple responde 200 aunque un elemento falle; el resultado va en su `status`.
fn check_items(reply: &Value, list: &str) -> Result<()> {
    for item in reply[list].as_array().into_iter().flatten() {
        if let Some(status) = item["status"].as_str().filter(|s| *s != "OK") {
            bail!("iCloud no hizo el cambio ({status}); vuelve a listar la carpeta e inténtalo de nuevo");
        }
    }
    Ok(())
}

async fn open(web: &Web, data: &Value) -> Result<Value> {
    let mut query = json!([{"drivewsid": text(data, "drivewsid")?, "partialData": false}]);
    if data["shareID"].is_object() {
        query[0]["shareID"] = data["shareID"].clone();
    }
    let mut reply = web.call(Method::POST, "drivews", "/retrieveItemDetailsInFolders", &[], Some(&query), false).await?;
    let folder = reply[0].take();
    if !folder["items"].is_array() {
        bail!("iCloud no entregó el contenido de la carpeta");
    }
    Ok(folder)
}

impl Node {
    /// Sigue `path` desde la raíz. Las carpetas quedan abiertas, con su contenido en `items`.
    pub async fn find(web: &Web, path: &str) -> Result<Self> {
        let mut node = Self { data: open(web, &json!({"drivewsid": ROOT})).await?, path: "/".into(), shared: false };
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let child = node.child(part).with_context(|| format!("no existe {:?} en {}", part, node.path))?.clone();
            let path = join(&node.path, part);
            let shared = node.shared || is_shared(&child);
            let data = if child["type"] == json!("FILE") {
                child
            } else {
                let mut opened = open(web, &child).await?;
                // El detalle puede omitir lo que sí traía el listado.
                for (key, value) in child.as_object().into_iter().flatten() {
                    if opened[key].is_null() {
                        opened[key] = value.clone();
                    }
                }
                opened
            };
            node = Self { data, path, shared };
        }
        Ok(node)
    }

    fn child(&self, wanted: &str) -> Option<&Value> {
        self.data["items"].as_array()?.iter().find(|i| same(&name(i), wanted))
    }

    fn folder(self) -> Result<Self> {
        if self.is_file() { bail!("{} es un archivo, no una carpeta", self.path) } else { Ok(self) }
    }

    fn file(self) -> Result<Self> {
        if self.is_file() { Ok(self) } else { bail!("{} es una carpeta", self.path) }
    }

    fn is_file(&self) -> bool {
        self.data["type"] == json!("FILE")
    }

    /// Ni la raíz ni las carpetas de las apps se pueden mover, renombrar o borrar.
    fn editable(self) -> Result<Self> {
        if self.path == "/" || self.data["type"] == json!("APP_LIBRARY") { bail!("{} no se puede modificar", self.path) } else { Ok(self) }
    }

    fn free(&self, name: &str) -> Result<()> {
        match self.child(name) {
            Some(_) => bail!("ya existe {:?} en {}; no sobrescribo archivos", name, self.path),
            None => Ok(()),
        }
    }

    pub fn summary(&self) -> String {
        let kind = if self.is_file() { "Archivo" } else { "Carpeta, con todo su contenido" };
        let mut out = format!("{kind}: {}", self.path);
        if let Some(size) = number(&self.data["size"]) {
            out += &format!("\nTamaño: {size} bytes");
        }
        if let Some(items) = self.data["items"].as_array() {
            out += &format!("\nElementos dentro: {}", items.len());
        }
        if self.shared {
            out += "\nEstá compartido: también afecta a otras personas";
        }
        out
    }
}

pub async fn list(web: &Web, path: &str) -> Result<Value> {
    let folder = Node::find(web, path).await?.folder()?;
    let mut items: Vec<Value> =
        folder.data["items"].as_array().unwrap().iter().map(|i| describe(i, join(&folder.path, &name(i)))).collect();
    items.sort_by_key(|i| (i["type"] == json!("file"), i["path"].as_str().unwrap_or("").to_lowercase()));
    let total = items.len();
    items.truncate(500);
    Ok(json!({"folder": folder.path, "total": total, "items": items}))
}

/// Busca por nombre recorriendo carpetas a lo ancho, con un tope de carpetas abiertas.
pub async fn search(web: &Web, query: &str, path: &str) -> Result<Value> {
    let words: Vec<String> = query.nfc().collect::<String>().to_lowercase().split_whitespace().map(Into::into).collect();
    if words.is_empty() {
        bail!("indica qué buscar");
    }
    let start = Node::find(web, path).await?.folder()?;
    let mut pending = VecDeque::from([(start.path, start.data)]);
    let (mut found, mut opened) = (Vec::new(), 0);
    while let Some((path, folder)) = pending.pop_front() {
        if opened >= 150 || found.len() >= 100 {
            pending.push_front((path, folder));
            break;
        }
        let folder = if folder["items"].is_array() { folder } else { open(web, &folder).await? };
        opened += 1;
        for item in folder["items"].as_array().unwrap() {
            let name = name(item);
            let plain = name.nfc().collect::<String>().to_lowercase();
            let path = join(&path, &name);
            if words.iter().all(|w| plain.contains(w)) {
                found.push(describe(item, path.clone()));
            }
            if item["type"] != json!("FILE") {
                pending.push_back((path, item.clone()));
            }
        }
    }
    Ok(json!({"items": found, "folders_searched": opened, "complete": pending.is_empty()}))
}

/// Abre el contenido. Los paquetes (Pages, Numbers…) llegan como ZIP.
async fn content(web: &Web, node: &Node) -> Result<Option<(reqwest::Response, bool)>> {
    if number(&node.data["size"]) == Some(0) {
        return Ok(None); // iCloud responde error con archivos vacíos.
    }
    let mut path = format!("/ws/{}/download/by_id", text(&node.data, "zone")?);
    let id = text(&node.data, "drivewsid")?;
    if id.starts_with("FILE_IN_SHARED_FOLDER") && let Some(owner) = node.data["owner"]["ownerRecordName"].as_str() {
        path += &format!("/{}", owner.replace('/', "%2F"));
    }
    let extra = [("document_id", text(&node.data, "docwsid")?.to_string())];
    let reply = web.call(Method::GET, "docws", &path, &extra, None, false).await?;
    for (key, package) in [("data_token", false), ("package_token", true)] {
        if let Some(url) = reply[key]["url"].as_str() {
            return Ok(Some((web.download(url).await?, package)));
        }
    }
    bail!("iCloud no entregó el enlace de descarga")
}

async fn copy(response: reqwest::Response, limit: u64, out: &mut (impl Write + Send)) -> Result<u64> {
    let mut stream = response.bytes_stream();
    let mut total = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow::anyhow!("la descarga se interrumpió: {}", e.without_url()))?;
        total += chunk.len() as u64;
        if total > limit {
            bail!("el archivo supera el máximo de {limit} bytes");
        }
        out.write_all(&chunk)?;
    }
    Ok(total)
}

pub async fn read_text(web: &Web, path: &str, max_chars: usize) -> Result<Value> {
    let node = Node::find(web, path).await?.file()?;
    let mut data = Vec::new();
    if let Some((response, _)) = content(web, &node).await? {
        copy(response, MAX_TEXT, &mut data).await?;
    }
    let text = String::from_utf8(data).ok().filter(|t| !t.contains('\0')).context("no es un archivo de texto; usa drive_download")?;
    Ok(json!({"path": node.path, "text": text.chars().take(max_chars).collect::<String>(), "truncated": text.chars().count() > max_chars}))
}

pub async fn download(web: &Web, path: &str, directory: &Path) -> Result<Value> {
    let node = Node::find(web, path).await?.file()?;
    let source = content(web, &node).await?;
    let mut name = name(&node.data);
    if source.as_ref().is_some_and(|(_, package)| *package) {
        name += ".zip";
    }
    let (mut file, saved) = create_file(directory, &name)?;
    let bytes = match source {
        None => Ok(0),
        Some((response, _)) => copy(response, MAX_DOWNLOAD, &mut file).await,
    };
    match bytes {
        Ok(bytes) => Ok(json!({"saved": saved, "bytes": bytes})),
        Err(error) => {
            let _ = std::fs::remove_file(&saved); // Recién creado aquí y quedó a medias.
            Err(error)
        }
    }
}

pub struct Upload {
    folder: Node,
    name: String,
    content: Vec<u8>,
}

impl Upload {
    pub async fn prepare(web: &Web, local: &str, folder: &str) -> Result<Self> {
        let (name, path) = local_file(local, MAX_UPLOAD)?;
        let folder = Node::find(web, folder).await?.folder()?;
        folder.free(valid_name(&name)?)?;
        Ok(Self { content: tokio::fs::read(path).await?, folder, name })
    }

    pub fn shared(&self) -> Option<String> {
        self.folder.shared.then(|| format!("Subir {} ({} bytes) a una carpeta compartida: {}", self.name, self.content.len(), self.folder.path))
    }

    pub async fn run(self, web: &Web) -> Result<Value> {
        let zone = text(&self.folder.data, "zone").unwrap_or("com.apple.CloudDocs");
        let mime = mime_guess::from_path(&self.name).first_raw().unwrap_or("");
        let size = self.content.len() as u64;
        let register = json!({"filename": self.name, "type": "FILE", "content_type": mime, "size": size});
        let token = [("token", web.upload_token()?)];
        let slot = web.call(Method::POST, "docws", &format!("/ws/{zone}/upload/web"), &token, Some(&register), true).await?;
        let (document, url) = (text(&slot[0], "document_id")?, text(&slot[0], "url")?);
        let stored = web.upload(url, &self.name, self.content).await?;
        let info = &stored["singleFile"];
        if number(&info["size"]) != Some(size) {
            bail!("iCloud recibió el archivo incompleto; no se creó");
        }
        let now = chrono::Utc::now().timestamp_millis();
        let mut commit = json!({
            "data": {
                "signature": info["fileChecksum"], "wrapping_key": info["wrappingKey"],
                "reference_signature": info["referenceChecksum"], "size": info["size"],
            },
            "command": "add_file", "create_short_guid": true, "document_id": document,
            "path": {"starting_document_id": text(&self.folder.data, "docwsid")?, "path": self.name},
            "allow_conflict": true,
            "file_flags": {"is_writable": true, "is_executable": false, "is_hidden": false},
            "mtime": now, "btime": now,
        });
        if info["receipt"].as_str().is_some_and(|r| !r.is_empty()) {
            commit["data"]["receipt"] = info["receipt"].clone(); // Falta en archivos vacíos.
        }
        let reply = web.call(Method::POST, "docws", &format!("/ws/{zone}/update/documents"), &token, Some(&commit), true).await?;
        for status in [&reply["status"], &reply["results"][0]["status"]] {
            if status["status_code"].as_i64().is_some_and(|c| c != 0) {
                bail!("iCloud no creó el archivo: {}", status["error_message"].as_str().unwrap_or("sin detalle"));
            }
        }
        Ok(json!({"uploaded": join(&self.folder.path, &self.name), "bytes": size}))
    }
}

pub async fn create_folder(web: &Web, parent: &str, name: &str) -> Result<Value> {
    let parent = Node::find(web, parent).await?.folder()?;
    parent.free(valid_name(name)?)?;
    let client = format!("FOLDER::UNKNOWN_ZONE::TempId-{}", uuid::Uuid::new_v4());
    let body = json!({"destinationDrivewsId": text(&parent.data, "drivewsid")?, "folders": [{"clientId": client, "name": name}]});
    check_items(&web.call(Method::POST, "drivews", "/createFolders", &[], Some(&body), true).await?, "folders")?;
    Ok(json!({"created": join(&parent.path, name)}))
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("/", |(p, _)| if p.is_empty() { "/" } else { p })
}

pub async fn rename(web: &Web, path: &str, new: &str) -> Result<Value> {
    let node = Node::find(web, path).await?.editable()?;
    let folder = Node::find(web, parent(&node.path)).await?;
    folder.free(valid_name(new)?)?;
    let id = text(&node.data, "drivewsid")?;
    let body = json!({"items": [{"drivewsid": id, "etag": text(&node.data, "etag")?, "name": new}]});
    check_items(&web.call(Method::POST, "drivews", "/renameItems", &[], Some(&body), false).await?, "items")?;
    // Informa el nombre que quedó en iCloud, no el que se pidió.
    let folder = Node::find(web, &folder.path).await?;
    let now = folder.data["items"].as_array().unwrap().iter().find(|i| i["drivewsid"] == json!(id)).map(name);
    Ok(json!({"renamed": now.map(|n| join(&folder.path, &n)), "requested": new}))
}

pub struct Move {
    node: Node,
    target: Node,
}

impl Move {
    pub async fn prepare(web: &Web, path: &str, target: &str) -> Result<Self> {
        let node = Node::find(web, path).await?.editable()?;
        let target = Node::find(web, target).await?.folder()?;
        if target.path == node.path || target.path.starts_with(&format!("{}/", node.path)) {
            bail!("no puedo mover una carpeta dentro de sí misma");
        }
        target.free(&name(&node.data))?;
        Ok(Self { node, target })
    }

    pub fn shared(&self) -> Option<String> {
        (self.node.shared || self.target.shared)
            .then(|| format!("Mover entre carpetas compartidas\n{}\nDestino: {}", self.node.summary(), self.target.path))
    }

    pub async fn run(self, web: &Web) -> Result<Value> {
        let id = text(&self.node.data, "drivewsid")?;
        let body = json!({
            "destinationDrivewsId": text(&self.target.data, "drivewsid")?,
            "items": [{"drivewsid": id, "etag": text(&self.node.data, "etag")?, "clientId": id}],
        });
        check_items(&web.call(Method::POST, "drivews", "/moveItems", &[], Some(&body), false).await?, "items")?;
        Ok(json!({"moved": join(&self.target.path, &name(&self.node.data))}))
    }
}

pub async fn find_editable(web: &Web, path: &str) -> Result<Node> {
    Node::find(web, path).await?.editable()
}

pub async fn trash(web: &Web, node: &Node) -> Result<Value> {
    let id = text(&node.data, "drivewsid")?;
    let body = json!({"items": [{"drivewsid": id, "etag": text(&node.data, "etag")?, "clientId": id}]});
    check_items(&web.call(Method::POST, "drivews", "/moveItemsToTrash", &[], Some(&body), false).await?, "items")?;
    Ok(json!({"trashed": node.path}))
}

pub async fn trash_list(web: &Web) -> Result<Value> {
    let folder = open(web, &json!({"drivewsid": TRASH})).await?;
    let items = folder["items"].as_array().unwrap();
    let shown: Vec<Value> = items
        .iter()
        .take(200)
        .map(|i| json!({"trash_id": i["drivewsid"], "name": name(i), "type": i["type"].as_str().unwrap_or("").to_lowercase(), "bytes": number(&i["size"]), "original_path": i["restorePath"]}))
        .collect();
    Ok(json!({"total": items.len(), "items": shown}))
}

/// Busca en la papelera: así ningún id de un elemento vigente llega a la eliminación definitiva.
pub async fn trashed(web: &Web, id: &str) -> Result<Node> {
    let mut folder = open(web, &json!({"drivewsid": TRASH})).await?;
    let items = folder["items"].as_array_mut().unwrap();
    let index = items.iter().position(|i| i["drivewsid"] == json!(id)).context("ese elemento no está en la papelera")?;
    let data = items.swap_remove(index);
    Ok(Node { path: name(&data), shared: is_shared(&data), data })
}

pub async fn from_trash(web: &Web, node: &Node, restore: bool) -> Result<Value> {
    let route = if restore { "/putBackItemsFromTrash" } else { "/deleteItems" };
    let body = json!({"items": [{"drivewsid": text(&node.data, "drivewsid")?, "etag": text(&node.data, "etag")?}]});
    check_items(&web.call(Method::POST, "drivews", route, &[], Some(&body), false).await?, "items")?;
    Ok(json!({if restore { "restored" } else { "deleted_forever" }: node.path}))
}
