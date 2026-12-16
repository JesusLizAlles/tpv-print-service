//! Decide cómo llega cada trabajo a la impresora y lo envía. Trabajos a la misma impresora salen de
//! uno en uno y en orden; impresoras distintas trabajan en paralelo.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::job::{Connection, JobError};
use crate::util::hostname;
use crate::winprint::Printers;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Tcp { host: String, port: u16 },
    File { path: String },
    Spooler { printer: String },
}

const DEFAULT_RAW_PORT: u16 = 9100;

/// - `lan`, `tcp`, `ip`: "host" o "host:puerto" (9100 por defecto). Directo a la impresora, sin driver.
/// - `windows`: nombre de una impresora instalada en este Windows, por la cola de impresión.
/// - `file`, `usb`, `serial` (lo que hay hoy en la base de datos):
///   - `\\ESTE-PC\recurso`: se busca la impresora local compartida con ese nombre y se usa su
///     cola. Así funciona como servicio (LocalSystem), que no puede abrir recursos de red con las
///     credenciales del usuario. Si no se encuentra, se escribe en la ruta como antes.
///   - `COM3`: puerto serie.
///   - cualquier otra ruta: se escribe tal cual.
pub async fn resolve_target(conn: &Connection, printers: &Arc<Printers>) -> Result<Target, JobError> {
    let params = conn.params.as_str();
    if params.is_empty() {
        return Err(JobError::bad_request("La conexión de la impresora no tiene parámetros"));
    }
    match conn.kind.as_str() {
        "lan" | "tcp" | "ip" => {
            let (host, port) = parse_host_port(params, DEFAULT_RAW_PORT)?;
            Ok(Target::Tcp { host, port })
        }
        "windows" => Ok(Target::Spooler { printer: params.to_string() }),
        "file" | "usb" | "serial" => {
            if is_com_port(params) {
                return Ok(Target::File { path: format!("\\\\.\\{}", params.to_uppercase()) });
            }
            if cfg!(windows)
                && let Some((host, share)) = parse_unc(params)
                && is_this_machine(&host)
                && let Some(printer) = printers.find_by_share(&share).await
            {
                return Ok(Target::Spooler { printer });
            }
            Ok(Target::File { path: params.to_string() })
        }
        other => Err(JobError::bad_request(format!("Tipo de conexión desconocido: {other}"))),
    }
}

pub fn describe_target(t: &Target) -> String {
    match t {
        Target::Tcp { host, port } => format!("{host}:{port}"),
        Target::File { path } => path.clone(),
        Target::Spooler { printer } => format!("impresora de Windows «{printer}»"),
    }
}

/// Colas por impresora: quien llega antes imprime antes.
#[derive(Default)]
pub struct SerialQueues {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SerialQueues {
    /// Ejecuta `fut` cuando haya terminado el trabajo anterior para la misma clave. El turno se
    /// coge al empezar a esperar, y los turnos se respetan por orden de llegada.
    pub fn run<T, F>(&self, key: &str, fut: F) -> impl Future<Output = T> + use<'_, T, F>
    where
        F: Future<Output = T>,
    {
        let lock = self.locks.lock().unwrap().entry(key.to_string()).or_default().clone();
        let key = key.to_string();
        async move {
            let out = {
                let _turn = lock.lock().await;
                fut.await
            };
            let mut locks = self.locks.lock().unwrap();
            // Nadie más esperando: la entrada se borra (la clave viene de la petición).
            if Arc::strong_count(&lock) == 2 {
                locks.remove(&key);
            }
            out
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.locks.lock().unwrap().len()
    }
}

pub async fn send(target: &Target, data: Arc<Vec<u8>>) -> Result<(), JobError> {
    match target {
        Target::Tcp { host, port } => send_tcp(host, *port, &data).await,
        Target::File { path } => send_file(path.clone(), data).await,
        Target::Spooler { printer } => crate::winprint::print_raw(printer.clone(), data).await,
    }
}

const TCP_TIMEOUT: Duration = Duration::from_secs(10);

/// Conecta, envía, cierra su lado y espera a que la impresora cierre el suyo (como `socket.end()`
/// y el evento `close` de Node). Diez segundos sin actividad es un error.
async fn send_tcp(host: &str, port: u16, data: &[u8]) -> Result<(), JobError> {
    let fail = |msg: &str| JobError::failed(format!("{host}:{port}: {msg}"));
    let timeout_msg = "la impresora no responde (tiempo agotado)";
    let addrs: Vec<_> = match tokio::time::timeout(TCP_TIMEOUT, tokio::net::lookup_host((host, port))).await {
        Err(_) => return Err(fail(timeout_msg)),
        Ok(Err(_)) => return Err(fail("no se encuentra ese nombre de equipo")),
        Ok(Ok(a)) => a.collect(),
    };
    let mut last_err = None;
    let mut stream = None;
    for addr in addrs {
        match tokio::time::timeout(TCP_TIMEOUT, TcpStream::connect(addr)).await {
            Err(_) => return Err(fail(timeout_msg)),
            Ok(Ok(s)) => {
                stream = Some(s);
                break;
            }
            Ok(Err(e)) => last_err = Some(e),
        }
    }
    let Some(mut stream) = stream else {
        return Err(fail(
            &last_err.map_or_else(|| "no se encuentra ese nombre de equipo".into(), |e| tcp_error_message(&e)),
        ));
    };
    let io = |e: std::io::Error| fail(&tcp_error_message(&e));
    tokio::time::timeout(TCP_TIMEOUT, stream.write_all(data)).await.map_err(|_| fail(timeout_msg))?.map_err(io)?;
    tokio::time::timeout(TCP_TIMEOUT, stream.shutdown()).await.map_err(|_| fail(timeout_msg))?.map_err(io)?;
    let mut sink = [0u8; 512];
    loop {
        match tokio::time::timeout(TCP_TIMEOUT, stream.read(&mut sink)).await {
            Err(_) => return Err(fail(timeout_msg)),
            Ok(Ok(0)) => return Ok(()),
            Ok(Ok(_)) => continue, // algunas impresoras contestan con su estado: se descarta
            Ok(Err(e)) => return Err(io(e)),
        }
    }
}

fn tcp_error_message(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        ConnectionRefused => "conexión rechazada (¿puerto correcto?)".into(),
        HostUnreachable | NetworkUnreachable => "no se llega a la impresora (¿encendida y en la red?)".into(),
        _ => e.to_string(),
    }
}

async fn send_file(path: String, data: Arc<Vec<u8>>) -> Result<(), JobError> {
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let write = || -> std::io::Result<()> {
            let mut f =
                std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(PathBuf::from(&path))?;
            f.write_all(&data)?;
            f.flush()
        };
        write().map_err(|e| JobError::failed(format!("No se pudo escribir en {path}: {e}")))
    })
    .await
    .map_err(|e| JobError::failed(e.to_string()))?
}

fn is_com_port(v: &str) -> bool {
    v.len() > 3 && v[..3].eq_ignore_ascii_case("com") && v[3..].bytes().all(|b| b.is_ascii_digit())
}

/// `host`, `host:puerto`, `[ipv6]` o `[ipv6]:puerto`.
pub fn parse_host_port(value: &str, default_port: u16) -> Result<(String, u16), JobError> {
    let v = value.trim();
    let invalid = || JobError::bad_request(format!("Dirección de impresora no válida: {value}"));
    let (host, port) = if let Some(rest) = v.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(invalid)?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return Err(invalid()),
        };
        (host, port)
    } else {
        match v.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (v, None),
        }
    };
    if host.is_empty() || (!v.starts_with('[') && host.contains(':')) {
        return Err(invalid());
    }
    let port = match port {
        None => default_port,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => match p.parse::<u32>() {
            Ok(n) if (1..=65535).contains(&n) => n as u16,
            _ => return Err(JobError::bad_request(format!("Puerto no válido: {value}"))),
        },
        Some(_) => return Err(invalid()),
    };
    Ok((host.to_string(), port))
}

/// `\\EQUIPO\recurso` (con o sin barra final).
pub fn parse_unc(value: &str) -> Option<(String, String)> {
    let rest = value.trim().strip_prefix("\\\\")?;
    let rest = rest.strip_suffix('\\').unwrap_or(rest);
    let (host, share) = rest.split_once('\\')?;
    (!host.is_empty() && !share.is_empty() && !share.contains('\\')).then(|| (host.to_string(), share.to_string()))
}

fn is_this_machine(host: &str) -> bool {
    let h = host.to_lowercase();
    if h == "localhost" || h == "127.0.0.1" || h == "." {
        return true;
    }
    [hostname(), std::env::var("COMPUTERNAME").unwrap_or_default()]
        .into_iter()
        .map(|n| n.to_lowercase())
        .filter(|n| !n.is_empty())
        .any(|n| n == h || n.split('.').next() == Some(h.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(kind: &str, params: &str) -> Connection {
        Connection { kind: kind.into(), params: params.into() }
    }

    #[tokio::test]
    async fn resuelve_los_tipos_de_conexion() {
        let p = Arc::new(Printers::default());
        assert_eq!(
            resolve_target(&conn("lan", "192.168.1.50"), &p).await.unwrap(),
            Target::Tcp { host: "192.168.1.50".into(), port: 9100 }
        );
        assert_eq!(
            resolve_target(&conn("ip", "192.168.1.50:9101"), &p).await.unwrap(),
            Target::Tcp { host: "192.168.1.50".into(), port: 9101 }
        );
        assert_eq!(
            resolve_target(&conn("file", "com3"), &p).await.unwrap(),
            Target::File { path: "\\\\.\\COM3".into() }
        );
        assert_eq!(
            resolve_target(&conn("windows", "EPSON TM-T20"), &p).await.unwrap(),
            Target::Spooler { printer: "EPSON TM-T20".into() }
        );
        if !cfg!(windows) {
            assert_eq!(
                resolve_target(&conn("file", "\\\\PC\\tickets"), &p).await.unwrap(),
                Target::File { path: "\\\\PC\\tickets".into() }
            );
        }
        assert!(resolve_target(&conn("lan", ""), &p).await.unwrap_err().message.contains("parámetros"));
        assert!(resolve_target(&conn("bluetooth", "x"), &p).await.unwrap_err().message.contains("desconocido"));
    }

    #[test]
    fn host_y_puerto() {
        assert_eq!(parse_host_port("10.0.0.1", 9100).unwrap(), ("10.0.0.1".into(), 9100));
        assert_eq!(parse_host_port("[::1]:9200", 9100).unwrap(), ("::1".into(), 9200));
        assert!(parse_host_port("10.0.0.1:99999", 9100).unwrap_err().message.contains("Puerto"));
        assert!(parse_host_port("a:b:c", 9100).unwrap_err().message.contains("no válida"));
        assert!(parse_host_port(":9100", 9100).is_err());
    }

    #[test]
    fn rutas_compartidas() {
        assert_eq!(parse_unc("\\\\TPV-COCINA\\cocina2"), Some(("TPV-COCINA".into(), "cocina2".into())));
        assert_eq!(parse_unc("\\\\TPV-COCINA\\cocina2\\"), Some(("TPV-COCINA".into(), "cocina2".into())));
        assert_eq!(parse_unc("C:\\tmp\\x"), None);
        assert_eq!(parse_unc("\\\\a\\b\\c"), None);
    }

    #[tokio::test]
    async fn envia_por_tcp_y_espera_al_cierre() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            buf
        });
        send(&Target::Tcp { host: "127.0.0.1".into(), port }, Arc::new(b"ticket".to_vec())).await.unwrap();
        assert_eq!(server.await.unwrap(), b"ticket");
    }

    #[tokio::test]
    async fn explica_una_conexion_rechazada() {
        let e = send(&Target::Tcp { host: "127.0.0.1".into(), port: 1 }, Arc::new(vec![1])).await.unwrap_err();
        assert!(e.message.contains("rechazada"), "{}", e.message);
    }

    #[tokio::test]
    async fn escribe_en_un_fichero() {
        let file = std::env::temp_dir().join(format!("tpvprint-{}.bin", uuid::Uuid::new_v4()));
        send(&Target::File { path: file.to_string_lossy().into() }, Arc::new(vec![1, 2, 3])).await.unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), [1, 2, 3]);
    }

    #[tokio::test]
    async fn mantiene_el_orden_por_clave() {
        let q = SerialQueues::default();
        let order = Mutex::new(Vec::new());
        let slow = q.run("a", async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            order.lock().unwrap().push("a1");
        });
        let fast = q.run("a", async { order.lock().unwrap().push("a2") });
        let other = q.run("b", async { order.lock().unwrap().push("b1") });
        tokio::join!(slow, fast, other);
        assert_eq!(*order.lock().unwrap(), ["b1", "a1", "a2"]);
        assert_eq!(q.len(), 0);
    }

    #[tokio::test]
    async fn un_fallo_no_bloquea_la_cola() {
        let q = SerialQueues::default();
        assert!(q.run("c", async { Err::<(), _>("x") }).await.is_err());
        assert_eq!(q.run("c", async { "ok" }).await, "ok");
    }
}
