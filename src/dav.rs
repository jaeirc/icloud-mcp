//! Cliente mínimo de CalDAV y CardDAV.
use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, Method, StatusCode, Url, header};
use std::{sync::atomic::{AtomicUsize, Ordering}, time::Duration};
use tokio::sync::OnceCell;

pub struct Dav {
    http: Client,
    base: Url,
    /// Nombres de usuario posibles. Contactos rechaza la cuenta de Apple si es un correo de otro
    /// proveedor (Gmail…) y exige la dirección @icloud.com; Calendario acepta ambas.
    users: Vec<String>,
    /// Posición en `users` del que se está usando.
    user: AtomicUsize,
    password: String,
    home: OnceCell<Url>,
}

pub struct Resource {
    pub url: Url,
    pub etag: Option<String>,
    pub name: Option<String>,
    pub data: Option<String>,
    pub types: Vec<String>,
    pub components: Vec<String>,
}

/// Un recurso y sus propiedades que son enlaces: (nombre, href).
type Entry = (Resource, Vec<(String, String)>);

const NS: &str = r#"xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:A="urn:ietf:params:xml:ns:carddav""#;

impl Dav {
    pub fn new(base: &str, users: &[&str], password: &str) -> Result<Self> {
        let http = Client::builder()
            // Las redirecciones se siguen a mano para no mandar credenciales a otro dominio.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .user_agent("dav-client/0.1")
            .build()?;
        let users = users.iter().map(|u| u.to_string()).collect();
        Ok(Self { http, base: base.parse()?, users, user: AtomicUsize::new(0), password: password.into(), home: OnceCell::new() })
    }

    /// Las credenciales solo viajan por HTTPS a *.icloud.com o al servidor base configurado.
    fn trusted(&self, url: &Url) -> bool {
        let same = url.origin() == self.base.origin();
        let icloud = url.scheme() == "https"
            && url.port_or_known_default() == Some(443)
            && url.host_str().is_some_and(|h| h.ends_with(".icloud.com"));
        same || (icloud && self.base.scheme() == "https")
    }

    /// Valida un id recibido de una herramienta.
    pub fn url(&self, id: &str) -> Result<Url> {
        let url = Url::parse(id).context("id no válido; usa el que devolvió el listado")?;
        if !self.trusted(&url) || !url.username().is_empty() {
            bail!("ese id no pertenece a iCloud");
        }
        Ok(url)
    }

    async fn send(&self, method: &str, url: &Url, headers: &[(&'static str, &str)], body: String) -> Result<reqwest::Response> {
        let mut url = url.clone();
        for _ in 0..5 + self.users.len() {
            if !self.trusted(&url) {
                bail!("el servidor redirigió a un dominio no confiable: {:?}", url.host_str());
            }
            let user = self.user.load(Ordering::Relaxed);
            let mut request = self
                .http
                .request(Method::from_bytes(method.as_bytes())?, url.clone())
                .basic_auth(&self.users[user], Some(&self.password))
                .body(body.clone());
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let response = request.send().await.context("no pude conectar con iCloud")?;
            if response.status().is_redirection() {
                let target = response.headers().get(header::LOCATION).context("redirección sin destino")?;
                url = url.join(target.to_str()?)?;
                continue;
            }
            if response.status() == StatusCode::UNAUTHORIZED && user + 1 < self.users.len() {
                self.user.store(user + 1, Ordering::Relaxed);
                continue;
            }
            return match response.status() {
                s if s.is_success() => Ok(response),
                StatusCode::UNAUTHORIZED => Err(anyhow!(
                    "iCloud rechazó las credenciales; genera otra contraseña específica de app y ejecuta `icloud-mcp login`"
                )),
                StatusCode::PRECONDITION_FAILED => {
                    Err(anyhow!("el elemento cambió en iCloud mientras lo editaba; vuelve a leerlo e inténtalo de nuevo"))
                }
                StatusCode::NOT_FOUND => Err(anyhow!("ese elemento ya no existe en iCloud")),
                s => Err(anyhow!("iCloud respondió {s} a {method}")),
            };
        }
        bail!("demasiadas redirecciones")
    }

    async fn multistatus(&self, method: &str, url: &Url, depth: &str, body: String) -> Result<Vec<Entry>> {
        let headers = [("Depth", depth), ("Content-Type", "application/xml; charset=utf-8")];
        let response = self.send(method, url, &headers, body).await?;
        let base = response.url().clone();
        parse(&base, &response.text().await?)
    }

    /// Descubre la colección raíz (`calendar-home-set` o `addressbook-home-set`).
    pub async fn home(&self, set: &str) -> Result<&Url> {
        self.home
            .get_or_try_init(|| async {
                let principal = self.href(&self.base, "D:current-user-principal").await?;
                self.href(&principal, set).await
            })
            .await
    }

    async fn href(&self, url: &Url, property: &str) -> Result<Url> {
        let body = format!("<D:propfind {NS}><D:prop><{property}/></D:prop></D:propfind>");
        let local = property.split(':').next_back().unwrap();
        for (resource, hrefs) in self.multistatus("PROPFIND", url, "0", body).await? {
            if let Some((_, href)) = hrefs.iter().find(|(name, _)| name == local) {
                return Ok(resource.url.join(href)?);
            }
        }
        bail!("iCloud no informó {local}")
    }

    pub async fn children(&self, url: &Url) -> Result<Vec<Resource>> {
        let body = format!(
            "<D:propfind {NS}><D:prop><D:resourcetype/><D:displayname/><D:getetag/><C:supported-calendar-component-set/></D:prop></D:propfind>"
        );
        let all = self.multistatus("PROPFIND", url, "1", body).await?;
        Ok(all.into_iter().map(|(r, _)| r).filter(|r| r.url.path() != url.path()).collect())
    }

    pub async fn events_between(&self, calendar: &Url, start: &str, end: &str) -> Result<Vec<Resource>> {
        let body = format!(
            r#"<C:calendar-query {NS}><D:prop><D:getetag/><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="{start}" end="{end}"/></C:comp-filter></C:comp-filter></C:filter></C:calendar-query>"#
        );
        Ok(self.multistatus("REPORT", calendar, "1", body).await?.into_iter().map(|(r, _)| r).collect())
    }

    pub async fn cards(&self, book: &Url, urls: &[Url]) -> Result<Vec<Resource>> {
        let mut out = Vec::new();
        for chunk in urls.chunks(100) {
            // Url::path ya viene codificado; solo `&` necesita escape en XML.
            let hrefs: String =
                chunk.iter().map(|u| format!("<D:href>{}</D:href>", u.path().replace('&', "&amp;"))).collect();
            let body = format!(
                "<A:addressbook-multiget {NS}><D:prop><D:getetag/><A:address-data/></D:prop>{hrefs}</A:addressbook-multiget>"
            );
            out.extend(self.multistatus("REPORT", book, "1", body).await?.into_iter().map(|(r, _)| r));
        }
        Ok(out)
    }

    pub async fn get(&self, url: &Url) -> Result<(String, String)> {
        let response = self.send("GET", url, &[], String::new()).await?;
        let etag = response.headers().get(header::ETAG).context("iCloud no entregó la versión del elemento")?;
        let etag = etag.to_str()?.to_string();
        Ok((etag, response.text().await?))
    }

    /// `etag = None` crea y falla si ya existe; `Some` reemplaza solo esa versión.
    pub async fn put(&self, url: &Url, content_type: &str, body: String, etag: Option<&str>) -> Result<()> {
        let condition = etag.map_or(("If-None-Match", "*"), |tag| ("If-Match", tag));
        self.send("PUT", url, &[("Content-Type", content_type), condition], body).await?;
        Ok(())
    }

    pub async fn delete(&self, url: &Url, etag: &str) -> Result<()> {
        self.send("DELETE", url, &[("If-Match", etag)], String::new()).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn make_collection(&self, method: &str, path: &str, body: &str) -> Result<()> {
        self.send(method, &self.base.join(path)?, &[], body.into()).await?;
        Ok(())
    }
}

fn parse(base: &Url, xml: &str) -> Result<Vec<Entry>> {
    let document = roxmltree::Document::parse(xml).context("respuesta XML no válida de iCloud")?;
    let mut out = Vec::new();
    for response in document.descendants().filter(|n| n.has_tag_name(("DAV:", "response"))) {
        let Some(href) = response.children().find(|n| n.has_tag_name(("DAV:", "href"))).and_then(|n| n.text()) else {
            continue;
        };
        let mut resource =
            Resource { url: base.join(href.trim())?, etag: None, name: None, data: None, types: vec![], components: vec![] };
        let mut hrefs = Vec::new();
        for propstat in response.children().filter(|n| n.has_tag_name(("DAV:", "propstat"))) {
            let status = propstat.children().find(|n| n.has_tag_name(("DAV:", "status"))).and_then(|n| n.text());
            if !status.is_some_and(|s| s.contains(" 200")) {
                continue;
            }
            let Some(props) = propstat.children().find(|n| n.has_tag_name(("DAV:", "prop"))) else { continue };
            for property in props.children().filter(|n| n.is_element()) {
                let text = || property.descendants().filter(|n| n.is_text()).filter_map(|n| n.text()).collect::<String>();
                match property.tag_name().name() {
                    "getetag" => resource.etag = Some(text()),
                    "displayname" => resource.name = Some(text()).filter(|t| !t.is_empty()),
                    "calendar-data" | "address-data" => resource.data = Some(text()),
                    "resourcetype" => {
                        resource.types =
                            property.children().filter(|n| n.is_element()).map(|n| n.tag_name().name().into()).collect()
                    }
                    "supported-calendar-component-set" => {
                        resource.components =
                            property.children().filter_map(|n| n.attribute("name")).map(Into::into).collect()
                    }
                    name => {
                        if let Some(href) = property.children().find(|n| n.has_tag_name(("DAV:", "href"))) {
                            hrefs.push((name.to_string(), href.text().unwrap_or_default().trim().to_string()));
                        }
                    }
                }
            }
        }
        out.push((resource, hrefs));
    }
    Ok(out)
}
