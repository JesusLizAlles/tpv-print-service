//! Utilidades de los tests de integración: carpetas temporales, el agente montado con su API local
//! y un servidor Laravel de mentira con el protocolo de `/api/print-agent`.
#![allow(dead_code)]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tpvprint::agent::journal::PrintedJournal;
use tpvprint::agent::{QueueAgent, Timing};
use tpvprint::config::{Config, ConfigStore};
use tpvprint::history::JobHistory;
use tpvprint::job::{JobError, PrintJob};
use tpvprint::printer::PrintResult;
use tpvprint::server::{PrintHandler, ServerCtx, serve};
use tpvprint::tls::tls_files;
use tpvprint::updater::Updater;
use tpvprint::winprint::Printers;

pub fn temp_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("tpvprint-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub fn test_config() -> Config {
    Config { https: false, ..Config::default() }
}

/// Esperas cortas para que los tests de la cola no tarden.
pub fn fast() -> Timing {
    let ms = Duration::from_millis;
    Timing {
        claim_wait: 1,
        heartbeat: ms(50),
        unpaired_poll: ms(20),
        backoff: vec![ms(20)],
        ack_backoff: vec![ms(10), ms(10)],
    }
}

pub async fn until(mut cond: impl FnMut() -> bool, ms: u64) {
    let end = tokio::time::Instant::now() + Duration::from_millis(ms);
    while !cond() {
        assert!(tokio::time::Instant::now() < end, "tiempo agotado esperando la condición");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub struct TestServer {
    pub base: String,
    pub addr: SocketAddr,
    pub config: Arc<ConfigStore>,
    pub printed: Arc<Mutex<Vec<PrintJob>>>,
    pub stop: CancellationToken,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub type PrintOverride = Arc<dyn Fn(PrintJob) -> Result<PrintResult, JobError> + Send + Sync>;

/// La API local con una impresión de mentira (o la que se pase) y sin tocar el disco.
pub async fn start_server(cfg: Config, print: Option<PrintOverride>, tls: Option<TlsAcceptor>) -> TestServer {
    tpvprint::init_crypto();
    let config = Arc::new(ConfigStore::memory(cfg));
    let printed = Arc::new(Mutex::new(Vec::new()));
    let rec = printed.clone();
    let print_handler: PrintHandler = Arc::new(move |job, _opts| {
        let rec = rec.clone();
        let print = print.clone();
        Box::pin(async move {
            match print {
                Some(f) => f(job),
                None => {
                    rec.lock().unwrap().push(job);
                    Ok(PrintResult { target: "x".into(), bytes: 1, ms: 1, simulated: false, history_id: "h".into() })
                }
            }
        })
    });
    let dir = temp_dir();
    let http = tpvprint::http_client();
    let c = config.clone();
    let agent = QueueAgent::new(
        Arc::new(move || c.get()),
        Arc::new(|_| Box::pin(async { Err(JobError::failed("sin impresora")) })),
        Arc::new(PrintedJournal::open(dir.join("printed.json"))),
        http.clone(),
        fast(),
    );
    let c = config.clone();
    let updater = Updater::new(Arc::new(move || c.get()), Arc::new(|| false), http.clone(), dir.clone());
    let ctx = Arc::new(ServerCtx {
        config: config.clone(),
        print: print_handler,
        agent,
        updater,
        tls: tls_files(&dir),
        history: Arc::new(JobHistory::default()),
        printers: Arc::new(Printers::default()),
        data_dir: dir,
        http,
        request_restart: Arc::new(|_| {}),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let proto = if tls.is_some() { "https" } else { "http" };
    tokio::spawn(serve(listener, tls, ctx, stop.clone()));
    TestServer { base: format!("{proto}://127.0.0.1:{}", addr.port()), addr, config, printed, stop }
}

#[derive(Clone, Debug)]
pub struct MockJob {
    pub id: String,
    pub payload: Value,
    pub status: &'static str,
    pub token: Option<String>,
}

#[derive(Default)]
pub struct MockState {
    pub jobs: Vec<MockJob>,
    pub acks: Vec<Value>,
    pub heartbeats: Vec<Value>,
    pub claims: usize,
    pub n: usize,
    /// Si no es 0, todas las llamadas (salvo pair) responden con este código
    pub status: u16,
}

pub struct MockServer {
    pub url: String,
    pub state: Arc<Mutex<MockState>>,
    stop: CancellationToken,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl MockServer {
    pub fn push_job(&self, id: &str, payload: Value) {
        self.state.lock().unwrap().jobs.push(MockJob { id: id.into(), payload, status: "pending", token: None });
    }

    pub fn acks(&self) -> Vec<Value> {
        self.state.lock().unwrap().acks.clone()
    }
}

/// Servidor Laravel de mentira con el protocolo de /api/print-agent.
pub async fn mock_server(status: u16) -> MockServer {
    let state = Arc::new(Mutex::new(MockState { status, ..Default::default() }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let stop = CancellationToken::new();
    let (st, cancel) = (state.clone(), stop.clone());
    tokio::spawn(async move {
        loop {
            let (stream, _) = tokio::select! {
                _ = cancel.cancelled() => return,
                r = listener.accept() => r.unwrap(),
            };
            let st = st.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let st = st.clone();
                    async move { Ok::<_, Infallible>(mock_handle(st, req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    MockServer { url, state, stop }
}

async fn mock_handle(st: Arc<Mutex<MockState>>, req: Request<hyper::body::Incoming>) -> Response<Full<Bytes>> {
    let path = req.uri().path().to_string();
    let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let body = req.into_body().collect().await.unwrap().to_bytes();
    let data: Value = if body.is_empty() { json!({}) } else { serde_json::from_slice(&body).unwrap() };
    let send = |status: u16, v: Value| {
        let mut r = Response::new(Full::new(Bytes::from(v.to_string())));
        *r.status_mut() = hyper::StatusCode::from_u16(status).unwrap();
        r.headers_mut().insert("content-type", "application/json".parse().unwrap());
        r
    };
    if path == "/api/print-agent/pair" {
        return if data["code"] == "123456" {
            send(200, json!({ "agent_id": "ag-1", "token": "secreto", "tpv_id": "tpv-1", "tpv_name": "Barra piscina" }))
        } else {
            send(422, json!({ "message": "Código no válido" }))
        };
    }
    let forced = st.lock().unwrap().status;
    if forced != 0 {
        return send(forced, json!({}));
    }
    if auth != "Bearer secreto" {
        return send(401, json!({}));
    }
    match path.as_str() {
        "/api/print-agent/claim" => {
            let empty = {
                let mut s = st.lock().unwrap();
                s.claims += 1;
                !s.jobs.iter().any(|j| j.status == "pending")
            };
            if empty {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mut s = st.lock().unwrap();
            let mut out = Vec::new();
            let mut n = s.n;
            for j in s.jobs.iter_mut().filter(|j| j.status == "pending") {
                n += 1;
                j.status = "claimed";
                j.token = Some(format!("tok-{n}"));
                out.push(json!({ "id": j.id, "claim_token": j.token, "printer_id": null, "created_at": "", "payload": j.payload }));
            }
            s.n = n;
            send(200, json!({ "jobs": out }))
        }
        "/api/print-agent/ack" => {
            let mut s = st.lock().unwrap();
            s.acks.push(data.clone());
            let Some(j) = s.jobs.iter_mut().find(|j| json!(j.id) == data["id"]) else {
                return send(409, json!({}));
            };
            if json!(j.token) != data["claim_token"] {
                return send(409, json!({}));
            }
            j.status = "done";
            send(200, json!({ "ok": true }))
        }
        "/api/print-agent/heartbeat" => {
            st.lock().unwrap().heartbeats.push(data);
            send(200, json!({ "ok": true }))
        }
        _ => send(404, json!({})),
    }
}
