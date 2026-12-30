//! Confirmación humana para enviar y borrar.
//!
//! La respuesta llega por el formulario del cliente MCP o por un diálogo de escritorio, nunca por
//! un argumento de la herramienta: así el modelo no puede aprobarse a sí mismo.
use rmcp::{Peer, RoleServer, service::ElicitationError};
use std::time::Duration;

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Approval {
    /// Marca para autorizar esta acción
    #[schemars(title = "Autorizo esta acción")]
    autorizo: bool,
}
rmcp::elicit_safe!(Approval);

const WAIT: Duration = Duration::from_secs(180);
const REJECTED: &str = "El usuario no autorizó la acción; no se hizo ningún cambio. No la reintentes sin que la pida.";

pub async fn confirm(peer: &Peer<RoleServer>, message: &str) -> Result<(), String> {
    match peer.elicit_with_timeout::<Approval>(message, Some(WAIT)).await {
        Ok(Some(Approval { autorizo: true })) => return Ok(()),
        Ok(_) | Err(ElicitationError::UserDeclined) => return Err(REJECTED.into()),
        // El cliente no muestra formularios (o lo cerró sin responder): preguntar en el escritorio.
        Err(_) => {}
    }
    desktop(message).await
}

#[cfg(test)]
async fn desktop(_message: &str) -> Result<(), String> {
    Err("sin escritorio en las pruebas".into())
}

#[cfg(not(test))]
async fn desktop(message: &str) -> Result<(), String> {
    let output = tokio::process::Command::new("zenity")
        .args(["--question", "--no-markup", "--default-cancel", "--width=520"])
        .args(["--title=iCloud MCP: confirmar acción", "--ok-label=Autorizar", "--cancel-label=Cancelar"])
        .arg(format!("--timeout={}", WAIT.as_secs()))
        .arg(format!("--text={message}"))
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("No pude pedir confirmación (zenity: {e}); no se hizo ningún cambio."))?;
    match output.status.code() {
        Some(0) => Ok(()),
        Some(1) if output.stderr.is_empty() => Err(REJECTED.into()),
        Some(5) => Err("La confirmación expiró sin respuesta; no se hizo ningún cambio.".into()),
        _ => Err(format!(
            "No obtuve autorización; no se hizo ningún cambio. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}
