mod calendar;
mod config;
mod confirm;
mod contacts;
mod dav;
mod drive;
mod lines;
mod mail;
mod notes;
mod server;
mod web;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail};
use config::{Account, Config, Endpoints};
use rmcp::{ServiceExt, transport::stdio};
use std::io::{IsTerminal, Write};
use web::{Phone, Web, WebEndpoints};

const HELP: &str = "icloud-mcp: servidor MCP para Correo, Calendario, Contactos, Drive y Notas de iCloud

  icloud-mcp          inicia el servidor MCP (lo ejecuta el cliente, no tú)
  icloud-mcp login    guarda y comprueba tu cuenta
  icloud-mcp login-drive   abre la sesión de Drive y Notas, con 2FA
  icloud-mcp status   comprueba la conexión con cada servicio
  icloud-mcp logout   borra la cuenta y la contraseña de este equipo";

fn main() -> Result<()> {
    install_tls();
    let command = std::env::args().nth(1);
    // El llavero usa D-Bus de forma bloqueante, así que se consulta fuera del runtime.
    match command.as_deref() {
        None => runtime()?.block_on(serve()),
        Some("login") => login(),
        Some("status") => {
            let account = config::load_account()?;
            runtime()?.block_on(check(&account))?;
            drive_status(&account.config)
        }
        Some("login-drive") => login_drive(),
        Some("logout") => {
            let user = config::load_config()?.apple_id;
            if let Some(saved) = config::load_web_session(&user)? {
                let web = Web::new(&user, WebEndpoints::icloud(), Some(saved), false)?;
                if !runtime()?.block_on(web.logout()).unwrap_or(false) {
                    println!("Apple no confirmó el cierre de la sesión de Drive; igual la borro de este equipo.");
                }
            }
            config::logout()?;
            println!("Listo. Revoca también la contraseña específica de app en account.apple.com.");
            Ok(())
        }
        Some("-h" | "--help") => {
            println!("{HELP}");
            Ok(())
        }
        Some(other) => bail!("comando desconocido: {other}\n\n{HELP}"),
    }
}

/// `ring` figura como obsoleto por no incluir cifrado poscuántico; evita compilar aws-lc en C.
#[allow(deprecated)]
fn install_tls() {
    rustls::crypto::ring::default_provider().install_default().ok();
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Runtime::new()?)
}

async fn serve() -> Result<()> {
    server::Server::new(None, None).serve(stdio()).await?.waiting().await?;
    Ok(())
}

fn ask(label: &str) -> Result<String> {
    print!("{label}: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim().to_string();
    if line.is_empty() {
        bail!("cancelado");
    }
    Ok(line)
}

fn ask_address(label: &str) -> Result<String> {
    loop {
        let address = ask(label)?;
        if address.parse::<lettre::Address>().is_ok() {
            return Ok(address);
        }
        println!("Escribe la dirección completa, con @.");
    }
}

/// Lleva una contraseña específica de app a la forma `abcd-efgh-ijkl-mnop`, o `None` si no lo es.
fn app_password(text: &str) -> Option<String> {
    let letters: String = text.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>().to_lowercase();
    let valid = letters.len() == 16 && letters.chars().all(|c| c.is_ascii_lowercase());
    valid.then(|| [&letters[..4], &letters[4..8], &letters[8..12], &letters[12..]].join("-"))
}

/// Comprueba la forma antes de enviarla: así no se gastan intentos con la contraseña equivocada.
fn ask_app_password() -> Result<String> {
    loop {
        let text = rpassword::prompt_password("Contraseña específica de app (no se muestra): ")?;
        if text.trim().is_empty() {
            bail!("cancelado");
        }
        if let Some(password) = app_password(&text) {
            println!("Formato correcto; comprobando con Apple…");
            return Ok(password);
        }
        println!("Eso no es una contraseña específica de app: recibí {} caracteres y deben ser 16 letras,", text.trim().chars().count());
        println!("como abcd-efgh-ijkl-mnop. No la envié. Inténtalo de nuevo o presiona Enter para salir.");
    }
}

fn login() -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("ejecuta `icloud-mcp login` en una terminal");
    }
    println!("Necesitas una contraseña específica de app, no la de tu cuenta de Apple.");
    println!("Créala en https://account.apple.com > Inicio de sesión y seguridad > Contraseñas específicas de apps.\n");
    let apple_id = ask_address("Cuenta de Apple (correo)")?;
    let mail_address = if ["@icloud.com", "@me.com", "@mac.com"].iter().any(|d| apple_id.to_lowercase().ends_with(d)) {
        apple_id.clone()
    } else {
        ask_address("Tu dirección @icloud.com")?
    };
    let password = ask_app_password()?;
    let account = Account { config: Config { apple_id, mail_address }, password, endpoints: Endpoints::icloud() };
    runtime()?.block_on(check(&account)).context("no guardé nada")?;
    config::save(&account)?;
    println!("\nCuenta guardada; la contraseña quedó en el llavero del sistema.");
    Ok(())
}

/// Falla solo si ningún servicio responde: hay cuentas sin correo de iCloud.
async fn check(account: &Account) -> Result<()> {
    let users = account.config.dav_users();
    let caldav = dav::Dav::new(&account.endpoints.caldav, &users, &account.password)?;
    let carddav = dav::Dav::new(&account.endpoints.carddav, &users, &account.password)?;
    let cache = contacts::Cache::default();
    let (mail, calendars, contacts) =
        tokio::join!(mail::check(account), calendar::calendars(&caldav), contacts::search(&carddav, &cache, "", 1));
    let results = [
        ("Correo", mail.map(|()| "conectado".to_string())),
        ("Calendario", calendars.map(|c| format!("{} calendarios", c.len()))),
        ("Contactos", contacts.map(|c| format!("{} contactos", c["total"]))),
    ];
    let mut working = 0;
    for (name, result) in results {
        match result {
            Ok(detail) => {
                working += 1;
                println!("✓ {name}: {detail}");
            }
            Err(error) => println!("✗ {name}: {error:#}"),
        }
    }
    if working == 0 {
        bail!("ningún servicio aceptó la conexión");
    }
    Ok(())
}

fn drive_status(config: &Config) -> Result<()> {
    let Some(saved) = config::load_web_session(&config.apple_id)? else {
        println!("– Drive y Notas: sin sesión; ejecuta `icloud-mcp login-drive`");
        return Ok(());
    };
    let web = Web::new(&config.apple_id, WebEndpoints::icloud(), Some(saved), true)?;
    match runtime()?.block_on(drive::list(&web, "/")) {
        Ok(root) => println!("✓ Drive: {} elementos en la raíz", root["total"]),
        Err(error) => println!("✗ Drive: {error:#}"),
    }
    match runtime()?.block_on(notes::search(&web, &Default::default(), "", None, 1)) {
        Ok(found) => println!("✓ Notas: {} notas", found["total"]),
        Err(error) => println!("✗ Notas: {error:#}"),
    }
    Ok(())
}

fn login_drive() -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("ejecuta `icloud-mcp login-drive` en una terminal");
    }
    let config = config::load_config()?;
    println!("Drive y Notas no admiten contraseñas específicas de app: usa la contraseña de tu cuenta de Apple.");
    println!("Se usa solo para este inicio de sesión y no se guarda; la sesión queda cifrada en este equipo.\n");
    let password = rpassword::prompt_password(format!("Contraseña de {} (no se muestra): ", config.apple_id))?;
    if password.is_empty() {
        bail!("cancelado");
    }
    // Solo con guiones: una contraseña normal podría tener 16 letras seguidas.
    if app_password(&password).is_some_and(|p| p == password.trim()) {
        bail!("esa es una contraseña específica de app; Drive necesita la normal de tu cuenta de Apple. No la envié");
    }
    println!("Recibí {} caracteres; comprobando con Apple…", password.chars().count());
    let saved = config::load_web_session(&config.apple_id)?;
    let web = Web::new(&config.apple_id, WebEndpoints::icloud(), saved, true)?;
    let runtime = runtime()?;
    let phones = runtime.block_on(web.begin(&password))?;
    drop(password);
    let needs_code = phones.is_some();
    if let Some(phones) = phones {
        second_factor(&runtime, &web, &phones)?;
    }
    runtime.block_on(async {
        web.finish(needs_code).await?;
        web.connect(web::DRIVE, true).await?;
        web.connect(web::NOTES, true).await?;
        let root = drive::list(&web, "/").await?;
        web.save().await?;
        println!("\n✓ Drive y Notas conectados: {} elementos en la raíz de Drive.", root["total"]);
        Ok(())
    })
}

fn second_factor(runtime: &tokio::runtime::Runtime, web: &Web, phones: &[Phone]) -> Result<()> {
    println!("\nApple pide un código de verificación de 6 dígitos:");
    println!("  • Si aparece en un iPhone, iPad o Mac, escríbelo.");
    println!("  • O créalo en el iPhone: Ajustes > tu nombre > Inicio de sesión y seguridad > Obtener código de verificación.");
    for (i, phone) in phones.iter().enumerate() {
        println!("  • Escribe s{} para recibirlo por SMS en {}.", i + 1, phone.label);
    }
    let mut sms: Option<&Phone> = None;
    let mut attempts = 0;
    while attempts < 3 {
        let answer = ask("Código")?;
        if let Some(phone) = answer.strip_prefix(['s', 'S']).and_then(|n| n.parse::<usize>().ok()).and_then(|n| phones.get(n.wrapping_sub(1))) {
            runtime.block_on(web.send_sms(phone))?;
            println!("SMS enviado a {}.", phone.label);
            sms = Some(phone);
            continue;
        }
        let code: String = answer.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
        if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
            println!("Deben ser 6 dígitos.");
            continue;
        }
        if runtime.block_on(web.verify(&code, sms))? {
            return Ok(());
        }
        attempts += 1;
        println!("Apple no aceptó el código.");
    }
    bail!("demasiados códigos incorrectos; vuelve a empezar en unos minutos")
}
