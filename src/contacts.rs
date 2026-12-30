use crate::{dav::Dav, lines::*};
use anyhow::{Context, Result, anyhow, bail};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::Mutex;

const HOME: &str = "A:addressbook-home-set";
const TYPE: &str = "text/vcard; charset=utf-8";

/// vCards ya descargadas, por URL, con su versión.
pub type Cache = Mutex<HashMap<Url, (Option<String>, String)>>;

#[derive(Deserialize, schemars::JsonSchema, Default)]
pub struct ContactFields {
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    /// Empresa. Texto vacío la borra
    pub organization: Option<String>,
    /// Cargo. Texto vacío lo borra
    pub job_title: Option<String>,
    /// Texto vacío la borra
    pub note: Option<String>,
    #[serde(default)]
    pub add_phones: Vec<String>,
    #[serde(default)]
    pub add_emails: Vec<String>,
    /// Teléfonos o correos por quitar, escritos igual que en el contacto
    #[serde(default)]
    pub remove_values: Vec<String>,
}

fn is(line: &str, name: &str) -> bool {
    prop(line).is_some_and(|p| p.name == name)
}

fn get(lines: &[String], name: &str) -> Option<String> {
    lines.iter().filter_map(|l| prop(l)).find(|p| p.name == name).map(|p| p.value.to_string())
}

fn describe(lines: &[String]) -> Value {
    let all = |name: &str| -> Vec<String> {
        lines.iter().filter_map(|l| prop(l)).filter(|p| p.name == name).map(|p| unescape(p.value).trim_start_matches("tel:").to_string()).collect()
    };
    let joined = |name: &str| get(lines, name).map(|v| split_fields(&v).into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(", ")).filter(|v| !v.is_empty());
    let text = |name: &str| get(lines, name).map(|v| unescape(&v));
    json!({
        "name": text("FN"), "organization": joined("ORG"), "job_title": text("TITLE"), "phones": all("TEL"),
        "emails": all("EMAIL"), "address": joined("ADR"), "birthday": text("BDAY"), "note": text("NOTE"),
    })
}

async fn book(dav: &Dav) -> Result<Url> {
    let home = dav.home(HOME).await?.clone();
    let books = dav.children(&home).await?;
    books.into_iter().find(|r| r.types.iter().any(|t| t == "addressbook")).map(|r| r.url).context("no encontré tu libreta de contactos")
}

pub async fn search(dav: &Dav, cache: &Cache, query: &str, limit: usize) -> Result<Value> {
    let book = book(dav).await?;
    let current: HashMap<Url, Option<String>> =
        dav.children(&book).await?.into_iter().filter(|r| !r.url.path().ends_with('/')).map(|r| (r.url, r.etag)).collect();
    let mut cache = cache.lock().await;
    cache.retain(|url, (etag, _)| etag.is_some() && current.get(url) == Some(etag));
    let missing: Vec<Url> = current.keys().filter(|u| !cache.contains_key(u)).cloned().collect();
    for card in dav.cards(&book, &missing).await? {
        if let Some(data) = card.data {
            cache.insert(card.url, (card.etag, data));
        }
    }
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(Into::into).collect();
    let mut found = Vec::new();
    for (url, (_, data)) in cache.iter() {
        let lines = unfold(data);
        if get(&lines, "X-ADDRESSBOOKSERVER-KIND").is_some_and(|k| k.eq_ignore_ascii_case("group")) {
            continue;
        }
        let mut contact = describe(&lines);
        let text = contact.to_string().to_lowercase();
        if words.iter().all(|w| text.contains(w)) {
            contact["contact_id"] = json!(url.as_str());
            found.push(contact);
        }
    }
    found.sort_by_key(|c| c["name"].as_str().unwrap_or("").to_lowercase());
    let total = found.len();
    found.truncate(limit);
    Ok(json!({"total": total, "contacts": found}))
}

fn apply(lines: &mut Vec<String>, fields: &ContactFields) -> Result<()> {
    let clean = |t: &str| single_line(t).map(escape).map_err(|e| anyhow!(e));
    for value in &fields.remove_values {
        let position = lines
            .iter()
            .position(|l| prop(l).is_some_and(|p| (p.name == "TEL" || p.name == "EMAIL") && unescape(p.value) == *value))
            .with_context(|| format!("el contacto no tiene {value}"))?;
        // Las etiquetas personalizadas de Apple van en otra línea del mismo grupo (item1.X-ABLabel).
        let line = lines.remove(position);
        let head = line.split([':', ';']).next().unwrap_or("");
        if let Some((group, _)) = head.split_once('.') {
            let prefix = format!("{group}.");
            lines.retain(|l| !l.starts_with(&prefix));
        }
    }
    let mut put = |name: &str, line: Option<String>| {
        lines.retain(|l| !is(l, name));
        if let Some(line) = line {
            let end = lines.len() - 1;
            lines.insert(end, line);
        }
    };
    for (name, text) in [("ORG", &fields.organization), ("TITLE", &fields.job_title)] {
        if let Some(text) = text {
            let text = clean(text)?;
            put(name, (!text.is_empty()).then(|| format!("{name}:{text}{}", if name == "ORG" { ";" } else { "" })));
        }
    }
    if let Some(note) = &fields.note {
        put("NOTE", (!note.is_empty()).then(|| format!("NOTE:{}", escape(note))));
    }
    let end = lines.len() - 1;
    let phones = fields.add_phones.iter().map(|p| clean(p).map(|p| format!("TEL;type=CELL;type=VOICE:{p}")));
    let emails = fields.add_emails.iter().map(|e| clean(e).map(|e| format!("EMAIL;type=INTERNET:{e}")));
    let added = phones.chain(emails).collect::<Result<Vec<_>>>()?;
    lines.splice(end..end, added);

    if fields.first_name.is_some() || fields.last_name.is_some() || get(lines, "FN").is_none() {
        let mut name = get(lines, "N").map(|n| split_fields(&n)).unwrap_or_default();
        name.resize(5, String::new());
        for (slot, text) in [(0, &fields.last_name), (1, &fields.first_name)] {
            if let Some(text) = text {
                name[slot] = single_line(text).map_err(|e| anyhow!(e))?.to_string();
            }
        }
        // Prefijo, nombre, segundo nombre, apellido, sufijo.
        let full: Vec<&str> = [3, 1, 2, 0, 4].iter().map(|&i| name[i].as_str()).filter(|p| !p.is_empty()).collect();
        let mut full = full.join(" ");
        if full.is_empty() {
            full = get(lines, "ORG").map(|o| split_fields(&o)[0].clone()).unwrap_or_default();
        }
        if full.is_empty() {
            bail!("el contacto necesita nombre, apellido o empresa");
        }
        lines.retain(|l| !is(l, "N") && !is(l, "FN"));
        let n = name.iter().map(|p| escape(p)).collect::<Vec<_>>().join(";");
        lines.splice(2..2, [format!("N:{n}"), format!("FN:{}", escape(&full))]);
    }
    Ok(())
}

pub async fn create(dav: &Dav, fields: &ContactFields) -> Result<Value> {
    let uid = uuid::Uuid::new_v4().to_string().to_uppercase();
    let mut lines = vec!["BEGIN:VCARD".into(), "VERSION:3.0".into(), format!("UID:{uid}"), "END:VCARD".into()];
    apply(&mut lines, fields)?;
    let url = book(dav).await?.join(&format!("{uid}.vcf"))?;
    dav.put(&url, TYPE, fold(&lines), None).await?;
    Ok(json!({"created": true, "contact_id": url.as_str(), "contact": describe(&lines)}))
}

pub struct Contact {
    url: Url,
    etag: String,
    lines: Vec<String>,
}

impl Contact {
    pub async fn load(dav: &Dav, id: &str) -> Result<Self> {
        let url = dav.url(id)?;
        let (etag, data) = dav.get(&url).await?;
        let lines = unfold(&data);
        let framed = lines.first().is_some_and(|l| l.eq_ignore_ascii_case("BEGIN:VCARD"))
            && lines.get(1).is_some_and(|l| is(l, "VERSION"))
            && lines.last().is_some_and(|l| l.eq_ignore_ascii_case("END:VCARD"));
        if !framed {
            bail!("la tarjeta tiene un formato inesperado; no la modifico");
        }
        Ok(Self { url, etag, lines })
    }

    pub fn describe(&self) -> String {
        let c = describe(&self.lines);
        format!("Contacto: {}\nTeléfonos: {}\nCorreos: {}", c["name"], c["phones"], c["emails"])
    }

    pub async fn update(mut self, dav: &Dav, fields: &ContactFields) -> Result<Value> {
        apply(&mut self.lines, fields)?;
        dav.put(&self.url, TYPE, fold(&self.lines), Some(&self.etag)).await?;
        Ok(json!({"updated": true, "contact": describe(&self.lines)}))
    }

    pub async fn delete(self, dav: &Dav) -> Result<Value> {
        dav.delete(&self.url, &self.etag).await?;
        Ok(json!({"deleted": true}))
    }
}
