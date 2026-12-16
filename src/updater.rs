//! Actualizaciones desde las Releases publicadas del repositorio (los borradores no cuentan).
//!
//! 1. Cada 6 horas (y al pulsar "Buscar actualización") se consulta `releases/latest`.
//! 2. Si hay una versión mayor, se descargan el instalador y `SHA256SUMS.txt` y se comprueba la suma.
//! 3. El instalador se lanza en modo silencioso como tarea programada de SYSTEM: si fuera un proceso
//!    hijo del agente, moriría al parar el servicio para sustituir los ficheros.
//!
//! Las automáticas solo se instalan dentro de la franja horaria configurada y sin trabajos en curso.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Local, Timelike};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::job::describe_http_error;
use crate::log::{self, Source};
use crate::util::{hex, now_iso, run_hidden};
use crate::version::{REPO, VERSION};

#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    pub name: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UpdateInfo {
    pub version: String,
    pub installer: Asset,
    pub sums: Asset,
    pub notes_url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdaterState {
    Inactivo,
    Buscando,
    Descargando,
    Instalando,
    Error,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterStatus {
    pub current: String,
    pub checked_at: Option<String>,
    pub latest: Option<String>,
    pub available: bool,
    pub state: UpdaterState,
    pub error: Option<String>,
}

const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const FIRST_CHECK: Duration = Duration::from_secs(5 * 60);

pub struct Updater {
    get_config: Arc<dyn Fn() -> Config + Send + Sync>,
    is_busy: Arc<dyn Fn() -> bool + Send + Sync>,
    http: reqwest::Client,
    api: String,
    data_dir: PathBuf,
    status: Mutex<UpdaterStatus>,
    info: Mutex<Option<UpdateInfo>>,
    cancel: Mutex<Option<CancellationToken>>,
}

impl Updater {
    pub fn new(
        get_config: Arc<dyn Fn() -> Config + Send + Sync>,
        is_busy: Arc<dyn Fn() -> bool + Send + Sync>,
        http: reqwest::Client,
        data_dir: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Updater {
            get_config,
            is_busy,
            http,
            api: "https://api.github.com".into(),
            data_dir,
            status: Mutex::new(UpdaterStatus {
                current: VERSION.into(),
                checked_at: None,
                latest: None,
                available: false,
                state: UpdaterState::Inactivo,
                error: None,
            }),
            info: Mutex::new(None),
            cancel: Mutex::new(None),
        })
    }

    pub fn status(&self) -> UpdaterStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn start(self: &Arc<Self>) {
        let cancel = CancellationToken::new();
        *self.cancel.lock().unwrap() = Some(cancel.clone());
        let me = self.clone();
        tokio::spawn(async move {
            let mut wait = FIRST_CHECK;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = cancel.cancelled() => return,
                }
                wait = CHECK_EVERY;
                me.check().await;
                let cfg = (me.get_config)();
                if me.status().available && cfg.updates.auto && in_window(Local::now().hour(), &cfg) && !(me.is_busy)()
                {
                    // install() ya deja el error en el estado y en el registro
                    let _ = me.install().await;
                }
            }
        });
    }

    pub fn stop(&self) {
        if let Some(c) = self.cancel.lock().unwrap().take() {
            c.cancel();
        }
    }

    pub async fn check(&self) -> UpdaterStatus {
        self.status.lock().unwrap().state = UpdaterState::Buscando;
        let result: Result<Option<UpdateInfo>, String> = async {
            let res = self
                .http
                .get(format!("{}/repos/{REPO}/releases/latest", self.api))
                .header("accept", "application/vnd.github+json")
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|e| describe_http_error(&e))?;
            if res.status().as_u16() == 404 {
                return Ok(None);
            }
            if !res.status().is_success() {
                return Err(format!("GitHub respondió {}", res.status().as_u16()));
            }
            let body: Value = serde_json::from_str(&res.text().await.map_err(|e| describe_http_error(&e))?)
                .map_err(|_| "Respuesta de GitHub no válida".to_string())?;
            parse_release(&body).map(Some)
        }
        .await;
        match result {
            Ok(info) => self.set_checked(info),
            Err(e) => {
                {
                    let mut s = self.status.lock().unwrap();
                    s.state = UpdaterState::Error;
                    s.error = Some(e.clone());
                }
                log::warn(Source::Actualizacion, format!("No se pudo buscar actualizaciones: {e}"));
            }
        }
        self.status()
    }

    fn set_checked(&self, info: Option<UpdateInfo>) {
        let available = info.as_ref().is_some_and(|i| compare_versions(&i.version, VERSION) > 0);
        {
            let mut s = self.status.lock().unwrap();
            s.checked_at = Some(now_iso());
            s.latest = info.as_ref().map(|i| i.version.clone());
            s.available = available;
            s.state = UpdaterState::Inactivo;
            s.error = None;
        }
        if available && let Some(i) = &info {
            log::info(Source::Actualizacion, format!("Hay una versión nueva: {}", i.version));
        }
        *self.info.lock().unwrap() = info;
    }

    /// Descarga, verifica y lanza el instalador. El servicio se reinicia solo al terminar.
    pub async fn install(&self) -> Result<(), String> {
        if !cfg!(windows) {
            return Err("Solo se puede instalar en Windows".into());
        }
        let info = match (self.info.lock().unwrap().clone(), self.status().available) {
            (Some(i), true) => i,
            _ => return Err("No hay ninguna versión nueva".into()),
        };
        let result = async {
            self.status.lock().unwrap().state = UpdaterState::Descargando;
            let dir = self.data_dir.join("updates");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let sums = String::from_utf8_lossy(&self.download(&info.sums.url).await?).into_owned();
            let expected = find_sum(&sums, &info.installer.name)
                .ok_or_else(|| format!("{} no aparece en SHA256SUMS.txt", info.installer.name))?;
            let exe = self.download(&info.installer.url).await?;
            if hex(&Sha256::digest(&exe)) != expected {
                return Err("La suma SHA-256 del instalador no coincide: descarga descartada".to_string());
            }
            let file = dir.join(&info.installer.name);
            std::fs::write(&file, &exe).map_err(|e| e.to_string())?;

            self.status.lock().unwrap().state = UpdaterState::Instalando;
            log::info(Source::Actualizacion, format!("Instalando la versión {}", info.version));
            launch_installer(&file, &dir.join(format!("install-{}.log", info.version))).await
        }
        .await;
        if let Err(e) = &result {
            {
                let mut s = self.status.lock().unwrap();
                s.state = UpdaterState::Error;
                s.error = Some(e.clone());
            }
            log::error(Source::Actualizacion, format!("Actualización a {} fallida: {e}", info.version));
        }
        result
    }

    async fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        let res = self
            .http
            .get(url)
            .header("accept", "application/octet-stream")
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .map_err(|e| format!("Descarga de {url}: {}", describe_http_error(&e)))?;
        if !res.status().is_success() {
            return Err(format!("Descarga de {url}: {}", res.status().as_u16()));
        }
        res.bytes().await.map(|b| b.to_vec()).map_err(|e| format!("Descarga de {url}: {}", describe_http_error(&e)))
    }
}

pub fn parse_release(v: &Value) -> Result<UpdateInfo, String> {
    let (Some(tag), Some(assets)) =
        (v.get("tag_name").and_then(Value::as_str), v.get("assets").and_then(Value::as_array))
    else {
        return Err("Respuesta de GitHub no válida".into());
    };
    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    let pick = |name: String| {
        assets
            .iter()
            .find(|a| a.get("name").and_then(Value::as_str) == Some(name.as_str()))
            .and_then(|a| a.get("browser_download_url").and_then(Value::as_str))
            .map(|url| Asset { name: name.clone(), url: url.to_string() })
            .ok_or_else(|| format!("La versión {version} no incluye {name}"))
    };
    Ok(UpdateInfo {
        installer: pick(format!("tpv-print-service-{version}-setup.exe"))?,
        sums: pick("SHA256SUMS.txt".into())?,
        notes_url: v.get("html_url").and_then(Value::as_str).unwrap_or_default().to_string(),
        version,
    })
}

/// Busca la suma de `file` en un SHA256SUMS.txt (`<suma>  <fichero>` o `<suma> *<fichero>`).
pub fn find_sum(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let line = line.trim();
        let (sum, rest) = line.split_once(char::is_whitespace)?;
        let name = rest.trim_start();
        let name = name.strip_prefix('*').unwrap_or(name);
        (sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()) && name == file).then(|| sum.to_lowercase())
    })
}

/// Compara x.y.z numéricamente. Una versión con sufijo (-beta) es menor que la misma sin él.
pub fn compare_versions(a: &str, b: &str) -> i32 {
    fn parse(v: &str) -> (Vec<i64>, Option<&str>) {
        let mut parts = v.split('-');
        let core = parts.next().unwrap_or_default();
        (core.split('.').map(parse_int).collect(), parts.next())
    }
    /// `parseInt(n, 10) || 0`
    fn parse_int(s: &str) -> i64 {
        let digits: String = s.trim_start().chars().take_while(char::is_ascii_digit).collect();
        digits.parse().unwrap_or(0)
    }
    let (x, xp) = parse(a);
    let (y, yp) = parse(b);
    for i in 0..3 {
        let d = x.get(i).copied().unwrap_or(0) - y.get(i).copied().unwrap_or(0);
        if d != 0 {
            return d.signum() as i32;
        }
    }
    match (xp, yp) {
        (a, b) if a == b => 0,
        (None, _) => 1,
        (_, None) => -1,
        (Some(a), Some(b)) => {
            if a < b {
                -1
            } else {
                1
            }
        }
    }
}

pub fn in_window(hour: u32, cfg: &Config) -> bool {
    let (s, e) = (cfg.updates.window_start, cfg.updates.window_end);
    if s <= e { hour >= s && hour < e } else { hour >= s || hour < e }
}

const TASK: &str = "TPVPrintServiceUpdate";

async fn launch_installer(file: &Path, log_file: &Path) -> Result<(), String> {
    let tr = format!("\"{}\" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LOG=\"{}\"", file.display(), log_file.display());
    if tr.encode_utf16().count() > 261 {
        return Err("La ruta del instalador es demasiado larga para schtasks".into());
    }
    let t = Duration::from_secs(30);
    run_hidden(
        "schtasks.exe",
        &["/Create", "/F", "/TN", TASK, "/SC", "ONCE", "/ST", "00:00", "/RU", "SYSTEM", "/RL", "HIGHEST", "/TR", &tr],
        t,
    )
    .await?;
    run_hidden("schtasks.exe", &["/Run", "/TN", TASK], t).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Updates;
    use serde_json::json;

    #[test]
    fn compara_versiones() {
        assert_eq!(compare_versions("0.2.0", "0.1.9"), 1);
        assert_eq!(compare_versions("0.10.0", "0.9.0"), 1);
        assert_eq!(compare_versions("1.0.0", "1.0.0"), 0);
        assert_eq!(compare_versions("1.0.0-beta", "1.0.0"), -1);
        assert_eq!(compare_versions("0.4.0", "0.3.0"), 1);
    }

    #[test]
    fn lee_la_suma_del_instalador() {
        let h = "a".repeat(64);
        let sums = format!("{}  otro.exe\n{h}  tpv-print-service-0.2.0-setup.exe\n", "b".repeat(64));
        assert_eq!(find_sum(&sums, "tpv-print-service-0.2.0-setup.exe"), Some(h.clone()));
        assert_eq!(find_sum(&format!("{h} *x.exe"), "x.exe"), Some(h));
        assert_eq!(find_sum("", "x"), None);
    }

    #[test]
    fn exige_el_instalador_y_las_sumas() {
        let assets = json!([
            { "name": "tpv-print-service-0.2.0-setup.exe", "browser_download_url": "https://x/setup.exe" },
            { "name": "SHA256SUMS.txt", "browser_download_url": "https://x/sums" }
        ]);
        assert_eq!(
            parse_release(&json!({ "tag_name": "v0.2.0", "assets": assets })).unwrap().installer.url,
            "https://x/setup.exe"
        );
        let only_sums = json!([assets[1]]);
        assert!(
            parse_release(&json!({ "tag_name": "v0.2.0", "assets": only_sums })).unwrap_err().contains("no incluye")
        );
    }

    #[test]
    fn franja_horaria_tambien_cruzando_la_medianoche() {
        let cfg =
            |s, e| Config { updates: Updates { auto: true, window_start: s, window_end: e }, ..Config::default() };
        assert_eq!([3, 4, 5, 6].map(|h| in_window(h, &cfg(4, 6))), [false, true, true, false]);
        assert_eq!([22, 23, 0, 1, 2].map(|h| in_window(h, &cfg(23, 2))), [false, true, true, true, false]);
    }
}
