//! API local en `https://127.0.0.1:<puerto>`:
//!   `POST /`         imprime un trabajo `{ connection, lines, action }`: lo que llama la web del TPV
//!   `GET  /health`   estado y versión, para que el TPV sepa si el agente está instalado
//!   `GET  /admin`    panel de configuración (solo desde este equipo)
//!   `/api/admin/*`   API del panel (solo desde este equipo y desde el propio panel)

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use crate::agent::{QueueAgent, pair_agent};
use crate::config::{ConfigStore, sanitize_config, valid_port};
use crate::escpos::Codepage;
use crate::escpos::decoder::decode_escpos;
use crate::history::{JobHistory, JobRecord, JobSource, summarize};
use crate::job::{JobError, PrintJob, parse_job};
use crate::log::{self, Source, recent_activity};
use crate::printer::{PrintOptions, PrintResult};
use crate::tls::{TlsFiles, tls_status};
use crate::updater::Updater;
use crate::util::{hex, hostname, js_number_value, local_es, platform};
use crate::version::{PRODUCT, VERSION};
use crate::winprint::Printers;

const ADMIN_HTML: &str = include_str!("admin/index.html");
const MAX_BODY: usize = 4 * 1024 * 1024;
const HEX_LIMIT: usize = 64 * 1024;

pub type PrintHandler = Arc<
    dyn Fn(PrintJob, PrintOptions) -> Pin<Box<dyn Future<Output = Result<PrintResult, JobError>> + Send>> + Send + Sync,
>;

pub struct ServerCtx {
    pub config: Arc<ConfigStore>,
    pub print: PrintHandler,
    pub agent: Arc<QueueAgent>,
    pub updater: Arc<Updater>,
    pub tls: TlsFiles,
    pub history: Arc<JobHistory>,
    pub printers: Arc<Printers>,
    pub data_dir: PathBuf,
    pub http: reqwest::Client,
    /// Vuelve a abrir la API local, p. ej. tras cambiar el puerto
    pub request_restart: Arc<dyn Fn(String) + Send + Sync>,
}

/// Atiende conexiones hasta que se cancela `shutdown`.
pub async fn serve(listener: TcpListener, tls: Option<TlsAcceptor>, ctx: Arc<ServerCtx>, shutdown: CancellationToken) {
    let proto: &'static str = if tls.is_some() { "https" } else { "http" };
    loop {
        let (stream, remote) = tokio::select! {
            _ = shutdown.cancelled() => return,
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    // p. ej. sin descriptores libres: se espera un poco en lugar de girar en vacío
                    log::warn(Source::Sistema, format!("Error al aceptar una conexión: {e}"));
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
        };
        // Respuestas pequeñas: sin esperar a juntar más datos (Nagle), como hace Node por defecto.
        let _ = stream.set_nodelay(true);
        let ctx = ctx.clone();
        let tls = tls.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| {
                let ctx = ctx.clone();
                async move { Ok::<_, Infallible>(handle(&ctx, req, remote, proto).await) }
            });
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder.timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(30));
            let serve = async {
                match tls {
                    Some(acceptor) => {
                        let Ok(Ok(stream)) =
                            tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await
                        else {
                            return;
                        };
                        let _ = builder.serve_connection(TokioIo::new(stream), service).await;
                    }
                    None => {
                        let _ = builder.serve_connection(TokioIo::new(stream), service).await;
                    }
                }
            };
            tokio::select! {
                _ = serve => {}
                _ = shutdown.cancelled() => {}
            }
        });
    }
}

/// Cabeceras que se van acumulando (CORS) antes de la respuesta.
#[derive(Default)]
struct Reply {
    headers: HeaderMap,
}

impl Reply {
    fn set(&mut self, name: &'static str, value: &str) {
        if let Ok(v) = HeaderValue::from_str(value) {
            self.headers.insert(HeaderName::from_static(name), v);
        }
    }

    fn build(mut self, status: u16, content_type: Option<&str>, body: Bytes) -> Response<Full<Bytes>> {
        if let Some(ct) = content_type {
            self.set("content-type", ct);
        }
        self.set("cache-control", "no-store");
        let mut res = Response::new(Full::new(body));
        *res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        *res.headers_mut() = self.headers;
        res
    }

    fn json(self, status: u16, body: &Value) -> Response<Full<Bytes>> {
        self.build(status, Some("application/json; charset=utf-8"), Bytes::from(body.to_string()))
    }

    fn empty(self, status: u16) -> Response<Full<Bytes>> {
        self.build(status, None, Bytes::new())
    }
}

fn error_json(status: u16, message: &str) -> Response<Full<Bytes>> {
    Reply::default().json(status, &json!({ "ok": false, "error": message }))
}

async fn handle(ctx: &ServerCtx, req: Request<Incoming>, remote: SocketAddr, proto: &str) -> Response<Full<Bytes>> {
    let raw_path = req.uri().path();
    let path = match raw_path.trim_end_matches('/') {
        "" => "/".to_string(),
        p => p.to_string(),
    };
    let cfg = ctx.config.get();

    // --- API pública (la usa la web del TPV desde su propio dominio) ---
    if path == "/" || path == "/health" {
        let mut reply = Reply::default();
        if !apply_cors(&cfg.allowed_origins, req.headers(), &mut reply) {
            return error_json(403, "Origen no permitido");
        }
        if req.method() == Method::OPTIONS {
            return reply.empty(204);
        }
        if path == "/health" && req.method() == Method::GET {
            return reply.json(200, &health(ctx));
        }
        if path == "/" && req.method() == Method::POST {
            return print_from_request(ctx, req, reply).await;
        }
        if path == "/" && req.method() == Method::GET && is_loopback(remote.ip()) {
            reply.set("location", "/admin");
            return reply.empty(302);
        }
        return reply.json(405, &json!({ "ok": false, "error": "Método no permitido" }));
    }

    // --- Panel: solo este equipo, y la API solo desde el propio panel ---
    if path == "/admin" || path.starts_with("/api/admin/") {
        if !is_loopback(remote.ip()) || !loopback_host(header(req.headers(), "host")) {
            return error_json(403, "El panel solo se abre desde este equipo, en https://127.0.0.1");
        }
        if path == "/admin" {
            if req.method() != Method::GET {
                return error_json(405, "Método no permitido");
            }
            let mut reply = Reply::default();
            reply.set("x-frame-options", "DENY");
            // img-src: las líneas url_image del TPV se ven como miniatura; blob: para descargar el PNG
            reply.set(
                "content-security-policy",
                "default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https: http:; frame-ancestors 'none'",
            );
            return reply.build(200, Some("text/html; charset=utf-8"), Bytes::from_static(ADMIN_HTML.as_bytes()));
        }
        if !same_origin(&req, proto) {
            return error_json(403, "Origen no permitido");
        }
        let route = path["/api/admin/".len()..].to_string();
        return match admin_api(ctx, req, &route).await {
            Ok(res) => res,
            Err(e) => error_json(e.status, &e.message),
        };
    }

    error_json(404, "No encontrado")
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

fn health(ctx: &ServerCtx) -> Value {
    let st = ctx.agent.status();
    json!({
        "ok": true,
        "name": PRODUCT,
        "version": VERSION,
        "simulating": ctx.config.get().is_simulating(Utc::now()),
        "queue": { "state": st.state, "tpv": st.tpv_name },
    })
}

async fn print_from_request(ctx: &ServerCtx, req: Request<Incoming>, reply: Reply) -> Response<Full<Bytes>> {
    let job = match read_json(req).await.and_then(|v| parse_job(&v)) {
        Ok(j) => j,
        Err(e) => {
            log::warn(Source::Local, format!("Petición rechazada: {}", e.message));
            return reply.json(e.status, &json!({ "ok": false, "error": e.message }));
        }
    };
    let action = job.action;
    match (ctx.print)(job, PrintOptions::from(JobSource::Web)).await {
        Ok(r) => {
            let what = if action == crate::job::Action::OpenCash { "Cajón abierto" } else { "Impreso" };
            if !r.simulated {
                log::info(Source::Local, format!("{what} en {} ({} ms)", r.target, r.ms));
            }
            reply.json(200, &json!({ "ok": true, "ms": r.ms, "simulated": r.simulated }))
        }
        Err(e) => {
            log::error(Source::Local, format!("No se pudo imprimir: {}", e.message));
            reply.json(e.status, &json!({ "ok": false, "error": e.message }))
        }
    }
}

fn ok_json(body: Value) -> Result<Response<Full<Bytes>>, JobError> {
    Ok(Reply::default().json(200, &body))
}

async fn admin_api(ctx: &ServerCtx, req: Request<Incoming>, route: &str) -> Result<Response<Full<Bytes>>, JobError> {
    let method = req.method().clone();
    if method == Method::GET {
        match route {
            "state" => return ok_json(admin_state(ctx)),
            "activity" => return ok_json(json!({ "entries": recent_activity(200) })),
            "jobs" => return ok_json(json!({ "jobs": ctx.history.list() })),
            "printers" => {
                let printers = ctx.printers.list(true).await.map_err(JobError::failed)?;
                return ok_json(json!({ "printers": *printers, "supported": cfg!(windows) }));
            }
            r if r.starts_with("jobs/") => {
                return match ctx.history.get(&r["jobs/".len()..]) {
                    Some(rec) => ok_json(job_detail(ctx, &rec)),
                    None => Err(JobError { message: "Ese trabajo ya no está en el historial".into(), status: 404 }),
                };
            }
            _ => {}
        }
    }
    if method != Method::POST {
        return Err(JobError { message: "Método no permitido".into(), status: 405 });
    }
    let body = read_json(req).await?;
    let get = |k: &str| body.get(k).filter(|v| !v.is_null());

    match route {
        "config" => {
            let cfg = ctx.config.get();
            let mut merged = cfg.to_value();
            for (from, to) in [("port", "port"), ("codepage", "codepage"), ("maxImageWidth", "maxImageWidth")] {
                if let Some(v) = get(from) {
                    merged[to] = v.clone();
                }
            }
            for (from, to) in [("autoUpdate", "auto"), ("windowStart", "windowStart"), ("windowEnd", "windowEnd")] {
                if let Some(v) = get(from) {
                    merged["updates"][to] = v.clone();
                }
            }
            let next = sanitize_config(&merged);
            if body.get("port").is_some_and(|p| !valid_port(p)) {
                return Err(JobError::bad_request("Puerto no válido (1-65535)"));
            }
            if body.get("codepage").is_some_and(|c| c.as_str().and_then(Codepage::from_name).is_none()) {
                return Err(JobError::bad_request("Página de códigos no válida"));
            }
            let restart = next.port != cfg.port;
            let port = next.port;
            ctx.config.save(next).map_err(|e| JobError::failed(format!("No se pudo guardar la configuración: {e}")))?;
            log::info(
                Source::Sistema,
                format!(
                    "Configuración guardada{}",
                    if restart { format!("; el agente se reinicia en el puerto {port}") } else { String::new() }
                ),
            );
            if restart {
                (ctx.request_restart)(format!("nuevo puerto {port}"));
            }
            ok_json(json!({ "ok": true, "restart": restart, "port": port }))
        }
        "pair" => {
            let (Some(server), Some(code)) =
                (body.get("server").and_then(Value::as_str), body.get("code").and_then(Value::as_str))
            else {
                return Err(JobError::bad_request("Faltan el servidor o el código"));
            };
            let code = code.trim();
            if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
                return Err(JobError::bad_request("El código tiene 6 dígitos"));
            }
            let link = pair_agent(&ctx.http, server, code).await.map_err(JobError::failed)?;
            let tpv = if link.tpv_name.is_empty() { link.tpv_id.clone() } else { link.tpv_name.clone() };
            let url = link.url.clone();
            let mut next = ctx.config.get();
            next.server = Some(link);
            ctx.config.save(next).map_err(|e| JobError::failed(format!("No se pudo guardar la vinculación: {e}")))?;
            log::info(Source::Agente, format!("Vinculado al TPV {tpv} en {url}"));
            ctx.agent.restart().await;
            ok_json(json!({ "ok": true, "tpv": tpv }))
        }
        "unpair" => {
            let mut next = ctx.config.get();
            next.server = None;
            ctx.config.save(next).map_err(|e| JobError::failed(format!("No se pudo guardar la configuración: {e}")))?;
            log::info(Source::Agente, "Agente desvinculado");
            ctx.agent.restart().await;
            ok_json(json!({ "ok": true }))
        }
        "test" => {
            let kind = body.get("kind").and_then(Value::as_str);
            let preview = kind == Some("preview");
            let connection = if preview {
                json!({ "type": "preview", "params": "" })
            } else {
                body.get("connection").cloned().unwrap_or(Value::Null)
            };
            let job = parse_job(&json!({
                "connection": connection,
                "action": if kind == Some("drawer") { "open_cash" } else { "print" },
                "lines": test_lines(),
            }))?;
            let source = if preview { JobSource::VistaPrevia } else { JobSource::Prueba };
            let r = (ctx.print)(job, PrintOptions { source, preview_only: preview }).await?;
            if !preview {
                let what = if kind == Some("drawer") { "de cajón" } else { "de impresión" };
                log::info(Source::Local, format!("Prueba {what} en {}", r.target));
            }
            ok_json(
                json!({ "ok": true, "target": r.target, "ms": r.ms, "simulated": r.simulated, "historyId": r.history_id }),
            )
        }
        "preview" => {
            // Un trabajo pegado a mano (el JSON que envía el TPV): se genera sin imprimir.
            let job = parse_job(body.get("job").unwrap_or(&Value::Null))?;
            let r = (ctx.print)(job, PrintOptions { source: JobSource::VistaPrevia, preview_only: true }).await?;
            ok_json(json!({ "ok": true, "historyId": r.history_id }))
        }
        "simulate" => {
            let minutes = js_number_value(body.get("minutes"));
            if ![0.0, 30.0, 120.0, 480.0].contains(&minutes) {
                return Err(JobError::bad_request("Duración no válida"));
            }
            let until = (minutes > 0.0).then(|| Utc::now() + chrono::Duration::minutes(minutes as i64));
            let mut next = ctx.config.get();
            next.simulate_until = until.map(crate::util::iso);
            ctx.config.save(next).map_err(|e| JobError::failed(format!("No se pudo guardar la configuración: {e}")))?;
            log::warn(
                Source::Sistema,
                match until {
                    Some(u) => format!("Modo simulación activado hasta {}: no se imprime nada", local_es(u)),
                    None => "Modo simulación desactivado".into(),
                },
            );
            ok_json(json!({ "ok": true, "simulateUntil": until.map(crate::util::iso) }))
        }
        "jobs/clear" => {
            ctx.history.clear();
            ok_json(json!({ "ok": true }))
        }
        "update/check" => ok_json(json!(ctx.updater.check().await)),
        "update/install" => {
            ctx.updater.install().await.map_err(JobError::failed)?;
            ok_json(json!({ "ok": true }))
        }
        _ => Err(JobError { message: "No encontrado".into(), status: 404 }),
    }
}

fn admin_state(ctx: &ServerCtx) -> Value {
    let cfg = ctx.config.get();
    let simulating = cfg.is_simulating(Utc::now());
    json!({
        "product": PRODUCT,
        "version": VERSION,
        "machine": hostname(),
        "platform": platform(),
        "dataDir": ctx.data_dir.display().to_string(),
        "config": {
            "port": cfg.port,
            "https": cfg.https,
            "listenHost": cfg.listen_host,
            "codepage": cfg.codepage,
            "maxImageWidth": cfg.max_image_width,
            "allowedOrigins": cfg.allowed_origins,
            "updates": cfg.updates,
            "simulateUntil": if simulating { cfg.simulate_until.clone() } else { None },
            "server": cfg.server.as_ref().map(|s| json!({ "url": s.url, "tpvId": s.tpv_id, "tpvName": s.tpv_name })),
        },
        "agent": ctx.agent.status(),
        "updater": ctx.updater.status(),
        "tls": tls_status(&ctx.tls),
    })
}

fn job_detail(ctx: &ServerCtx, rec: &JobRecord) -> Value {
    let mut v = json!(summarize(rec));
    let bytes = rec.bytes.as_deref().map(Vec::as_slice);
    v["paperWidth"] = json!(ctx.config.get().max_image_width);
    v["job"] = json!(rec.job);
    v["ops"] = json!(bytes.map(decode_escpos).unwrap_or_default());
    v["hex"] = json!(bytes.map(|b| hex(&b[..b.len().min(HEX_LIMIT)])).unwrap_or_default());
    v["hexTruncated"] = json!(bytes.is_some_and(|b| b.len() > HEX_LIMIT));
    v
}

fn test_lines() -> Value {
    let now = local_es(Utc::now());
    json!([
        { "type": "text", "content": format!("{PRODUCT}\n") },
        { "type": "text", "content": "Prueba de impresión\n\n" },
        { "type": "setJustification", "content": "left" },
        { "type": "text", "content": format!("Equipo:  {}\n", hostname()) },
        { "type": "text", "content": format!("Fecha:   {now}\n") },
        { "type": "text", "content": format!("Versión: {VERSION}\n\n") },
        { "type": "text", "content": "Acentos: áéíóú ÁÉÍÓÚ ñÑ ü ç\n" },
        { "type": "text", "content": "Símbolos: 12,50 € ¿? ¡! º ª\n" },
        { "type": "text", "content": format!("{}\n", "-".repeat(42)) },
        { "type": "qr_code", "content": "https://github.com/JesusLizAlles/tpv-print-service" },
    ])
}

/// CORS de la API pública. Incluye la cabecera de acceso a la red privada que pide Chrome.
fn apply_cors(allowed: &[String], h: &HeaderMap, reply: &mut Reply) -> bool {
    let any = allowed.iter().any(|o| o == "*");
    if let Some(origin) = header(h, "origin") {
        if !any && !allowed.iter().any(|o| o == origin) {
            return false;
        }
        reply.set("access-control-allow-origin", if any { "*" } else { origin });
        if !any {
            reply.set("vary", "Origin");
        }
    }
    reply.set("access-control-allow-methods", "GET, POST, OPTIONS");
    reply.set("access-control-allow-headers", header(h, "access-control-request-headers").unwrap_or("content-type"));
    reply.set("access-control-max-age", "600");
    if h.contains_key("access-control-request-private-network") {
        reply.set("access-control-allow-private-network", "true");
    }
    true
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4 == Ipv4Addr::LOCALHOST,
        IpAddr::V6(v6) => v6 == Ipv6Addr::LOCALHOST || v6.to_ipv4_mapped() == Some(Ipv4Addr::LOCALHOST),
    }
}

/// El panel solo se sirve con Host 127.0.0.1/localhost: una web que apunte su dominio a 127.0.0.1
/// (DNS rebinding) no puede leerlo ni usarlo.
fn loopback_host(host: Option<&str>) -> bool {
    let h = host.unwrap_or_default().to_ascii_lowercase();
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|base| {
        h == *base
            || h.strip_prefix(base)
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Las llamadas a /api/admin solo valen desde el propio panel: así ninguna web abierta en el
/// navegador puede cambiar la configuración aunque la API pública admita cualquier origen.
fn same_origin(req: &Request<Incoming>, proto: &str) -> bool {
    let h = req.headers();
    if let Some(site) = header(h, "sec-fetch-site")
        && site != "same-origin"
        && site != "none"
    {
        return false;
    }
    match header(h, "origin") {
        None => req.method() == Method::GET,
        Some(origin) => origin.eq_ignore_ascii_case(&format!("{proto}://{}", header(h, "host").unwrap_or_default())),
    }
}

/// La web del TPV manda application/json (axios). Se acepta también text/plain por si algún
/// cliente evita así la petición previa de CORS.
async fn read_json(req: Request<Incoming>) -> Result<Value, JobError> {
    let ct = header(req.headers(), "content-type").unwrap_or_default().to_ascii_lowercase();
    if !ct.is_empty() && !ct.starts_with("application/json") && !ct.starts_with("text/plain") {
        return Err(JobError::bad_request("Se esperaba JSON"));
    }
    let body = Limited::new(req.into_body(), MAX_BODY)
        .collect()
        .await
        .map_err(|_| JobError::bad_request("Petición demasiado grande"))?
        .to_bytes();
    let text = String::from_utf8_lossy(&body);
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text).map_err(|_| JobError::bad_request("JSON no válido"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_de_loopback() {
        for ok in ["127.0.0.1", "127.0.0.1:3000", "localhost:3000", "LOCALHOST", "[::1]:3000"] {
            assert!(loopback_host(Some(ok)), "{ok}");
        }
        for ko in ["evil.example:3000", "127.0.0.1.evil.example", "127.0.0.1:", "127.0.0.1:30a", ""] {
            assert!(!loopback_host(Some(ko)), "{ko}");
        }
        assert!(!loopback_host(None));
    }

    #[test]
    fn direcciones_de_loopback() {
        assert!(is_loopback("127.0.0.1".parse().unwrap()));
        assert!(is_loopback("::1".parse().unwrap()));
        assert!(is_loopback("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback("127.0.0.2".parse().unwrap()));
        assert!(!is_loopback("192.168.1.5".parse().unwrap()));
    }
}
