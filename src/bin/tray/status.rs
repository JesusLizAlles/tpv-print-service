#![cfg_attr(not(windows), allow(dead_code))]
//! Estado del agente leído de `/api/admin/state`, y lo que el icono muestra según ese estado.

use std::process::ExitCode;
use std::time::Duration;

use chrono::Local;
use serde_json::Value;
use tpvprint::config::{data_dir, load_config};

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub reachable: bool,
    pub error: Option<String>,
    pub version: Option<String>,
    pub queue_state: Option<String>,
    pub tpv: Option<String>,
    pub last_error: Option<String>,
    pub printed: i64,
    pub failed: i64,
    pub update_available: bool,
    pub latest: Option<String>,
    pub simulate_until: Option<String>,
}

/// Puerto y esquema de la API local, de `config.json` (legible por todos los usuarios).
pub fn base_url() -> String {
    let cfg = load_config(&data_dir());
    format!("{}://127.0.0.1:{}", if cfg.https { "https" } else { "http" }, cfg.port)
}

/// Valida el certificado con el almacén de Windows, donde el instalador dejó la CA local.
pub fn client() -> reqwest::blocking::Client {
    tpvprint::init_crypto();
    reqwest::blocking::Client::builder()
        .user_agent("TPVPrintTray")
        .timeout(Duration::from_secs(4))
        .build()
        .expect("cliente HTTP")
}

pub fn fetch(client: &reqwest::blocking::Client) -> Status {
    let result = (|| -> Result<Value, String> {
        let res = client
            .get(format!("{}/api/admin/state", base_url()))
            .header("accept", "application/json")
            .send()
            .map_err(|e| error_chain(&e))?;
        if !res.status().is_success() {
            return Err(format!("el agente respondió {}", res.status().as_u16()));
        }
        serde_json::from_str(&res.text().map_err(|e| error_chain(&e))?).map_err(|e| e.to_string())
    })();
    match result {
        Ok(st) => {
            let s = |v: &Value| v.as_str().map(String::from);
            let agent = &st["agent"];
            Status {
                reachable: true,
                error: None,
                version: s(&st["version"]),
                queue_state: s(&agent["state"]),
                tpv: s(&agent["tpvName"]),
                last_error: s(&agent["lastError"]),
                printed: agent["printed"].as_i64().unwrap_or(0),
                failed: agent["failed"].as_i64().unwrap_or(0),
                update_available: st["updater"]["available"].as_bool().unwrap_or(false),
                latest: s(&st["updater"]["latest"]),
                simulate_until: s(&st["config"]["simulateUntil"]),
            }
        }
        Err(e) => Status { reachable: false, error: Some(e), ..Status::default() },
    }
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        msg = format!("{msg}: {s}");
        source = s.source();
    }
    msg
}

/// Para el CI: 0 si el agente responde por HTTPS con un estado válido.
pub fn check() -> ExitCode {
    let s = fetch(&client());
    if s.reachable
        && s.version.as_deref().is_some_and(|v| !v.is_empty())
        && s.queue_state.as_deref().is_some_and(|v| !v.is_empty())
    {
        ExitCode::SUCCESS
    } else {
        eprintln!("{}", s.error.unwrap_or_else(|| "estado incompleto".into()));
        ExitCode::from(2)
    }
}

pub fn open_panel() -> Result<(), String> {
    let url = format!("{}/admin", base_url());
    let spawn = if cfg!(windows) {
        std::process::Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", &url]).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(&url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(&url).spawn()
    };
    spawn.map(|_| ()).map_err(|e| format!("No se pudo abrir el navegador: {e}"))
}

pub fn warn_user(message: &str) {
    #[cfg(windows)]
    crate::gui::message_box(message);
    #[cfg(not(windows))]
    eprintln!("{message}");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Light {
    Ok,
    Warn,
    Bad,
}

/// Color del icono y texto del estado.
pub fn describe(s: &Status) -> (Light, String) {
    let (mut light, mut text) = if !s.reachable {
        (Light::Bad, "El servicio no responde".to_string())
    } else {
        match s.queue_state.as_deref() {
            Some("conectado") => (
                Light::Ok,
                format!(
                    "Conectado{}",
                    s.tpv.as_deref().filter(|t| !t.is_empty()).map(|t| format!(" · {t}")).unwrap_or_default()
                ),
            ),
            Some("sin-vincular") => (Light::Ok, "Funcionando · sin vincular a la cola".into()),
            Some("revocado") => (Light::Bad, "Vinculación revocada: vuelve a vincularlo".into()),
            Some("sin-conexion") => (Light::Warn, "Sin conexión con el servidor".into()),
            _ => (Light::Warn, "Conectando con el servidor…".into()),
        }
    };
    if s.reachable
        && let Some(until) = s.simulate_until.as_deref().filter(|u| !u.is_empty())
    {
        // En simulación no se imprime nada: que se vea siempre, aunque todo lo demás vaya bien.
        light = Light::Warn;
        text = match tpvprint::util::parse_iso(until) {
            Some(t) => format!("Simulación: no se imprime hasta las {}", t.with_timezone(&Local).format("%H:%M")),
            None => "Simulación: no se imprime nada".into(),
        };
    }
    (light, text)
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max - 1).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colores_y_textos() {
        let up = |state: &str| Status {
            reachable: true,
            queue_state: Some(state.into()),
            tpv: Some("Barra".into()),
            ..Status::default()
        };
        assert_eq!(describe(&up("conectado")), (Light::Ok, "Conectado · Barra".into()));
        assert_eq!(describe(&up("sin-conexion")).0, Light::Warn);
        assert_eq!(describe(&up("revocado")).0, Light::Bad);
        assert_eq!(describe(&Status::default()), (Light::Bad, "El servicio no responde".into()));
        let sim = Status { simulate_until: Some("2026-12-16T18:30:00.000Z".into()), ..up("conectado") };
        let (light, text) = describe(&sim);
        assert_eq!(light, Light::Warn);
        assert!(text.starts_with("Simulación: no se imprime hasta las "), "{text}");
    }

    #[test]
    fn recorta_con_puntos_suspensivos() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
    }
}
