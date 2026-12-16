//! Configuración del agente en `%ProgramData%\TPVPrint\config.json` (en Linux/macOS, para
//! desarrollo, `~/.local/share/tpv-print-service`). `TPVPRINT_DATA` la sustituye.
//!
//! `config.json` la pueden leer todos los usuarios del equipo (el icono de la bandeja lee el
//! puerto); por eso el token del agente va aparte, en `private/credentials.json`.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::escpos::Codepage;
use crate::util::{json_int, parse_iso, write_atomic};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerLink {
    /// URL base del TPV, p. ej. https://tpv.ejemplo.com
    pub url: String,
    pub agent_id: String,
    pub token: String,
    pub tpv_id: String,
    pub tpv_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Updates {
    pub auto: bool,
    /// Franja horaria local en la que se instalan las actualizaciones automáticas [inicio, fin)
    pub window_start: u32,
    pub window_end: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Puerto de la API local (la que llama la web del TPV)
    pub port: u16,
    /// 127.0.0.1: solo este equipo. 0.0.0.0 si otro equipo de la red tuviera que imprimir aquí.
    pub listen_host: String,
    pub https: bool,
    /// Orígenes que pueden llamar a la API local. `["*"]` mantiene el comportamiento del servicio Python.
    pub allowed_origins: Vec<String>,
    pub codepage: Codepage,
    /// Ancho máximo de imagen en puntos: 576 en papel de 80 mm, 384 en 58 mm
    pub max_image_width: u32,
    pub server: Option<ServerLink>,
    /// Modo simulación hasta esta fecha (ISO): no se imprime nada, cada trabajo solo se guarda para
    /// la vista previa. Caduca solo para que no se quede activado por descuido en producción.
    pub simulate_until: Option<String>,
    pub updates: Updates,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: 3000,
            listen_host: "127.0.0.1".into(),
            https: true,
            allowed_origins: vec!["*".into()],
            codepage: Codepage::Cp858,
            max_image_width: 576,
            server: None,
            simulate_until: None,
            updates: Updates { auto: true, window_start: 4, window_end: 6 },
        }
    }
}

impl Config {
    /// Todos los campos, también el token: es lo que se pasa a [`sanitize_config`] al combinar.
    pub fn to_value(&self) -> Value {
        json!({
            "port": self.port,
            "listenHost": self.listen_host,
            "https": self.https,
            "allowedOrigins": self.allowed_origins,
            "codepage": self.codepage,
            "maxImageWidth": self.max_image_width,
            "server": self.server,
            "simulateUntil": self.simulate_until,
            "updates": self.updates,
        })
    }

    /// Lo que va a `config.json`, legible por todos: el servidor sin el token ni el id del agente.
    fn public_value(&self) -> Value {
        let mut v = self.to_value();
        v["server"] = match &self.server {
            Some(s) => json!({ "url": s.url, "tpvId": s.tpv_id, "tpvName": s.tpv_name }),
            None => Value::Null,
        };
        v
    }

    pub fn is_simulating(&self, now: DateTime<Utc>) -> bool {
        self.simulate_until.as_deref().and_then(parse_iso).is_some_and(|until| until > now)
    }
}

/// Carpeta de datos: `TPVPRINT_DATA`, o `%ProgramData%\TPVPrint` en Windows.
pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("TPVPRINT_DATA").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    if cfg!(windows) {
        let base =
            std::env::var_os("ProgramData").filter(|d| !d.is_empty()).unwrap_or_else(|| "C:\\ProgramData".into());
        PathBuf::from(base).join("TPVPrint")
    } else {
        let home = std::env::var_os("HOME").unwrap_or_else(|| ".".into());
        PathBuf::from(home).join(".local").join("share").join("tpv-print-service")
    }
}

pub fn config_path(dir: &Path) -> PathBuf {
    dir.join("config.json")
}

/// Carpeta solo para SYSTEM y Administradores (el instalador fija sus permisos): token y clave TLS.
pub fn private_dir(dir: &Path) -> PathBuf {
    dir.join("private")
}

fn credentials_path(dir: &Path) -> PathBuf {
    private_dir(dir).join("credentials.json")
}

pub fn load_config(dir: &Path) -> Config {
    let mut raw = read_json(&config_path(dir)).unwrap_or(Value::Object(Map::new()));
    if let (Some(server), Some(creds)) =
        (raw.get_mut("server").and_then(Value::as_object_mut), read_json(&credentials_path(dir)))
        && let Some(creds) = creds.as_object()
    {
        for key in ["agentId", "token"] {
            server.insert(key.into(), creds.get(key).cloned().unwrap_or(Value::Null));
        }
    }
    sanitize_config(&raw)
}

pub fn save_config(dir: &Path, cfg: &Config) -> std::io::Result<()> {
    match &cfg.server {
        Some(s) => {
            let creds = json!({ "agentId": s.agent_id, "token": s.token });
            write_atomic(&credentials_path(dir), to_pretty(&creds).as_bytes())?;
        }
        None => match std::fs::remove_file(credentials_path(dir)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        },
    }
    write_atomic(&config_path(dir), to_pretty(&cfg.public_value()).as_bytes())
}

fn to_pretty(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_default();
    s.push('\n');
    s
}

fn read_json(file: &Path) -> Option<Value> {
    match std::fs::read(file) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("{} no se pudo leer: {e}", file.file_name().unwrap_or_default().to_string_lossy());
                None
            }
        },
        // No existe, o es private/ leído por un usuario sin privilegios (icono de la bandeja).
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => None,
        Err(e) => {
            eprintln!("{} no se pudo leer: {e}", file.file_name().unwrap_or_default().to_string_lossy());
            None
        }
    }
}

/// Valida campo a campo: lo que no es válido toma el valor por defecto.
pub fn sanitize_config(input: &Value) -> Config {
    let empty = Map::new();
    let r = input.as_object().unwrap_or(&empty);
    let d = Config::default();
    let updates = r.get("updates").and_then(Value::as_object).unwrap_or(&empty);
    let hour =
        |v: Option<&Value>, def: u32| v.and_then(json_int).filter(|h| (0..=24).contains(h)).map_or(def, |h| h as u32);
    Config {
        port: r.get("port").filter(|v| valid_port(v)).and_then(json_int).map_or(d.port, |p| p as u16),
        listen_host: r
            .get("listenHost")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map_or(d.listen_host, String::from),
        https: r.get("https").and_then(Value::as_bool).unwrap_or(d.https),
        allowed_origins: match r.get("allowedOrigins").and_then(Value::as_array) {
            Some(a) if a.iter().all(Value::is_string) => {
                a.iter().filter_map(|o| o.as_str().map(String::from)).collect()
            }
            _ => d.allowed_origins,
        },
        codepage: r.get("codepage").and_then(Value::as_str).and_then(Codepage::from_name).unwrap_or(d.codepage),
        max_image_width: r
            .get("maxImageWidth")
            .and_then(json_int)
            .filter(|w| (128..=2048).contains(w))
            .map_or(d.max_image_width, |w| w as u32),
        server: sanitize_server(r.get("server")),
        simulate_until: r
            .get("simulateUntil")
            .and_then(Value::as_str)
            .filter(|s| parse_iso(s).is_some())
            .map(String::from),
        updates: Updates {
            auto: updates.get("auto").and_then(Value::as_bool).unwrap_or(d.updates.auto),
            window_start: hour(updates.get("windowStart"), d.updates.window_start),
            window_end: hour(updates.get("windowEnd"), d.updates.window_end),
        },
    }
}

fn sanitize_server(v: Option<&Value>) -> Option<ServerLink> {
    let o = v?.as_object()?;
    let get = |k: &str| o.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
    Some(ServerLink {
        url: get("url")?.trim_end_matches('/').to_string(),
        agent_id: get("agentId")?,
        token: get("token")?,
        tpv_id: get("tpvId")?,
        tpv_name: o.get("tpvName").and_then(Value::as_str).unwrap_or_default().to_string(),
    })
}

pub fn valid_port(v: &Value) -> bool {
    json_int(v).is_some_and(|p| (1..=65535).contains(&p))
}

/// Configuración en memoria compartida por la API, la cola y las actualizaciones. Guardar escribe
/// en disco (salvo en los tests, que no tienen carpeta) y sustituye la copia en memoria.
pub struct ConfigStore {
    dir: Option<PathBuf>,
    cfg: RwLock<Config>,
}

impl ConfigStore {
    pub fn new(dir: PathBuf, cfg: Config) -> Self {
        ConfigStore { dir: Some(dir), cfg: RwLock::new(cfg) }
    }

    pub fn memory(cfg: Config) -> Self {
        ConfigStore { dir: None, cfg: RwLock::new(cfg) }
    }

    pub fn get(&self) -> Config {
        self.cfg.read().unwrap().clone()
    }

    pub fn save(&self, next: Config) -> std::io::Result<()> {
        if let Some(dir) = &self.dir {
            save_config(dir, &next)?;
        }
        *self.cfg.write().unwrap() = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("tpvprint-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn sin_fichero_valores_por_defecto() {
        assert_eq!(load_config(&temp()), Config::default());
    }

    #[test]
    fn el_token_va_aparte_y_se_junta_al_leer() {
        let dir = temp();
        let server = ServerLink {
            url: "https://tpv".into(),
            agent_id: "ag".into(),
            token: "SECRETO".into(),
            tpv_id: "t".into(),
            tpv_name: "Barra".into(),
        };
        save_config(&dir, &Config { port: 3100, server: Some(server.clone()), ..Config::default() }).unwrap();
        assert!(!std::fs::read_to_string(dir.join("config.json")).unwrap().contains("SECRETO"));
        assert!(std::fs::read_to_string(dir.join("private/credentials.json")).unwrap().contains("SECRETO"));
        let cfg = load_config(&dir);
        assert_eq!((cfg.port, cfg.server), (3100, Some(server)));
    }

    #[test]
    fn al_desvincular_borra_las_credenciales() {
        let dir = temp();
        let server = ServerLink {
            url: "https://tpv".into(),
            agent_id: "ag".into(),
            token: "x".into(),
            tpv_id: "t".into(),
            tpv_name: String::new(),
        };
        save_config(&dir, &Config { server: Some(server), ..Config::default() }).unwrap();
        save_config(&dir, &Config::default()).unwrap();
        assert!(!dir.join("private/credentials.json").exists());
        assert_eq!(load_config(&dir).server, None);
    }

    #[test]
    fn corrige_valores_no_validos() {
        let c = sanitize_config(
            &json!({ "port": 0, "codepage": "utf8", "maxImageWidth": 10, "updates": { "windowStart": 30 } }),
        );
        assert_eq!((c.port, c.codepage, c.max_image_width, c.updates.window_start), (3000, Codepage::Cp858, 576, 4));
    }

    #[test]
    fn simulacion_caduca() {
        let now = Utc::now();
        let cfg = |d: chrono::Duration| Config { simulate_until: Some(crate::util::iso(now + d)), ..Config::default() };
        assert!(cfg(chrono::Duration::minutes(1)).is_simulating(now));
        assert!(!cfg(chrono::Duration::seconds(-1)).is_simulating(now));
    }
}
