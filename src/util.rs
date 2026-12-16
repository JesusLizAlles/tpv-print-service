//! Utilidades compartidas: fechas, nombre del equipo, ficheros atómicos y conversiones con la
//! misma semántica que tenía la versión en JavaScript (`Number(x)`, `String(x)`…), para que el
//! agente acepte exactamente los mismos datos que antes.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Local, SecondsFormat, Utc};
use serde_json::Value;

/// Fecha en ISO 8601 con milisegundos y `Z`, como `Date.prototype.toISOString`.
pub fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn now_iso() -> String {
    iso(Utc::now())
}

pub fn parse_iso(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.with_timezone(&Utc))
}

/// Hora local en el formato de `toLocaleString('es-ES')`: `16/12/2026, 9:05:03`.
pub fn local_es(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%-d/%-m/%Y, %-H:%M:%S").to_string()
}

pub fn hostname() -> String {
    gethostname::gethostname().to_string_lossy().into_owned()
}

pub fn platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}

pub fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

/// Recorta a `max` caracteres (no bytes).
pub fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// `String.prototype.trim`: además de los espacios Unicode quita el BOM.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// `Number.isInteger(v)` para un valor JSON: entero, o decimal sin parte fraccionaria.
pub fn json_int(v: &Value) -> Option<i64> {
    let n = v.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    let f = n.as_f64()?;
    (f.fract() == 0.0 && f.abs() < 9.0e15).then_some(f as i64)
}

/// `Number(s)` de JavaScript para una cadena.
pub fn js_number(s: &str) -> f64 {
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(digits) = t.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |acc, c| acc * radix as f64 + c.to_digit(radix).unwrap() as f64);
        }
    }
    // Solo la sintaxis decimal de JavaScript: Rust aceptaría además "inf" o "nan".
    if !t.chars().all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E')) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number(v)` de JavaScript para un valor JSON (ausente = `undefined` = NaN).
pub fn js_number_value(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_number(s),
        Some(Value::Array(a)) => match a.as_slice() {
            [] => 0.0,
            [one] => js_number(&js_string(one)),
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `String(v)` de JavaScript para un valor JSON.
pub fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.fract() == 0.0 && f.abs() < 1e21 { format!("{f:.0}") } else { f.to_string() }
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(a) => {
            a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(",")
        }
        Value::Object(_) => "[object Object]".into(),
    }
}

/// Escribe un fichero de forma atómica (temporal y renombrado). En Unix lo deja con permisos 600:
/// lleva el token del agente o la clave TLS.
pub fn write_atomic(file: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = file.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    write_private(&tmp, data)?;
    std::fs::rename(&tmp, file)
}

pub fn write_private(file: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    let mut f = opts.open(file)?;
    f.write_all(data)
}

/// Ejecuta un programa sin ventana y con tiempo máximo. Devuelve la salida estándar o un error
/// con la de error (como `execFile` con `windowsHide`).
pub async fn run_hidden(program: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).kill_on_drop(true).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let label = format!("{program} {}", args.first().copied().unwrap_or_default());
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| format!("{label}: tiempo agotado"))?
        .map_err(|e| format!("{label}: {e}"))?;
    let stdout = decode_console(&out.stdout);
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = decode_console(&out.stderr);
        let msg = if stderr.trim().is_empty() { stdout.trim().to_string() } else { stderr.trim().to_string() };
        Err(format!("{label}: {}", if msg.is_empty() { out.status.to_string() } else { msg }))
    }
}

/// Las herramientas de Windows escriben en la página de códigos de la consola; para los mensajes
/// basta con no fallar si no es UTF-8.
fn decode_console(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn number_como_javascript() {
        assert_eq!(js_number("3"), 3.0);
        assert_eq!(js_number(" 2.7 "), 2.7);
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("1e2"), 100.0);
        assert!(js_number("abc").is_nan());
        assert!(js_number("inf").is_nan());
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
        assert_eq!(js_number_value(Some(&json!(null))), 0.0);
        assert!(js_number_value(None).is_nan());
        assert_eq!(js_number_value(Some(&json!("30"))), 30.0);
    }

    #[test]
    fn string_como_javascript() {
        assert_eq!(js_string(&json!(5)), "5");
        assert_eq!(js_string(&json!(5.5)), "5.5");
        assert_eq!(js_string(&json!(null)), "null");
        assert_eq!(js_string(&json!([1, null, "a"])), "1,,a");
        assert_eq!(js_string(&json!({"a": 1})), "[object Object]");
    }

    #[test]
    fn entero_como_number_is_integer() {
        assert_eq!(json_int(&json!(3000)), Some(3000));
        assert_eq!(json_int(&json!(3000.0)), Some(3000));
        assert_eq!(json_int(&json!(3000.5)), None);
        assert_eq!(json_int(&json!("3000")), None);
    }
}
