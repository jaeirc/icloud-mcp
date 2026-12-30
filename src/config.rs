//! Cuenta, servidores y credenciales. La contraseña vive solo en el llavero del sistema; la sesión de
//! Drive, en un archivo cifrado con una clave del llavero.
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use ring::{aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey}, rand::{SecureRandom, SystemRandom}};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

const SERVICE: &str = "icloud-mcp";
const WEB_SERVICE: &str = "icloud-mcp-web";

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    /// Identificador de la cuenta de Apple (puede ser un correo que no sea de iCloud).
    pub apple_id: String,
    /// Dirección @icloud.com, @me.com o @mac.com: usuario de IMAP y SMTP.
    pub mail_address: String,
}

impl Config {
    /// Usuarios con los que probar CalDAV y CardDAV, en orden.
    pub fn dav_users(&self) -> [&str; 2] {
        [&self.apple_id, &self.mail_address]
    }
}

#[derive(Clone)]
pub struct Endpoints {
    pub imap: (String, u16),
    pub smtp: (String, u16),
    pub caldav: String,
    pub carddav: String,
    /// Solo las pruebas lo activan, contra servidores en 127.0.0.1.
    pub plaintext: bool,
}

impl Endpoints {
    pub fn icloud() -> Self {
        Self {
            imap: ("imap.mail.me.com".into(), 993),
            smtp: ("smtp.mail.me.com".into(), 587),
            caldav: "https://caldav.icloud.com/".into(),
            carddav: "https://contacts.icloud.com/".into(),
            plaintext: false,
        }
    }
}

#[derive(Clone)]
pub struct Account {
    pub config: Config,
    pub password: String,
    pub endpoints: Endpoints,
}

fn path() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", SERVICE).context("no encuentro tu carpeta personal")?;
    Ok(dirs.config_dir().join("config.json"))
}

pub fn load_config() -> Result<Config> {
    let text = std::fs::read_to_string(path()?)
        .context("no hay una cuenta configurada; ejecuta `icloud-mcp login` en tu terminal")?;
    serde_json::from_str(&text).context("config.json no es válido; ejecuta `icloud-mcp login` otra vez")
}

fn entry(apple_id: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, apple_id).context("no pude abrir el llavero del sistema")
}

pub fn load_account() -> Result<Account> {
    let config = load_config()?;
    let password = read_secret(&entry(&config.apple_id)?)
        .context("no pude leer la contraseña del llavero; desbloquéalo o ejecuta `icloud-mcp login`")?;
    Ok(Account { config, password, endpoints: Endpoints::icloud() })
}

pub fn save(account: &Account) -> Result<()> {
    write_secret(&entry(&account.config.apple_id)?, &account.password).context("no pude guardar la contraseña")?;
    let path = path()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, serde_json::to_string_pretty(&account.config)?)?;
    Ok(())
}

/// gnome-keyring a veces responde sin error un secreto vacío, al leer o al escribir, si otro programa
/// usa el llavero a la vez. Nunca guardamos secretos vacíos, así que vacío significa «reintenta».
pub fn read_secret(entry: &keyring::Entry) -> keyring::Result<String> {
    for _ in 0..5 {
        let secret = entry.get_password()?;
        if !secret.is_empty() {
            return Ok(secret);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(keyring::Error::NoEntry)
}

/// Guarda y comprueba que quedó guardado.
pub fn write_secret(entry: &keyring::Entry, secret: &str) -> Result<()> {
    for _ in 0..5 {
        entry.set_password(secret).context("no pude escribir en el llavero del sistema")?;
        std::thread::sleep(Duration::from_millis(50));
        if read_secret(entry).is_ok_and(|saved| saved == secret) {
            return Ok(());
        }
    }
    bail!("el llavero del sistema no conservó los datos; inténtalo de nuevo")
}

fn web_entry(apple_id: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(WEB_SERVICE, apple_id).context("no pude abrir el llavero del sistema")
}

// La sesión de Drive es grande y cambia a menudo, y el llavero no la conserva de forma fiable. Va
// cifrada (AES-256-GCM) en un archivo privado; en el llavero queda solo la clave.

fn session_path() -> Result<PathBuf> {
    #[cfg(test)]
    return Ok(std::env::temp_dir().join(format!("icloud-mcp-sesion-{}", std::process::id())));
    #[cfg(not(test))]
    Ok(path()?.with_file_name("drive-session.bin"))
}

fn cipher(key: &str) -> Option<LessSafeKey> {
    let key = B64.decode(key).ok()?;
    Some(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).ok()?))
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new().fill(&mut bytes).ok().context("no hay aleatoriedad del sistema")?;
    Ok(bytes)
}

pub fn seal(key: &str, apple_id: &str, text: &str) -> Result<Vec<u8>> {
    let nonce: [u8; 12] = random()?;
    let mut data = text.as_bytes().to_vec();
    cipher(key)
        .and_then(|c| c.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(apple_id), &mut data).ok())
        .context("no pude cifrar la sesión de Drive")?;
    Ok([&nonce[..], &data].concat())
}

pub fn unseal(key: &str, apple_id: &str, sealed: &[u8]) -> Option<String> {
    let (nonce, data) = sealed.split_at_checked(12)?;
    let mut data = data.to_vec();
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    let text = cipher(key)?.open_in_place(nonce, Aad::from(apple_id), &mut data).ok()?;
    String::from_utf8(text.to_vec()).ok()
}

/// `None` si no hay sesión o ya no se puede descifrar: en ambos casos toca `login-drive`.
pub fn load_web_session(apple_id: &str) -> Result<Option<String>> {
    let sealed = match std::fs::read(session_path()?) {
        Ok(sealed) => sealed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => bail!("no pude leer la sesión de Drive: {error}"),
    };
    match read_secret(&web_entry(apple_id)?) {
        Ok(key) => Ok(unseal(&key, apple_id, &sealed)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => bail!("no pude leer la clave de Drive del llavero: {error}"),
    }
}

pub fn save_web_session(apple_id: &str, session: &str) -> Result<()> {
    let entry = web_entry(apple_id)?;
    let key = match read_secret(&entry) {
        Ok(key) if cipher(&key).is_some() => key,
        Ok(_) | Err(keyring::Error::NoEntry) => {
            let key = B64.encode(random::<32>()?);
            write_secret(&entry, &key)?;
            key
        }
        Err(error) => bail!("no pude leer la clave de Drive del llavero: {error}"),
    };
    let sealed = seal(&key, apple_id, session)?;
    // Se reemplaza de una vez, para que nunca quede a medias. El archivo temporal nace con permisos 0600.
    let path = session_path()?;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    std::io::Write::write_all(&mut file, &sealed)?;
    file.persist(&path).context("no pude guardar la sesión de Drive")?;
    Ok(())
}

/// Borra el archivo de sesión, si existe.
pub fn remove_web_session() -> Result<()> {
    match std::fs::remove_file(session_path()?) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => bail!("no pude borrar la sesión de Drive: {error}"),
        _ => Ok(()),
    }
}

pub fn logout() -> Result<()> {
    let config = load_config()?;
    remove_web_session()?;
    for entry in [entry(&config.apple_id)?, web_entry(&config.apple_id)?] {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(error) => bail!("no pude borrar las credenciales del llavero: {error}"),
        }
    }
    std::fs::remove_file(path()?)?;
    Ok(())
}
