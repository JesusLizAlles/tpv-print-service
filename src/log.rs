//! Registro del agente. Las últimas 300 líneas quedan en memoria para la pantalla de actividad del
//! panel, y cada línea se escribe:
//! - como servicio de Windows: en `%ProgramData%\TPVPrint\logs\agent.log`, en UTF-8, rotando a los
//!   5 MB (`agent.1.log` … `agent.3.log`);
//! - en una consola o en Linux/macOS: en la salida estándar.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;

use crate::util::now_iso;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Local,
    Cola,
    Agente,
    Actualizacion,
    Sistema,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Local => "local",
            Source::Cola => "cola",
            Source::Agente => "agente",
            Source::Actualizacion => "actualizacion",
            Source::Sistema => "sistema",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ActivityEntry {
    pub at: String,
    pub level: Level,
    pub source: Source,
    pub message: String,
}

const MAX: usize = 300;
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const KEEP_FILES: u32 = 3;

struct Logger {
    ring: VecDeque<ActivityEntry>,
    file: Option<PathBuf>,
}

fn logger() -> &'static Mutex<Logger> {
    static L: OnceLock<Mutex<Logger>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(Logger { ring: VecDeque::with_capacity(MAX), file: None }))
}

pub fn log_file(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join("agent.log")
}

/// A partir de aquí el registro va a `logs\agent.log` en lugar de la salida estándar.
pub fn to_file(data_dir: &Path) {
    logger().lock().unwrap().file = Some(log_file(data_dir));
}

pub fn log(level: Level, source: Source, message: impl Into<String>) {
    let entry = ActivityEntry { at: now_iso(), level, source, message: message.into() };
    let line =
        format!("{} {:<5} [{}] {}", entry.at, format!("{level:?}").to_uppercase(), source.as_str(), entry.message);
    let mut l = logger().lock().unwrap();
    l.ring.push_back(entry);
    if l.ring.len() > MAX {
        l.ring.pop_front();
    }
    match &l.file {
        Some(file) => write_file(file, &line),
        None if level == Level::Error => eprintln!("{line}"),
        None => println!("{line}"),
    }
}

pub fn info(source: Source, message: impl Into<String>) {
    log(Level::Info, source, message)
}

pub fn warn(source: Source, message: impl Into<String>) {
    log(Level::Warn, source, message)
}

pub fn error(source: Source, message: impl Into<String>) {
    log(Level::Error, source, message)
}

/// La más reciente primero.
pub fn recent_activity(limit: usize) -> Vec<ActivityEntry> {
    logger().lock().unwrap().ring.iter().rev().take(limit).cloned().collect()
}

fn write_file(file: &Path, line: &str) {
    let result = (|| -> std::io::Result<()> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if std::fs::metadata(file).map(|m| m.len()).unwrap_or(0) > MAX_FILE_BYTES {
            rotate(file)?;
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(file)?;
        f.write_all(format!("{line}\r\n").as_bytes())
    })();
    if let Err(e) = result {
        // Sin registro en disco el agente sigue funcionando.
        eprintln!("No se pudo escribir en {}: {e}", file.display());
    }
}

fn rotate(file: &Path) -> std::io::Result<()> {
    let base = file.with_extension("");
    let numbered = |i: u32| PathBuf::from(format!("{}.{i}.log", base.display()));
    let _ = std::fs::remove_file(numbered(KEEP_FILES));
    for i in (1..KEEP_FILES).rev() {
        if numbered(i).exists() {
            std::fs::rename(numbered(i), numbered(i + 1))?;
        }
    }
    std::fs::rename(file, numbered(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actividad_reciente_la_mas_nueva_primero() {
        info(Source::Sistema, "primera");
        warn(Source::Cola, "señal de prueba");
        let last = recent_activity(300).into_iter().find(|e| e.message == "señal de prueba").unwrap();
        assert_eq!((last.level, last.source), (Level::Warn, Source::Cola));
    }

    #[test]
    fn rota_a_los_5_mb() {
        let dir = std::env::temp_dir().join(format!("tpvprint-log-{}", uuid::Uuid::new_v4()));
        let file = log_file(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, vec![b'x'; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        write_file(&file, "señal de parada");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "señal de parada\r\n");
        assert!(dir.join("logs/agent.1.log").exists());
    }
}
