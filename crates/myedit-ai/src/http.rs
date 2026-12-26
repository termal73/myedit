//! HTTP plumbing shared by the providers: the ureq agent, error mapping
//! (Spanish, never containing keys) and SSE reading with cancellation.

use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::sse::{Parser, SseEvent};
use crate::AiError;

pub fn agent(read_timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(read_timeout)
        .user_agent(concat!("MyEdit/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Long enough for a slow first token; streams send pings.
pub const STREAM_TIMEOUT: Duration = Duration::from_secs(300);
/// Model listing / connection test.
pub const SHORT_TIMEOUT: Duration = Duration::from_secs(20);

/// Spanish message of an HTTP error status. `service` names the endpoint
/// ("Anthropic", "el servidor de IA").
pub fn status_error(service: &str, status: u16, body: &str) -> AiError {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or_else(|| v["error"].as_str())
                .or_else(|| v["message"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let what = match status {
        400 => "Petición no válida".to_string(),
        401 => "La clave de API no es válida (Herramientas › IA › Conectar IA…)".to_string(),
        403 => "La clave de API no tiene permiso para esta operación".to_string(),
        404 => "Modelo o dirección no encontrados".to_string(),
        413 => "El texto es demasiado grande para la API".to_string(),
        429 => "Se ha superado el límite de uso de la API; espera un poco y vuelve a intentarlo"
            .to_string(),
        500..=599 => format!("El servicio de {service} no está disponible ahora mismo"),
        _ => "Error de la API".to_string(),
    };
    let detail: String = detail.chars().take(300).collect();
    if detail.is_empty() {
        AiError(format!("{what} (HTTP {status})"))
    } else {
        AiError(format!("{what} (HTTP {status}): {detail}"))
    }
}

/// Maps a ureq error (the transport text has the URL, never headers).
pub fn call_error(service: &str, e: ureq::Error) -> AiError {
    match e {
        ureq::Error::Status(code, r) => {
            let text = r.into_string().unwrap_or_default();
            status_error(service, code, &text)
        }
        ureq::Error::Transport(t) => AiError(format!(
            "No se pudo conectar con {service}: {}",
            match t.kind() {
                ureq::ErrorKind::ConnectionFailed => "conexión rechazada o servidor apagado".into(),
                ureq::ErrorKind::Dns => "no se encuentra el servidor (DNS)".into(),
                ureq::ErrorKind::InvalidUrl => "la dirección no es válida".into(),
                k => k.to_string(),
            }
        )),
    }
}

/// Reads SSE events from `body` until `on` returns `false`, the stream
/// ends (`Ok(false)`: closed) or `cancel` is set (`Ok(true)`).
pub fn read_sse(
    body: impl Read,
    cancel: &AtomicBool,
    mut on: impl FnMut(SseEvent) -> Result<bool, AiError>,
) -> Result<bool, AiError> {
    let mut reader = BufReader::new(body);
    let mut parser = Parser::default();
    let mut line = String::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(true);
        }
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| AiError(format!("Se cortó la conexión: {e}")))?;
        if n == 0 {
            // A last event without its blank line.
            if let Some(ev) = parser.push_line("") {
                on(ev)?;
            }
            return Ok(false);
        }
        if let Some(ev) = parser.push_line(line.trim_end_matches(['\r', '\n'])) {
            if !on(ev)? {
                return Ok(false);
            }
        }
    }
}
