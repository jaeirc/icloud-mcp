//! Las pruebas de extremo a extremo hablan MCP con el servidor real contra Radicale, pymap,
//! aiosmtpd y un iCloud simulado (tests/fake_icloud.py), todos locales. Requieren un entorno Python con esos paquetes:
//!   ICLOUD_TEST_BIN=/ruta/venv/bin cargo test -- --include-ignored
use crate::{config::*, lines, mail, server::*, web::{Web, WebEndpoints}};
use rmcp::{
    ClientHandler, ErrorData, RoleClient, ServiceExt,
    model::*,
    service::{RequestContext, RunningService},
};
use serde_json::{Value, json};
use std::{path::PathBuf, process::{Child, Command, Stdio}, sync::{Arc, Mutex}, time::Duration};

#[test]
fn folders_roundtrip_utf7() {
    assert_eq!(mail::encode_folder("Años & más"), "A&APE-os &- m&AOE-s");
    for name in ["INBOX", "Años & más", "日本語", "a&b", "🎉x"] {
        assert_eq!(mail::decode_folder(&mail::encode_folder(name)), name);
    }
}

#[test]
fn folding_and_escaping_roundtrip() {
    let text = "Línea uno; con, comas \\ y ñandúes 🎉\nlínea dos ".repeat(6);
    let line = format!("item1.NOTE;X=\"a:b\":{}", lines::escape(&text));
    let folded = lines::fold(std::slice::from_ref(&line));
    assert!(folded.split("\r\n").all(|l| l.len() <= 75));
    let back = lines::unfold(&folded);
    let prop = lines::prop(&back[0]).unwrap();
    assert_eq!((prop.name.as_str(), lines::unescape(prop.value)), ("NOTE", text));
}

#[test]
fn attachments_stay_in_directory() {
    let dir = std::env::temp_dir().join(format!("icloud-mcp-{}", uuid::Uuid::new_v4()));
    let first = mail::write_new(&dir, "../../.bashrc", b"x").unwrap();
    let second = mail::write_new(&dir, "../../.bashrc", b"y").unwrap();
    assert_eq!((first.parent(), second.parent()), (Some(dir.as_path()), Some(dir.as_path())));
    assert_ne!(first, second);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn credentials_only_go_to_icloud() {
    crate::install_tls();
    let dav = crate::dav::Dav::new("https://caldav.icloud.com/", &["u"], "p").unwrap();
    assert!(dav.url("https://p42-caldav.icloud.com:443/1/calendars/x.ics").is_ok());
    for bad in ["https://evil.com/x", "http://p42-caldav.icloud.com/x", "https://icloud.com.evil.com/", "https://eviliclou.com/",
        "https://u:p@caldav.icloud.com/x", "https://caldav.icloud.com:8443/x", "https://evilicloud.com/", "/x"] {
        assert!(dav.url(bad).is_err(), "{bad}");
    }
}

#[test]
fn session_encryption() {
    let key = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
    let sealed = seal(key, "yo", "galleta ñ").unwrap();
    assert!(!sealed.windows(7).any(|w| w == b"galleta"));
    assert_eq!(unseal(key, "yo", &sealed).as_deref(), Some("galleta ñ"));
    assert_eq!(unseal(key, "otra", &sealed), None);
    assert_eq!(unseal(&key.replace('M', "N"), "yo", &sealed), None);
    assert_eq!(unseal(key, "yo", &sealed[..5]), None);
}

#[test]
fn app_password_shape() {
    for good in ["abcd-efgh-ijkl-mnop", " ABCD efgh-ijklmnop\n"] {
        assert_eq!(crate::app_password(good).as_deref(), Some("abcd-efgh-ijkl-mnop"));
    }
    for bad in ["", "MiClave123!", "abcd-efgh-ijkl-mno1", "abcd-efgh-ijkl-mnopq", "ñbcd-efgh-ijkl-mnop"] {
        assert_eq!(crate::app_password(bad), None, "{bad}");
    }
}

// ---- Extremo a extremo ----

struct Fake(Child);
impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Lab {
    client: RunningService<RoleClient, User>,
    asked: Arc<Mutex<Vec<String>>>,
    answer: Arc<Mutex<bool>>,
    dir: PathBuf,
    _fakes: Vec<Fake>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Clone)]
struct User {
    asked: Arc<Mutex<Vec<String>>>,
    answer: Arc<Mutex<bool>>,
}

impl ClientHandler for User {
    fn get_info(&self) -> ClientConfig {
        let mut capabilities = ClientCapabilities::default();
        capabilities.elicitation = serde_json::from_value(json!({"form": {}})).unwrap();
        ClientConfig::new(capabilities, Implementation::new("prueba", "1")).with_protocol_version(ProtocolVersion::V_2025_11_25)
    }

    async fn create_elicitation(&self, request: ElicitRequestParams, _: RequestContext<RoleClient>) -> Result<ElicitResult, ErrorData> {
        self.asked.lock().unwrap().push(serde_json::to_value(&request).unwrap()["message"].as_str().unwrap().into());
        Ok(ElicitResult::new(ElicitationAction::Accept).with_content(json!({"autorizo": *self.answer.lock().unwrap()})))
    }
}

fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

async fn lab() -> Lab {
    crate::install_tls();
    let bin = PathBuf::from(std::env::var("ICLOUD_TEST_BIN").expect("falta ICLOUD_TEST_BIN"));
    let dir = std::env::temp_dir().join(format!("icloud-mcp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (dav, imap, smtp) = (port(), port(), port());
    let start = |program: &str, args: &[String]| {
        let log = std::fs::File::create(dir.join(format!("{program}.log"))).unwrap();
        let child = Command::new(bin.join(program)).args(args).env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
        Fake(child)
    };
    let s = |list: &[&str]| list.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // Como iCloud Contactos: solo acepta la dirección @icloud.com, no la cuenta de Apple.
    let users = dir.join("usuarios");
    std::fs::write(&users, "yo@icloud.com:secreta\n").unwrap();
    let fakes = vec![
        start("radicale", &s(&["--config", "", "--auth-type", "htpasswd", "--auth-htpasswd-filename",
            users.to_str().unwrap(), "--auth-htpasswd-encryption", "plain", "--auth-delay", "0", "--hosts", &format!("127.0.0.1:{dav}"),
            "--storage-filesystem-folder", dir.join("dav").to_str().unwrap()])),
        start("pymap", &s(&["--no-tls", "--host", "127.0.0.1", "--port", &imap.to_string(), "dict", "--demo-data",
            "--demo-user", "yo@icloud.com", "--demo-password", "secreta"])),
        start("python", &s(&["-m", "aiosmtpd", "-n", "-l", &format!("127.0.0.1:{smtp}")])),
    ];
    for port in [dav, imap, smtp] {
        let mut ready = false;
        for _ in 0..100 {
            ready = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok();
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(ready, "un servidor de prueba no arrancó");
    }
    let base = format!("http://127.0.0.1:{dav}/");
    let setup = crate::dav::Dav::new(&base, &["yo@icloud.com"], "secreta").unwrap();
    setup.make_collection("MKCALENDAR", "yo@icloud.com/casa/", r#"<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:set><D:prop><D:displayname>Casa</D:displayname></D:prop></D:set></C:mkcalendar>"#).await.unwrap();
    setup.make_collection("MKCOL", "yo@icloud.com/card/", r#"<D:mkcol xmlns:D="DAV:" xmlns:A="urn:ietf:params:xml:ns:carddav"><D:set><D:prop><D:resourcetype><D:collection/><A:addressbook/></D:resourcetype></D:prop></D:set></D:mkcol>"#).await.unwrap();

    let account = Account {
        config: Config { apple_id: "yo@gmail.com".into(), mail_address: "yo@icloud.com".into() },
        password: "secreta".into(),
        endpoints: Endpoints { imap: ("127.0.0.1".into(), imap), smtp: ("127.0.0.1".into(), smtp), caldav: base.clone(), carddav: base, plaintext: true },
    };
    mail::test_create_folders(&account, &["Drafts", "Años", "Deleted Messages"]).await.unwrap();
    connect(Server::new(Some(State::new(account).unwrap()), None), dir, fakes).await
}

async fn connect(server: Server, dir: PathBuf, fakes: Vec<Fake>) -> Lab {
    let (a, b) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move { server.serve(a).await.unwrap().waiting().await });
    let (asked, answer) = (Arc::default(), Arc::new(Mutex::new(false)));
    let client = User { asked: Arc::clone(&asked), answer: Arc::clone(&answer) }.serve(b).await.unwrap();
    Lab { client, asked, answer, dir, _fakes: fakes }
}

impl Lab {
    async fn call(&self, tool: &'static str, arguments: Value) -> Result<Value, String> {
        let params = CallToolRequestParams::new(tool).with_arguments(arguments.as_object().unwrap().clone());
        let result = serde_json::to_value(self.client.call_tool(params).await.unwrap()).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        if result["isError"] == json!(true) { Err(text) } else { Ok(serde_json::from_str(&text).unwrap()) }
    }

    fn authorize(&self, yes: bool) {
        *self.answer.lock().unwrap() = yes;
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN"]
async fn mail_end_to_end() {
    let lab = lab().await;
    let folders = lab.call("mail_folders", json!({})).await.unwrap();
    assert!(folders.as_array().unwrap().contains(&json!("Años")), "{folders}");

    // Borrador en texto con ñ y copia oculta; no sale por SMTP.
    lab.call("mail_draft", json!({"to": [], "bcc": ["oculto@example.com"], "subject": "Año nuevo", "body": "¡Qué tal!"})).await.unwrap();
    let found = lab.call("mail_search", json!({"folder": "Drafts", "query": "Qué", "field": "body"})).await;
    let list = lab.call("mail_search", json!({"folder": "Drafts"})).await.unwrap();
    assert_eq!(list["messages"][0]["subject"], "Año nuevo", "{list} / {found:?}");
    found.unwrap();
    let smtp = lab.dir.join("python.log");
    assert!(!std::fs::read_to_string(&smtp).unwrap().contains("Subject"));

    // Rechazar no envía; aceptar envía, guarda copia y no revela la copia oculta.
    let file = lab.dir.join("informe.txt");
    std::fs::write(&file, "contenido adjunto").unwrap();
    let message = json!({"to": ["ana@example.com"], "bcc": ["oculto@example.com"], "subject": "Informe", "body": "Hola", "attachments": [file]});
    let refused = lab.call("mail_send", message.clone()).await.unwrap_err();
    assert!(refused.contains("no autorizó"), "{refused}");
    assert!(!std::fs::read_to_string(&smtp).unwrap().contains("Informe"));
    let asked = lab.asked().join("");
    assert!(["ana@example.com", "oculto@example.com", "informe.txt", "Hola"].iter().all(|t| asked.contains(t)), "{asked}");
    lab.authorize(true);
    let sent = lab.call("mail_send", message).await.unwrap();
    assert_eq!((&sent["sent"], &sent["copy_in_sent"]), (&json!(true), &json!(true)), "{sent}");
    let wire = std::fs::read_to_string(&smtp).unwrap();
    assert!(wire.contains("Subject: Informe") && !wire.to_lowercase().contains("\nbcc:"), "{wire}");

    // Leer, adjuntos y respuesta en hilo.
    let sent = lab.call("mail_search", json!({"folder": "Sent", "query": "Informe", "field": "subject"})).await.unwrap();
    let uid = sent["messages"][0]["uid"].clone();
    let mail = lab.call("mail_read", json!({"folder": "Sent", "uid": uid})).await.unwrap();
    assert_eq!((mail["body"].as_str().unwrap().trim(), &mail["attachments"][0]["name"]), ("Hola", &json!("informe.txt")), "{mail}");
    lab.call("mail_draft", json!({"reply_to_uid": uid, "reply_to_folder": "Sent", "body": "ok"})).await.unwrap();
    let drafts = lab.call("mail_search", json!({"folder": "Drafts", "query": "Re: Informe", "field": "subject"})).await.unwrap();
    assert_eq!(drafts["total"], 1, "{drafts}");

    // Archivos ocultos: nunca se adjuntan.
    std::fs::write(lab.dir.join(".secreto"), "x").unwrap();
    let hidden = json!({"to": ["ana@example.com"], "subject": "x", "body": "x", "attachments": [lab.dir.join(".secreto")]});
    assert!(lab.call("mail_send", hidden).await.unwrap_err().contains("ocultos"));

    // Marcar, mover y borrar: primero a la papelera, luego definitivo.
    lab.call("mail_mark", json!({"folder": "Sent", "uids": [uid], "read": false, "flagged": true})).await.unwrap();
    let marked = lab.call("mail_search", json!({"folder": "Sent", "query": "Informe", "unread_only": true})).await.unwrap();
    assert_eq!(marked["messages"][0]["flagged"], true, "{marked}");
    lab.call("mail_move", json!({"folder": "Sent", "uids": [uid], "target_folder": "Años"})).await.unwrap();
    let moved = lab.call("mail_search", json!({"folder": "Años"})).await.unwrap();
    let uid = moved["messages"][0]["uid"].clone();
    lab.authorize(false);
    lab.call("mail_delete", json!({"folder": "Años", "uids": [uid]})).await.unwrap_err();
    assert_eq!(lab.call("mail_search", json!({"folder": "Años"})).await.unwrap()["total"], 1);
    lab.authorize(true);
    lab.asked();
    lab.call("mail_delete", json!({"folder": "Años", "uids": [uid]})).await.unwrap();
    let trash = lab.call("mail_search", json!({"folder": "Deleted Messages", "query": "Informe", "field": "subject"})).await.unwrap();
    let before = lab.call("mail_search", json!({"folder": "Deleted Messages"})).await.unwrap()["total"].as_u64().unwrap();
    lab.call("mail_delete", json!({"folder": "Deleted Messages", "uids": [trash["messages"][0]["uid"]]})).await.unwrap();
    let after = lab.call("mail_search", json!({"folder": "Deleted Messages"})).await.unwrap()["total"].as_u64().unwrap();
    assert_eq!(after, before - 1);
    let asked = lab.asked();
    assert!(asked[0].contains("a la papelera") && asked[1].contains("DEFINITIVAMENTE"), "{asked:?}");
}

#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN"]
async fn calendar_end_to_end() {
    let lab = lab().await;
    let calendars = lab.call("calendar_list", json!({})).await.unwrap();
    assert_eq!(calendars[0]["name"], "Casa", "{calendars}");
    let id = &calendars[0]["calendar_id"];

    // Semanal a las 10:00 en Santiago: la hora local se mantiene pese al cambio de horario de abril.
    let created = lab.call("calendar_create", json!({"calendar_id": id, "title": "Reunión; equipo, A", "start": "2027-03-29T10:00",
        "end": "2027-03-29T11:00", "timezone": "America/Santiago", "rrule": "FREQ=WEEKLY;COUNT=3", "location": "Sala 1"})).await.unwrap();
    let range = json!({"from": "2027-03-01", "to": "2027-04-30"});
    let events = lab.call("calendar_events", range.clone()).await.unwrap();
    let local = crate::calendar::local_tz() == chrono_tz::America::Santiago;
    assert_eq!(events["total"], 3, "{events}");
    if local {
        let starts: Vec<_> = events["events"].as_array().unwrap().iter().map(|e| e["start"].as_str().unwrap()).collect();
        assert_eq!(starts, ["2027-03-29T10:00", "2027-04-05T10:00", "2027-04-12T10:00"]);
    }
    assert_eq!((&events["events"][0]["title"], &events["events"][0]["recurring"]), (&json!("Reunión; equipo, A"), &json!(true)));

    // Editar un campo conserva lo demás; borrar exige autorización.
    lab.call("calendar_update", json!({"event_id": created["event_id"], "title": "Otro", "location": ""})).await.unwrap();
    let events = lab.call("calendar_events", range.clone()).await.unwrap();
    assert_eq!((&events["total"], &events["events"][0]["title"], &events["events"][0]["location"]), (&json!(3), &json!("Otro"), &Value::Null));
    assert!(lab.asked().is_empty());
    lab.call("calendar_delete", json!({"event_id": created["event_id"]})).await.unwrap_err();
    assert!(lab.asked()[0].contains("TODA la serie"));
    lab.authorize(true);
    lab.call("calendar_delete", json!({"event_id": created["event_id"]})).await.unwrap();
    assert_eq!(lab.call("calendar_events", range).await.unwrap()["total"], 0);

    // Todo el día: el fin es inclusive.
    lab.call("calendar_create", json!({"calendar_id": id, "title": "Viaje", "start": "2027-05-03", "end": "2027-05-05"})).await.unwrap();
    let trip = lab.call("calendar_events", json!({"from": "2027-05-05", "to": "2027-05-05"})).await.unwrap();
    let trip = &trip["events"][0];
    assert_eq!((&trip["start"], &trip["end"], &trip["all_day"]), (&json!("2027-05-03"), &json!("2027-05-05"), &json!(true)), "{trip}");
    let foreign = lab.call("calendar_delete", json!({"event_id": "https://example.com/x.ics"})).await.unwrap_err();
    assert!(foreign.contains("no pertenece"), "{foreign}");
}

#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN"]
async fn contacts_end_to_end() {
    let lab = lab().await;
    let created = lab.call("contacts_create", json!({"first_name": "José", "last_name": "Núñez", "organization": "Acme, S.A.",
        "add_phones": ["+56 9 1234 5678"], "add_emails": ["jose@example.com", "otro@example.com"]})).await.unwrap();
    let id = &created["contact_id"];
    let found = lab.call("contacts_search", json!({"query": "núñez acme"})).await.unwrap();
    assert_eq!((&found["total"], &found["contacts"][0]["name"], &found["contacts"][0]["organization"]), (&json!(1), &json!("José Núñez"), &json!("Acme, S.A.")), "{found}");
    let updated = lab.call("contacts_update", json!({"contact_id": id, "first_name": "Pepe", "remove_values": ["otro@example.com"], "note": "a\nb"})).await.unwrap();
    assert_eq!((&updated["contact"]["name"], &updated["contact"]["emails"]), (&json!("Pepe Núñez"), &json!(["jose@example.com"])), "{updated}");
    // La caché nota el cambio de versión.
    let found = lab.call("contacts_search", json!({"query": "pepe"})).await.unwrap();
    assert_eq!((&found["contacts"][0]["note"], &found["contacts"][0]["phones"]), (&json!("a\nb"), &json!(["+56 9 1234 5678"])));
    lab.call("contacts_update", json!({"contact_id": id, "first_name": "x\nEMAIL:inyectado@example.com"})).await.unwrap_err();
    lab.call("contacts_delete", json!({"contact_id": id})).await.unwrap_err();
    assert_eq!(lab.call("contacts_search", json!({})).await.unwrap()["total"], 1);
    lab.authorize(true);
    lab.call("contacts_delete", json!({"contact_id": id})).await.unwrap();
    assert_eq!(lab.call("contacts_search", json!({})).await.unwrap()["total"], 0);
}

/// El servidor lee el llavero desde un hilo de tokio; usa una entrada temporal propia.
#[tokio::test]
#[ignore = "usa el llavero real del escritorio"]
async fn keyring_works_inside_runtime() {
    let read = tokio::task::spawn_blocking(|| {
        let entry = keyring::Entry::new("icloud-mcp-prueba", &uuid::Uuid::new_v4().to_string())?;
        write_secret(&entry, "temporal").unwrap();
        let read = read_secret(&entry);
        entry.delete_credential()?;
        read
    });
    assert_eq!(read.await.unwrap().unwrap(), "temporal");
}

// ---- Sesión web y Drive ----

struct Apple {
    base: String,
    http: reqwest::Client,
    fake: Option<Fake>,
    dir: PathBuf,
}

impl Apple {
    async fn start() -> Self {
        crate::install_tls();
        let bin = PathBuf::from(std::env::var("ICLOUD_TEST_BIN").expect("falta ICLOUD_TEST_BIN"));
        let dir = std::env::temp_dir().join(format!("icloud-mcp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let port = port();
        let log = std::fs::File::create(dir.join("apple.log")).unwrap();
        let fake = Command::new(bin.join("python")).args(["tests/fake_icloud.py", &port.to_string()]).stderr(log).spawn().unwrap();
        let apple = Self { base: format!("http://127.0.0.1:{port}"), http: reqwest::Client::new(), fake: Some(Fake(fake)), dir };
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return apple;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("el iCloud simulado no arrancó");
    }

    fn web(&self, saved: Option<String>) -> Web {
        let endpoints = WebEndpoints { auth: format!("{}/auth", self.base), setup: format!("{}/setup", self.base), test_origin: Some(self.base.clone()) };
        Web::new("Yo@Example.com", endpoints, saved, false).unwrap()
    }

    /// Cambia el estado del simulador y lo devuelve.
    async fn set(&self, state: Value) -> Value {
        self.http.post(format!("{}/test", self.base)).json(&state).send().await.unwrap().json().await.unwrap()
    }

    async fn signed_in(&self) -> Web {
        let web = self.web(None);
        web.begin("clave ñandú").await.unwrap().unwrap();
        assert!(web.verify("123456", None).await.unwrap());
        web.finish(true).await.unwrap();
        web
    }
}

#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN"]
async fn sign_in_with_two_factor() {
    let apple = Apple::start().await;
    let web = apple.web(None);
    let wrong = web.begin("otra").await.unwrap_err().to_string();
    assert!(wrong.contains("rechazó el correo o la contraseña (401, código -20101: incorrecto)"), "{wrong}");

    // Por SMS, con un primer código equivocado.
    let phones = web.begin("clave ñandú").await.unwrap().unwrap();
    assert_eq!((phones.len(), phones[0].label.as_str()), (1, "+56 •••• 78"));
    web.send_sms(&phones[0]).await.unwrap();
    assert!(!web.verify("000000", Some(&phones[0])).await.unwrap());
    assert!(web.verify("123456", Some(&phones[0])).await.unwrap());
    web.finish(true).await.unwrap();

    // La sesión guardada no contiene la contraseña y sirve en otro proceso sin volver a entrar.
    let saved = web.snapshot().unwrap();
    assert!(!saved.contains("ñandú"));
    let again = apple.web(Some(saved.clone()));
    again.connect(crate::web::DRIVE, false).await.unwrap();
    assert_eq!(apple.set(json!({"protocol": "s2k_fo"})).await["logins"], 1);

    // Un equipo de confianza entra sin 2FA, también con la otra variante de contraseña.
    assert!(apple.web(Some(saved)).begin("clave ñandú").await.unwrap().is_none());
    assert!(again.logout().await.unwrap());
    let nobody = apple.web(None).connect(crate::web::DRIVE, false).await.unwrap_err().to_string();
    assert!(nobody.contains("login-drive"), "{nobody}");
}

/// Lo que hacen `login-drive` y, después, el servidor: guardar y reabrir la sesión en otro proceso.
#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN y el llavero real del escritorio"]
async fn session_survives_restart() {
    let apple = Apple::start().await;
    let user = format!("prueba-{}@example.com", uuid::Uuid::new_v4());
    let load = |user: String| tokio::task::spawn_blocking(move || load_web_session(&user));
    assert!(load(user.clone()).await.unwrap().unwrap().is_none());
    let first = apple.signed_in().await.snapshot().unwrap();
    let endpoints = || WebEndpoints { auth: format!("{}/auth", apple.base), setup: format!("{}/setup", apple.base), test_origin: Some(apple.base.clone()) };
    let web = Web::new(&user, endpoints(), Some(first), true).unwrap();
    web.finish(false).await.unwrap();
    crate::drive::list(&web, "/").await.unwrap();
    web.save().await.unwrap();

    let saved = load(user.clone()).await.unwrap().unwrap();
    assert_eq!(saved.as_deref(), Some(web.snapshot().unwrap().as_str()));
    let reopened = Web::new(&user, endpoints(), saved, true).unwrap();
    let root = crate::drive::list(&reopened, "/").await;
    remove_web_session().unwrap();
    tokio::task::spawn_blocking(move || keyring::Entry::new("icloud-mcp-web", &user).unwrap().delete_credential()).await.unwrap().unwrap();
    assert_eq!(root.unwrap()["total"], 3);
}

#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN"]
async fn advanced_protection_needs_consent() {
    let apple = Apple::start().await;
    apple.set(json!({"pcs": true})).await;
    let web = apple.signed_in().await;
    assert!(web.connect(crate::web::DRIVE, false).await.unwrap_err().to_string().contains("Protección avanzada"));
    apple.set(json!({"consent": 1})).await;
    web.connect(crate::web::DRIVE, false).await.unwrap();
}

#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN"]
async fn session_never_leaves_apple() {
    let apple = Apple::start().await;
    apple.set(json!({"docws": "https://docws.icloud.com.evil.example"})).await;
    let web = apple.signed_in().await;
    let error = crate::drive::read_text(&web, "/Documentos/Año.txt", 10).await.unwrap_err().to_string();
    assert!(error.contains("servidor inesperado"), "{error}");
}

#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN"]
async fn drive_end_to_end() {
    let mut apple = Apple::start().await;
    let web = apple.signed_in().await;
    let lab = connect(Server::new(None, Some(web)), apple.dir.clone(), apple.fake.take().into_iter().collect()).await;

    let root = lab.call("drive_list", json!({})).await.unwrap();
    let names: Vec<_> = root["items"].as_array().unwrap().iter().map(|i| i["path"].as_str().unwrap()).collect();
    assert_eq!(names, ["/Documentos", "/Equipo", "/Pages"]);

    // «ñ» descompuesta en iCloud, compuesta en la petición; vacíos, binarios y paquetes.
    let note = lab.call("drive_read", json!({"path": "/Documentos/Año.txt"})).await.unwrap();
    assert_eq!(note["text"], "¡Hola desde Drive!");
    assert_eq!(lab.call("drive_read", json!({"path": "/Documentos/vacío.txt"})).await.unwrap()["text"], "");
    assert!(lab.call("drive_read", json!({"path": "/Documentos/foto.bin"})).await.unwrap_err().contains("drive_download"));
    let saved = lab.call("drive_download", json!({"path": "/Documentos/foto.bin"})).await.unwrap();
    let path = PathBuf::from(saved["saved"].as_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), [0u8, 0xff].repeat(5000));
    let package = lab.call("drive_download", json!({"path": "/Documentos/Carta.pages"})).await.unwrap();
    assert!(package["saved"].as_str().unwrap().ends_with("Carta.pages.zip"), "{package}");
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    let found = lab.call("drive_search", json!({"query": "AÑO"})).await.unwrap();
    assert_eq!((found["items"].as_array().unwrap().len(), &found["complete"]), (1, &json!(true)), "{found}");

    // La sesión caduca a mitad de camino: se renueva sola.
    apple.set(json!({"cookie": null})).await;
    lab.call("drive_create_folder", json!({"parent": "/Documentos", "name": "Nueva"})).await.unwrap();
    assert_eq!(apple.set(json!({})).await["logins"], 2);

    // Subir, sin sobrescribir ni tocar archivos ocultos.
    let local = lab.dir.join("Señal \"1\".txt");
    std::fs::write(&local, "contenido subido").unwrap();
    let up = json!({"local_path": local, "folder": "/Documentos/Nueva"});
    lab.call("drive_upload", up.clone()).await.unwrap();
    assert!(lab.call("drive_upload", up).await.unwrap_err().contains("ya existe"));
    assert_eq!(lab.call("drive_read", json!({"path": "/Documentos/Nueva/Señal \"1\".txt"})).await.unwrap()["text"], "contenido subido");
    std::fs::write(lab.dir.join(".env"), "x").unwrap();
    assert!(lab.call("drive_upload", json!({"local_path": lab.dir.join(".env")})).await.unwrap_err().contains("ocultos"));

    // Renombrar y mover, con sus límites.
    let renamed = lab.call("drive_rename", json!({"path": "/Documentos/Nueva/Señal \"1\".txt", "new_name": "final.md"})).await.unwrap();
    assert_eq!(renamed["renamed"], "/Documentos/Nueva/final.md");
    lab.call("drive_move", json!({"path": "/Documentos/Nueva/final.md", "target_folder": "/"})).await.unwrap();
    for (path, target) in [("/Documentos", "/Documentos/Nueva"), ("/", "/Documentos"), ("/Pages", "/Documentos")] {
        lab.call("drive_move", json!({"path": path, "target_folder": target})).await.unwrap_err();
    }
    apple.set(json!({"conflict": true})).await;
    assert!(lab.call("drive_rename", json!({"path": "/final.md", "new_name": "x.md"})).await.unwrap_err().contains("ETAG_CONFLICT"));
    apple.set(json!({"conflict": false})).await;
    assert!(lab.asked().is_empty());

    // Lo compartido y la papelera piden autorización.
    assert!(lab.call("drive_move", json!({"path": "/final.md", "target_folder": "/Equipo"})).await.unwrap_err().contains("no autorizó"));
    assert!(lab.call("drive_upload", json!({"local_path": local, "folder": "/Equipo"})).await.unwrap_err().contains("no autorizó"));
    lab.call("drive_trash", json!({"path": "/final.md"})).await.unwrap_err();
    assert_eq!(lab.asked().len(), 3);
    lab.authorize(true);
    lab.call("drive_trash", json!({"path": "/final.md"})).await.unwrap();
    let trash = lab.call("drive_trash_list", json!({})).await.unwrap();
    let id = trash["items"][0]["trash_id"].clone();
    lab.call("drive_restore", json!({"trash_id": id})).await.unwrap();
    // Un elemento vigente nunca se puede borrar para siempre.
    assert!(lab.call("drive_delete_forever", json!({"trash_id": id})).await.unwrap_err().contains("no está en la papelera"));
    lab.call("drive_trash", json!({"path": "/final.md"})).await.unwrap();
    lab.authorize(false);
    lab.call("drive_delete_forever", json!({"trash_id": id})).await.unwrap_err();
    lab.authorize(true);
    lab.call("drive_delete_forever", json!({"trash_id": id})).await.unwrap();
    assert_eq!(lab.call("drive_trash_list", json!({})).await.unwrap()["total"], 0);
}

#[test]
fn note_text_limits() {
    use crate::notes::{Document, compose};
    for (title, text) in [("", "x"), ("a\nb", ""), ("a", "\u{fffc}"), ("a", "\u{7}")] {
        assert!(compose(title, text).is_err(), "{title:?} {text:?}");
    }
    assert!(compose("a", &"x".repeat(70_000)).is_err());
    for damaged in [&b""[..], b"hola", &[0x1f, 0x8b, 1], &[0x78, 0x9c, 0x03, 0x00, 0, 0, 0, 1]] {
        assert!(Document::parse(damaged).is_err());
    }
    let (document, snippet) = compose("Título", "").unwrap();
    assert_eq!((Document::parse(&document).unwrap().render(&Default::default()).as_str(), snippet.as_str()), ("Título", "No additional text"));
}

#[tokio::test]
#[ignore = "necesita ICLOUD_TEST_BIN"]
async fn notes_end_to_end() {
    let mut apple = Apple::start().await;
    let web = apple.signed_in().await;
    let lab = connect(Server::new(None, Some(web)), apple.dir.clone(), apple.fake.take().into_iter().collect()).await;
    let titles = |v: &Value| v["notes"].as_array().unwrap().iter().map(|n| n["title"].as_str().unwrap().to_string()).collect::<Vec<_>>();

    let folders = lab.call("notes_folders", json!({})).await.unwrap();
    let paths: Vec<_> = folders.as_array().unwrap().iter().map(|f| (f["path"].as_str().unwrap(), f["notes"].as_u64().unwrap(), f["shared"] == true)).collect();
    assert_eq!(paths, [("Equipo", 1, true), ("Notas", 2, false), ("Trabajo", 0, false), ("Trabajo/Ideas", 1, false), ("Eliminadas recientemente", 1, false)]);

    // Recientes primero, sin la papelera; por carpeta incluye subcarpetas; el texto largo también se busca.
    let recent = lab.call("notes_search", json!({})).await.unwrap();
    assert_eq!(titles(&recent), ["Compras 🛒", "Larga", "Clave", "De todos"]);
    assert_eq!(titles(&lab.call("notes_search", json!({"folder_id": "trabajo"})).await.unwrap()), ["Larga"]);
    assert_eq!(titles(&lab.call("notes_search", json!({"folder_id": "TrashFolder-CloudKit"})).await.unwrap()), ["Vieja"]);
    assert_eq!(titles(&lab.call("notes_search", json!({"query": "ESCONDIDO archivo"})).await.unwrap()), ["Larga"]);
    assert_eq!(titles(&lab.call("notes_search", json!({"query": "ají"})).await.unwrap()), ["Compras 🛒"]);

    let read = lab.call("notes_read", json!({"note_id": "n1"})).await.unwrap();
    assert_eq!(read["text"], "Compras 🛒\n- [x] Leche\n- [ ] Pan de ají\n1. uno\n  1. sub\n2. dos\nsitio (https://example.com)\n#casa [imagen]");
    let locked = lab.call("notes_read", json!({"note_id": "n3"})).await.unwrap();
    assert!(locked["text"].is_null() && locked["locked"] == true, "{locked}");
    lab.call("notes_read", json!({"note_id": "trabajo"})).await.unwrap_err();
    assert!(lab.call("notes_read", json!({"note_id": "nada"})).await.unwrap_err().contains("ya no existe"));

    // Crear, también si se pierde la respuesta: no se informa un error ni se duplica.
    let text = "Hola 👋 ñandú\n\n- [ ] pendiente\n- [x] lista\n  - sub\n- punto\nfin";
    let made = lab.call("notes_create", json!({"title": "Nueva", "text": text, "folder_id": "ideas"})).await.unwrap();
    assert_eq!(made["folder"], "Trabajo/Ideas");
    let id = made["created"].clone();
    assert_eq!(lab.call("notes_read", json!({"note_id": id})).await.unwrap()["text"], format!("Nueva\n\n{text}"));
    apple.set(json!({"cut": true})).await;
    lab.call("notes_create", json!({"title": "Cortada"})).await.unwrap();
    assert_eq!(lab.call("notes_search", json!({"query": "cortada"})).await.unwrap()["total"], 1);
    for folder in ["equipo", "nada", "TrashFolder-CloudKit"] {
        lab.call("notes_create", json!({"title": "x", "folder_id": folder})).await.unwrap_err();
    }

    // Mover y eliminar.
    lab.call("notes_move", json!({"note_id": id, "folder_id": "trabajo"})).await.unwrap();
    for (note, folder) in [("n3", "trabajo"), ("n5", "trabajo"), ("n1", "equipo"), ("n1", "TrashFolder-CloudKit"), ("n1", "DefaultFolder-CloudKit")] {
        lab.call("notes_move", json!({"note_id": note, "folder_id": folder})).await.unwrap_err();
    }
    apple.set(json!({"conflict": true})).await;
    assert!(lab.call("notes_move", json!({"note_id": "n1", "folder_id": "trabajo"})).await.unwrap_err().contains("cambió"));
    apple.set(json!({"conflict": false})).await;
    assert!(lab.asked().is_empty());
    assert!(lab.call("notes_trash", json!({"note_id": id})).await.unwrap_err().contains("no autorizó"));
    assert!(lab.asked()[0].contains("Nueva"));
    lab.authorize(true);
    lab.call("notes_trash", json!({"note_id": id})).await.unwrap();
    assert_eq!(lab.call("notes_search", json!({"query": "ñandú"})).await.unwrap()["total"], 0);
    lab.call("notes_move", json!({"note_id": id, "folder_id": "ideas"})).await.unwrap();
    assert_eq!(lab.call("notes_search", json!({"query": "ñandú"})).await.unwrap()["total"], 1);
}
