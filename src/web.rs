//! Sesión web de icloud.com: inicio de sesión SRP, 2FA, renovación y guardado cifrado.
//!
//! Protocolo portado de pyicloud (https://github.com/timlaing/pyicloud, licencia MIT). Apple no lo
//! documenta y puede cambiarlo sin aviso.
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use num_bigint::BigUint;
use reqwest::{Client, Method, RequestBuilder, StatusCode, Url, header::{HeaderMap, HeaderValue}};
use ring::{digest, pbkdf2, rand::{SecureRandom, SystemRandom}};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::{Arc, Mutex}, time::{Duration, Instant}};

const N_2048: &str = "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB694B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73";
const WIDGET: &str = "d39ba9916b7251055b22c7f910e2ea796ee65e98b2ddecea8f5dde8d9d1a815d";
const AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3.1 Safari/605.1.15";
/// Cabeceras de respuesta que hay que devolver en las peticiones siguientes.
const TRACKED: [&str; 6] = [
    "scnt", "X-Apple-ID-Session-Id", "X-Apple-Auth-Attributes", "X-Apple-Session-Token",
    "X-Apple-TwoSV-Trust-Token", "X-Apple-ID-Account-Country",
];
/// Nombres con los que Apple concede el acceso a cada app.
pub const DRIVE: &str = "iclouddrive";
pub const NOTES: &str = "notes3";
const PCS_TTL: Duration = Duration::from_secs(6 * 3600);
pub const LOGIN_NEEDED: &str = "la sesión de iCloud Drive y Notas no existe o caducó; ejecuta `icloud-mcp login-drive` en tu terminal";

#[derive(Clone)]
pub struct WebEndpoints {
    pub auth: String,
    pub setup: String,
    /// Origen extra de confianza; solo lo usan las pruebas, con un servidor en 127.0.0.1.
    pub test_origin: Option<String>,
}

impl WebEndpoints {
    pub fn icloud() -> Self {
        Self {
            auth: "https://idmsa.apple.com/appleauth/auth".into(),
            setup: "https://setup.icloud.com/setup/ws/1".into(),
            test_origin: None,
        }
    }
}

/// Lo que se guarda, cifrado, entre usos. Nunca incluye la contraseña de Apple.
#[derive(Serialize, Deserialize, Default)]
struct Saved {
    client_id: String,
    tokens: BTreeMap<String, String>,
    cookies: String,
}

struct Jar(Mutex<cookie_store::CookieStore>);

impl reqwest::cookie::CookieStore for Jar {
    fn set_cookies(&self, headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut store = self.0.lock().unwrap();
        for header in headers.filter_map(|h| h.to_str().ok()) {
            let _ = store.parse(header, url);
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let store = self.0.lock().unwrap();
        let line = store.get_request_values(url).map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("; ");
        if line.is_empty() { None } else { HeaderValue::from_str(&line).ok() }
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Reply {
    fn code_is_valid(&self) -> bool {
        // Apple acepta el código y aun así responde 409, o 412 si la cuenta tiene avisos pendientes.
        self.status.is_success()
            || (self.status == StatusCode::CONFLICT && self.body["securityCode"]["valid"] == json!(true))
            || (self.status == StatusCode::PRECONDITION_FAILED && self.headers.contains_key("X-Apple-Repair-Session-Token"))
    }

    fn error(&self, doing: &str) -> anyhow::Error {
        let first = &self.body["serviceErrors"][0];
        if first["code"].to_string().contains("-20209") {
            return anyhow!("Apple bloqueó la cuenta por seguridad; desbloquéala en https://iforgot.apple.com");
        }
        let reason = first["message"].as_str().or_else(|| self.body["errorMessage"].as_str()).or_else(|| self.body["reason"].as_str());
        anyhow!("Apple respondió {} al {doing}{}", self.status, reason.map(|r| format!(": {r}")).unwrap_or_default())
    }
}

#[derive(Clone, Debug)]
pub struct Phone {
    id: Value,
    non_fteu: Option<bool>,
    push_mode: Option<String>,
    pub label: String,
}

impl Phone {
    fn parse(value: &Value) -> Option<Self> {
        let id = value.get("id").filter(|i| i.is_number() || i.is_string())?.clone();
        Some(Self {
            id,
            non_fteu: value["nonFTEU"].as_bool(),
            push_mode: value["pushMode"].as_str().map(Into::into),
            label: value["numberWithDialCode"].as_str().or(value["obfuscatedNumber"].as_str()).unwrap_or("tu teléfono").into(),
        })
    }

    fn payload(&self) -> Value {
        let mut payload = json!({"id": self.id});
        if let Some(flag) = self.non_fteu {
            payload["nonFTEU"] = json!(flag);
        }
        payload
    }
}

struct Active {
    dsid: String,
    services: Value,
    /// Permisos concedidos, por app, y cuándo.
    pcs: BTreeMap<&'static str, Instant>,
}

pub struct Web {
    http: Client,
    jar: Arc<Jar>,
    endpoints: WebEndpoints,
    apple_id: String,
    client_id: String,
    tokens: Mutex<BTreeMap<String, String>>,
    active: tokio::sync::Mutex<Option<Active>>,
    /// Cuenta y último contenido guardado; `None` en las pruebas.
    vault: Option<(String, Mutex<String>)>,
}

impl Web {
    /// `saved` es la sesión guardada, si existe.
    pub fn new(apple_id: &str, endpoints: WebEndpoints, saved: Option<String>, persist: bool) -> Result<Self> {
        let state: Saved = saved.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
        #[allow(deprecated)]
        let cookies = cookie_store::serde::json::load_all(state.cookies.as_bytes()).unwrap_or_default();
        let jar = Arc::new(Jar(Mutex::new(cookies)));
        let allowed = endpoints.clone();
        let mut headers = HeaderMap::new();
        headers.insert("Origin", HeaderValue::from_static("https://www.icloud.com"));
        headers.insert("Referer", HeaderValue::from_static("https://www.icloud.com/"));
        let http = Client::builder()
            .cookie_provider(Arc::clone(&jar))
            .user_agent(AGENT)
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() < 5 && trusted(&allowed, attempt.url()) { attempt.follow() } else { attempt.stop() }
            }))
            .build()?;
        let client_id = if state.client_id.is_empty() { uuid::Uuid::new_v4().to_string() } else { state.client_id };
        Ok(Self {
            http,
            jar,
            endpoints,
            apple_id: apple_id.trim().to_lowercase(),
            client_id,
            tokens: Mutex::new(state.tokens),
            active: Default::default(),
            vault: persist.then(|| (apple_id.to_string(), Mutex::new(saved.unwrap_or_default()))),
        })
    }

    pub fn snapshot(&self) -> Result<String> {
        let mut cookies = Vec::new();
        #[allow(deprecated)]
        cookie_store::serde::json::save_incl_expired_and_nonpersistent(&self.jar.0.lock().unwrap(), &mut cookies)
            .map_err(|e| anyhow!("no pude guardar la sesión: {e}"))?;
        let tokens = self.tokens.lock().unwrap().clone();
        Ok(serde_json::to_string(&Saved { client_id: self.client_id.clone(), tokens, cookies: String::from_utf8(cookies)? })?)
    }

    /// Guarda la sesión cifrada, solo si cambió.
    pub async fn save(&self) -> Result<()> {
        let Some((user, last)) = &self.vault else { return Ok(()) };
        let snapshot = self.snapshot()?;
        if *last.lock().unwrap() != snapshot {
            let (user, copy) = (user.clone(), snapshot.clone());
            tokio::task::spawn_blocking(move || crate::config::save_web_session(&user, &copy)).await??;
            *last.lock().unwrap() = snapshot;
        }
        Ok(())
    }

    /// Un fallo al guardar no debe presentar como fallida una operación que iCloud ya hizo.
    async fn save_quietly(&self) {
        if let Err(error) = self.save().await {
            eprintln!("aviso: {error:#}");
        }
    }

    fn token(&self, name: &str) -> Option<String> {
        self.tokens.lock().unwrap().get(name).cloned()
    }

    async fn exchange(&self, request: RequestBuilder) -> Result<Reply> {
        let response = request.send().await.map_err(|e| anyhow!("no pude conectar con Apple: {}", e.without_url()))?;
        let (status, headers) = (response.status(), response.headers().clone());
        {
            let mut tokens = self.tokens.lock().unwrap();
            for name in TRACKED {
                if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()) {
                    tokens.insert(name.into(), value.into());
                }
            }
        }
        let body = response.bytes().await.map_err(|e| anyhow!("respuesta incompleta de Apple: {}", e.without_url()))?;
        Ok(Reply { status, headers, body: serde_json::from_slice(&body).unwrap_or(Value::Null) })
    }

    fn auth(&self, method: Method, path: &str) -> RequestBuilder {
        let info = json!({"U": AGENT, "L": "en-US", "Z": "GMT+00:00", "V": "1.1", "F": ""}).to_string();
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.endpoints.auth))
            .header("Accept", "application/json")
            .header("Referer", "https://idmsa.apple.com")
            .header("X-Apple-OAuth-Client-Id", WIDGET)
            .header("X-Apple-OAuth-Client-Type", "firstPartyAuth")
            .header("X-Apple-OAuth-Redirect-URI", "https://www.icloud.com")
            .header("X-Apple-OAuth-Require-Grant-Code", "true")
            .header("X-Apple-OAuth-Response-Mode", "web_message")
            .header("X-Apple-OAuth-Response-Type", "code")
            .header("X-Apple-OAuth-State", &self.client_id)
            .header("X-Apple-Frame-Id", &self.client_id)
            .header("X-Apple-Widget-Key", WIDGET)
            .header("X-Apple-FD-Client-Info", info);
        for name in ["scnt", "X-Apple-ID-Session-Id", "X-Apple-Auth-Attributes"] {
            if let Some(value) = self.token(name) {
                request = request.header(name, value);
            }
        }
        request
    }

    // ---- Inicio de sesión, por pasos ----

    /// Envía la prueba SRP de la contraseña. Devuelve los teléfonos de confianza si hace falta 2FA.
    pub async fn begin(&self, password: &str) -> Result<Option<Vec<Phone>>> {
        {
            // Los identificadores de un intento anterior no sirven; el de confianza sí.
            self.tokens.lock().unwrap().retain(|name, _| name == "X-Apple-TwoSV-Trust-Token");
        }
        let id = self.client_id.as_str();
        let page = self.auth(Method::GET, "/authorize/signin").query(&[
            ("frame_id", id), ("skVersion", "7"), ("iframeid", id), ("client_id", WIDGET), ("response_type", "code"),
            ("redirect_uri", "https://www.icloud.com"), ("response_mode", "web_message"), ("state", id), ("authVersion", "latest"),
        ]);
        let page = self.exchange(page).await?;
        if !page.status.is_success() {
            return Err(page.error("abrir el inicio de sesión"));
        }
        let mut proof = Srp::new()?;
        let mut reply = self.exchange(self.auth(Method::POST, "/signin/init").json(&proof.hello(&self.apple_id))).await?;
        if reply.status == StatusCode::BAD_REQUEST && reply.body["serviceErrors"][0]["code"].to_string().contains("-900007") {
            // Rechazo transitorio de Apple, previo a comprobar la contraseña.
            proof = Srp::new()?;
            reply = self.exchange(self.auth(Method::POST, "/signin/init").json(&proof.hello(&self.apple_id))).await?;
        }
        if !reply.status.is_success() {
            return Err(reply.error("iniciar sesión"));
        }
        let (m1, m2) = proof.answer(&self.apple_id, password, &reply.body)?;
        let trust: Vec<String> = self.token("X-Apple-TwoSV-Trust-Token").into_iter().collect();
        let complete = self.auth(Method::POST, "/signin/complete").query(&[("isRememberMeEnabled", "true")]).json(&json!({
            "accountName": self.apple_id, "c": reply.body["c"], "m1": B64.encode(m1), "m2": B64.encode(m2),
            "rememberMe": true, "trustTokens": trust,
        }));
        let reply = self.exchange(complete).await?;
        match reply.status {
            s if s.is_success() => return Ok(None),
            StatusCode::CONFLICT => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN if !reply.body.to_string().contains("-20209") => {
                let first = &reply.body["serviceErrors"][0];
                let code = first["code"].as_str().map(String::from).unwrap_or_else(|| first["code"].to_string());
                let message = first["message"].as_str().or(first["title"].as_str()).unwrap_or("sin detalle");
                bail!("Apple rechazó el correo o la contraseña ({}, código {code}: {message})", reply.status.as_u16())
            }
            StatusCode::PRECONDITION_FAILED => bail!("tu cuenta tiene un aviso pendiente; entra a https://account.apple.com, acéptalo y reintenta"),
            _ => return Err(reply.error("comprobar la contraseña")),
        }
        let options = self.exchange(self.auth(Method::GET, "")).await?.body;
        if options["fsaChallenge"].is_object() || options["keyNames"].as_array().is_some_and(|k| !k.is_empty()) {
            bail!("tu cuenta usa llaves de seguridad físicas, que este programa no admite");
        }
        let single = [&options["trustedPhoneNumber"], &options["phoneNumberVerification"]["trustedPhoneNumber"]];
        let lists = [&options["trustedPhoneNumbers"], &options["phoneNumberVerification"]["trustedPhoneNumbers"]];
        let mut phones: Vec<Phone> = Vec::new();
        for phone in lists.iter().filter_map(|l| l.as_array()).flatten().chain(single).filter_map(Phone::parse) {
            if !phones.iter().any(|p| p.id == phone.id) {
                phones.push(phone);
            }
        }
        Ok(Some(phones))
    }

    pub async fn send_sms(&self, phone: &Phone) -> Result<()> {
        let body = json!({"phoneNumber": phone.payload(), "mode": "sms"});
        let reply = self.exchange(self.auth(Method::PUT, "/verify/phone").json(&body)).await?;
        if reply.status.is_success() { Ok(()) } else { Err(reply.error("pedir el SMS")) }
    }

    /// Comprueba el código: del SMS a `phone`, o generado en un dispositivo si es `None`.
    pub async fn verify(&self, code: &str, phone: Option<&Phone>) -> Result<bool> {
        let (path, body) = match phone {
            Some(phone) => (
                "/verify/phone/securitycode",
                json!({"phoneNumber": phone.payload(), "securityCode": {"code": code}, "mode": phone.push_mode.as_deref().unwrap_or("sms")}),
            ),
            None => ("/verify/trusteddevice/securitycode", json!({"securityCode": {"code": code}})),
        };
        let reply = self.exchange(self.auth(Method::POST, path).json(&body)).await?;
        if !reply.code_is_valid() && (reply.status.is_server_error() || reply.status == StatusCode::TOO_MANY_REQUESTS) {
            return Err(reply.error("comprobar el código"));
        }
        Ok(reply.code_is_valid())
    }

    /// Marca este equipo como de confianza y abre la sesión de icloud.com.
    pub async fn finish(&self, trust: bool) -> Result<()> {
        if trust {
            let reply = self.exchange(self.auth(Method::GET, "/2sv/trust")).await?;
            if !reply.status.is_success() {
                return Err(reply.error("confiar en este equipo"));
            }
        }
        let active = self.token_login().await?.context("Apple no dio por confiable la sesión; vuelve a intentarlo")?;
        *self.active.lock().await = Some(active);
        self.save().await
    }

    // ---- Sesión ----

    fn activate(&self, data: &Value) -> Result<Option<Active>> {
        if data["termsUpdateNeeded"] == json!(true) {
            bail!("Apple actualizó sus términos; entra a https://www.icloud.com, revísalos y vuelve a intentarlo");
        }
        if data["hsaTrustedBrowser"] != json!(true) || data["hsaChallengeRequired"] == json!(true) {
            return Ok(None);
        }
        let dsid = match &data["dsInfo"]["dsid"] {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => return Ok(None),
        };
        Ok(Some(Active { dsid, services: data["webservices"].clone(), pcs: BTreeMap::new() }))
    }

    /// Renueva con el token de confianza guardado; no necesita la contraseña.
    async fn token_login(&self) -> Result<Option<Active>> {
        let Some(session) = self.token("X-Apple-Session-Token") else { return Ok(None) };
        let body = json!({
            "accountCountryCode": self.token("X-Apple-ID-Account-Country"), "dsWebAuthToken": session,
            "extended_login": true, "trustToken": self.token("X-Apple-TwoSV-Trust-Token").unwrap_or_default(),
        });
        let reply = self.exchange(self.http.post(format!("{}/accountLogin", self.endpoints.setup)).json(&body)).await?;
        match reply.status {
            s if s.is_success() => self.activate(&reply.body),
            s if s.is_server_error() && s != StatusCode::INTERNAL_SERVER_ERROR => Err(reply.error("renovar la sesión")),
            _ => Ok(None),
        }
    }

    async fn open(&self) -> Result<Active> {
        let has_cookie = self.jar.0.lock().unwrap().iter_unexpired().any(|c| c.name() == "X-APPLE-WEBAUTH-TOKEN");
        if has_cookie {
            let request = self.http.post(format!("{}/validate", self.endpoints.setup)).body("null");
            let reply = self.exchange(request).await?;
            if reply.status.is_success()
                && let Some(active) = self.activate(&reply.body)?
            {
                return Ok(active);
            }
        }
        self.token_login().await?.context(LOGIN_NEEDED)
    }

    fn params(&self, dsid: &str) -> Vec<(&'static str, String)> {
        vec![
            ("clientBuildNumber", "2534Project66".into()), ("clientMasteringNumber", "2534B22".into()),
            ("clientId", self.client_id.clone()), ("dsid", dsid.into()),
        ]
    }

    /// Prepara la sesión. Con `consent`, pide en tus dispositivos el permiso de la Protección avanzada.
    pub async fn connect(&self, app: &'static str, consent: bool) -> Result<()> {
        let mut guard = self.active.lock().await;
        if guard.is_none() {
            *guard = Some(self.open().await?);
        }
        let active = guard.as_mut().unwrap();
        if active.pcs.get(app).is_none_or(|at| at.elapsed() > PCS_TTL) {
            self.protected_access(&active.dsid, app, consent).await?;
            active.pcs.insert(app, Instant::now());
        }
        drop(guard);
        self.save_quietly().await;
        Ok(())
    }

    /// Con la Protección avanzada de datos, Drive y Notas exigen permiso desde un dispositivo de confianza.
    async fn protected_access(&self, dsid: &str, app: &str, consent: bool) -> Result<()> {
        let call = |path: &str, body: Option<Value>| {
            let request = self.http.post(format!("{}/{path}", self.endpoints.setup)).query(&self.params(dsid));
            self.exchange(if let Some(body) = body { request.json(&body) } else { request })
        };
        let mut state = call("requestWebAccessState", None).await?;
        if !state.status.is_success() {
            return Err(state.error("consultar el acceso web"));
        }
        if state.body["isICDRSDisabled"] != json!(true) {
            return Ok(());
        }
        let consented = |state: &Reply| state.body["isDeviceConsentedForPCS"] != json!(false);
        if !consented(&state) {
            if !consent {
                bail!("la Protección avanzada de datos exige aprobar el acceso; ejecuta `icloud-mcp login-drive`");
            }
            let sent = call("enableDeviceConsentForPCS", None).await?;
            if sent.body["isDeviceConsentNotificationSent"] != json!(true) {
                bail!("no pude pedir el permiso en tus dispositivos; revisa que el acceso web a iCloud esté activado en Ajustes");
            }
            eprintln!("Aprueba en tu iPhone, iPad o Mac el acceso a los datos de iCloud en la web…");
            for _ in 0..24 {
                tokio::time::sleep(Duration::from_secs(5)).await;
                state = call("requestWebAccessState", None).await?;
                if consented(&state) {
                    break;
                }
            }
            if !consented(&state) {
                bail!("no llegó la aprobación desde tus dispositivos");
            }
        }
        for attempt in 0..10 {
            let body = json!({"appName": app, "derivedFromUserAction": attempt == 0});
            let reply = call("requestPCS", Some(body)).await?;
            if reply.body["status"] == json!("success") {
                return Ok(());
            }
            if !reply.body["message"].as_str().is_some_and(|m| m.contains("upload cookies") || m.contains("not available yet")) {
                return Err(reply.error("abrir los datos protegidos"));
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        bail!("tus dispositivos no entregaron el acceso a tiempo; ten uno desbloqueado y reintenta")
    }

    /// Dirección de un servicio (`drivews`, `docws`, `ckdatabasews`), según la informó Apple.
    async fn service(&self, name: &str) -> Result<(String, String)> {
        self.connect(if name == "ckdatabasews" { NOTES } else { DRIVE }, false).await?;
        let guard = self.active.lock().await;
        let active = guard.as_ref().context(LOGIN_NEEDED)?;
        let url = active.services[name]["url"].as_str().with_context(|| format!("tu cuenta no tiene activo {name}"))?;
        self.check(url)?;
        Ok((url.to_string(), active.dsid.clone()))
    }

    fn check(&self, url: &str) -> Result<Url> {
        let url = Url::parse(url)?;
        if !trusted(&self.endpoints, &url) {
            bail!("Apple indicó un servidor inesperado: {}", url.host_str().unwrap_or("?"));
        }
        Ok(url)
    }

    /// Llama a un servicio de icloud.com. Si la sesión caducó, la renueva y reintenta una vez.
    pub async fn call(&self, method: Method, service: &str, path: &str, extra: &[(&str, String)], body: Option<&Value>, plain: bool) -> Result<Value> {
        for attempt in 0..2 {
            let (base, dsid) = self.service(service).await?;
            let mut request = self.http.request(method.clone(), format!("{base}{path}")).query(&self.params(&dsid)).query(extra);
            if let Some(body) = body {
                // Algunas rutas de Drive esperan este tipo, tal como lo envía icloud.com.
                request = request.header("Content-Type", if plain { "plain/text" } else { "application/json" }).body(body.to_string());
            }
            let reply = self.exchange(request).await?;
            if matches!(reply.status.as_u16(), 401 | 421 | 450) && attempt == 0 {
                *self.active.lock().await = self.token_login().await?;
                continue;
            }
            self.save_quietly().await;
            if !reply.status.is_success() {
                return Err(reply.error("usar iCloud"));
            }
            return Ok(reply.body);
        }
        bail!(LOGIN_NEEDED)
    }

    /// Token de subida, contenido en la cookie X-APPLE-WEBAUTH-VALIDATE (`v=1:t=TOKEN:...`).
    pub fn upload_token(&self) -> Result<String> {
        let jar = self.jar.0.lock().unwrap();
        jar.iter_unexpired()
            .filter(|c| c.name() == "X-APPLE-WEBAUTH-VALIDATE")
            .find_map(|c| c.value().trim_matches('"').split(':').find_map(|part| part.strip_prefix("t=").map(String::from)))
            .context(LOGIN_NEEDED)
    }

    pub async fn download(&self, url: &str) -> Result<reqwest::Response> {
        let response = self.http.get(self.check(url)?).send().await.map_err(|e| anyhow!("no pude descargar: {}", e.without_url()))?;
        if !response.status().is_success() {
            bail!("iCloud respondió {} al descargar", response.status());
        }
        Ok(response)
    }

    pub async fn upload(&self, url: &str, name: &str, content: Vec<u8>) -> Result<Value> {
        let safe: String = name.chars().map(|c| if c.is_control() || c == '"' || c == '\\' { '_' } else { c }).collect();
        let part = reqwest::multipart::Part::bytes(content).file_name(safe.clone());
        let form = reqwest::multipart::Form::new().percent_encode_noop().part(safe, part);
        let reply = self.exchange(self.http.post(self.check(url)?).multipart(form)).await?;
        if reply.status.is_success() { Ok(reply.body) } else { Err(reply.error("subir el archivo")) }
    }

    /// Cierra la sesión en Apple, si sigue viva.
    pub async fn logout(&self) -> Result<bool> {
        let dsid = self.open().await?.dsid;
        let request = self.http.post(format!("{}/logout", self.endpoints.setup)).query(&self.params(&dsid));
        let body = json!({"trustBrowser": false, "allBrowsers": false}).to_string();
        let reply = self.exchange(request.header("Content-Type", "text/plain;charset=UTF-8").body(body)).await?;
        Ok(reply.body["success"] == json!(true))
    }
}

/// La sesión y los archivos solo viajan por HTTPS a dominios de Apple.
fn trusted(endpoints: &WebEndpoints, url: &Url) -> bool {
    if endpoints.test_origin.as_deref().is_some_and(|o| url.origin().ascii_serialization() == o) {
        return true;
    }
    url.scheme() == "https"
        && url.host_str().is_some_and(|h| [".icloud.com", ".icloud-content.com", ".apple.com"].iter().any(|d| h.ends_with(d)))
}

// ---- SRP-6a (RFC 5054, 2048 bits, SHA-256) con las variantes de Apple ----

fn sha256(parts: &[&[u8]]) -> Vec<u8> {
    let mut context = digest::Context::new(&digest::SHA256);
    parts.iter().for_each(|p| context.update(p));
    context.finish().as_ref().to_vec()
}

fn pad(value: &BigUint) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    let mut out = vec![0; 256 - bytes.len()];
    out.extend(bytes);
    out
}

struct Srp {
    n: BigUint,
    g: BigUint,
    a: BigUint,
    public: BigUint,
}

impl Srp {
    fn new() -> Result<Self> {
        let n = BigUint::parse_bytes(N_2048.as_bytes(), 16).unwrap();
        let g = BigUint::from(2u8);
        let mut secret = [0u8; 32];
        SystemRandom::new().fill(&mut secret).map_err(|_| anyhow!("no hay aleatoriedad del sistema"))?;
        let a = BigUint::from_bytes_be(&secret);
        let public = g.modpow(&a, &n);
        Ok(Self { n, g, a, public })
    }

    fn hello(&self, account: &str) -> Value {
        json!({"a": B64.encode(self.public.to_bytes_be()), "accountName": account, "protocols": ["s2k", "s2k_fo"]})
    }

    fn answer(&self, account: &str, password: &str, challenge: &Value) -> Result<(Vec<u8>, Vec<u8>)> {
        let field = |name: &str| challenge[name].as_str().with_context(|| format!("Apple no envió {name}"));
        let salt = B64.decode(field("salt")?)?;
        let b = BigUint::from_bytes_be(&B64.decode(field("b")?)?);
        // Un número absurdo de iteraciones colgaría el programa.
        let iterations = challenge["iteration"].as_u64().filter(|i| (1..=10_000_000).contains(i)).context("iteraciones no válidas")?;
        let hashed = sha256(&[password.as_bytes()]);
        let secret = match field("protocol")? {
            "s2k" => hashed,
            "s2k_fo" => hashed.iter().map(|b| format!("{b:02x}")).collect::<String>().into_bytes(),
            other => bail!("Apple pidió un protocolo de contraseña desconocido: {other}"),
        };
        let mut key = [0u8; 32];
        let rounds = std::num::NonZeroU32::new(iterations as u32).unwrap();
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, rounds, &salt, &secret, &mut key);

        let (n, g) = (&self.n, &self.g);
        let zero = BigUint::from(0u8);
        let k = BigUint::from_bytes_be(&sha256(&[&pad(n), &pad(g)]));
        if &b >= n || b == zero {
            bail!("Apple envió un desafío no válido");
        }
        let u = BigUint::from_bytes_be(&sha256(&[&pad(&self.public), &pad(&b)]));
        if u == zero {
            bail!("Apple envió un desafío no válido");
        }
        let x = BigUint::from_bytes_be(&sha256(&[&salt, &sha256(&[b":", &key])]));
        let base = (&b + n - (&k * g.modpow(&x, n)) % n) % n;
        let session = sha256(&[&base.modpow(&(&self.a + &u * &x), n).to_bytes_be()]);
        let mixed: Vec<u8> = sha256(&[&pad(n)]).iter().zip(sha256(&[&pad(g)])).map(|(a, b)| a ^ b).collect();
        let public = self.public.to_bytes_be();
        let m1 = sha256(&[&mixed, &sha256(&[account.as_bytes()]), &salt, &public, &b.to_bytes_be(), &session]);
        let m2 = sha256(&[&public, &m1, &session]);
        Ok((m1, m2))
    }
}
