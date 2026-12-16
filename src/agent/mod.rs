//! Cliente de la cola de impresión del servidor. Bucle de espera larga contra `/claim`, impresión
//! en orden por impresora, confirmación (`/ack`) después de imprimir y latido (`/heartbeat`) cada
//! 30 s.
//!
//! Garantías (ver `docs/protocolo.md`):
//! - No se pierden trabajos: solo se confirma después de imprimir. Si el agente cae, la reserva
//!   vence en el servidor y el trabajo vuelve a la cola.
//! - No se imprimen dos veces: [`journal::PrintedJournal`] recuerda los ids impresos; un trabajo que
//!   vuelve tras perderse la confirmación solo se confirma.

pub mod journal;
pub mod protocol;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, ServerLink};
use crate::job::{JobError, PrintJob, describe_http_error, parse_job};
use crate::log::{self, Source};
use crate::printer::PrintResult;
use crate::util::{hostname, now_iso, truncate_chars};
use crate::version::VERSION;
use journal::PrintedJournal;
use protocol::{AckRequest, ClaimedJob, HeartbeatRequest, parse_claim_response, parse_pair_response};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum AgentState {
    #[serde(rename = "sin-vincular")]
    SinVincular,
    #[serde(rename = "conectando")]
    Conectando,
    #[serde(rename = "conectado")]
    Conectado,
    #[serde(rename = "sin-conexion")]
    SinConexion,
    #[serde(rename = "revocado")]
    Revocado,
}

impl AgentState {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentState::SinVincular => "sin-vincular",
            AgentState::Conectando => "conectando",
            AgentState::Conectado => "conectado",
            AgentState::SinConexion => "sin-conexion",
            AgentState::Revocado => "revocado",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub state: AgentState,
    pub tpv_name: Option<String>,
    pub server: Option<String>,
    pub last_contact_at: Option<String>,
    pub last_error: Option<String>,
    pub in_flight: usize,
    pub printed: u64,
    pub failed: u64,
}

impl Default for AgentStatus {
    fn default() -> Self {
        AgentStatus {
            state: AgentState::SinVincular,
            tpv_name: None,
            server: None,
            last_contact_at: None,
            last_error: None,
            in_flight: 0,
            printed: 0,
            failed: 0,
        }
    }
}

pub type PrintFn =
    Arc<dyn Fn(PrintJob) -> Pin<Box<dyn Future<Output = Result<PrintResult, JobError>> + Send>> + Send + Sync>;
pub type GetConfig = Arc<dyn Fn() -> Config + Send + Sync>;

#[derive(Clone, Debug)]
pub struct Timing {
    /// Segundos que el servidor puede esperar antes de responder a `/claim` con la lista vacía
    pub claim_wait: u64,
    pub heartbeat: Duration,
    pub unpaired_poll: Duration,
    pub backoff: Vec<Duration>,
    pub ack_backoff: Vec<Duration>,
}

impl Default for Timing {
    fn default() -> Self {
        let s = Duration::from_secs;
        Timing {
            claim_wait: 25,
            heartbeat: s(30),
            unpaired_poll: s(5),
            backoff: vec![s(1), s(2), s(5), s(10), s(30)],
            ack_backoff: vec![s(1), s(2), s(5), s(10), s(20)],
        }
    }
}

struct Running {
    cancel: CancellationToken,
    loop_task: JoinHandle<()>,
    heartbeat_task: JoinHandle<()>,
}

pub struct QueueAgent {
    get_config: GetConfig,
    print: PrintFn,
    journal: Arc<PrintedJournal>,
    http: reqwest::Client,
    timing: Timing,
    status: Mutex<AgentStatus>,
    in_flight: Mutex<HashMap<String, ClaimedJob>>,
    running: Mutex<Option<Running>>,
    started_at: Instant,
}

#[derive(Debug)]
struct PostError {
    status: Option<u16>,
    message: String,
}

impl PostError {
    fn other(message: impl Into<String>) -> Self {
        PostError { status: None, message: message.into() }
    }
}

impl QueueAgent {
    pub fn new(
        get_config: GetConfig,
        print: PrintFn,
        journal: Arc<PrintedJournal>,
        http: reqwest::Client,
        timing: Timing,
    ) -> Arc<Self> {
        Arc::new(QueueAgent {
            get_config,
            print,
            journal,
            http,
            timing,
            status: Mutex::new(AgentStatus::default()),
            in_flight: Mutex::new(HashMap::new()),
            running: Mutex::new(None),
            started_at: Instant::now(),
        })
    }

    pub fn status(&self) -> AgentStatus {
        let mut s = self.status.lock().unwrap().clone();
        s.in_flight = self.in_flight.lock().unwrap().len();
        s
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.lock().unwrap().len()
    }

    pub fn start(self: &Arc<Self>) {
        let mut running = self.running.lock().unwrap();
        if running.is_some() {
            return;
        }
        let cancel = CancellationToken::new();
        let loop_task = tokio::spawn(self.clone().run_loop(cancel.clone()));
        let me = self.clone();
        let period = self.timing.heartbeat;
        let heartbeat_task = tokio::spawn(async move {
            let mut every = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            loop {
                every.tick().await;
                me.heartbeat().await;
            }
        });
        *running = Some(Running { cancel, loop_task, heartbeat_task });
    }

    pub async fn stop(&self) {
        let running = self.running.lock().unwrap().take();
        if let Some(r) = running {
            r.cancel.cancel();
            r.heartbeat_task.abort();
            let _ = r.loop_task.await;
        }
    }

    /// Tras vincular o desvincular: corta la espera en curso y vuelve a empezar con la config nueva.
    pub async fn restart(self: &Arc<Self>) {
        self.stop().await;
        {
            let mut s = self.status.lock().unwrap();
            s.state = AgentState::SinVincular;
            s.last_error = None;
        }
        self.start();
    }

    async fn run_loop(self: Arc<Self>, cancel: CancellationToken) {
        let mut failures = 0usize;
        while !cancel.is_cancelled() {
            let Some(link) = (self.get_config)().server else {
                self.set_state(AgentState::SinVincular, None);
                sleep(self.timing.unpaired_poll, &cancel).await;
                continue;
            };
            if self.status.lock().unwrap().state == AgentState::Revocado {
                sleep(self.timing.unpaired_poll, &cancel).await;
                continue;
            }
            let round = async {
                if self.status.lock().unwrap().state != AgentState::Conectado {
                    // Un latido primero: confirma token y conexión al instante, sin esperar a que
                    // vuelva la primera espera larga de /claim (hasta 25 s con la cola vacía).
                    self.set_state(AgentState::Conectando, Some(&link));
                    self.post(
                        &link,
                        "/api/print-agent/heartbeat",
                        json!(self.heartbeat_body()),
                        Duration::from_secs(15),
                        &cancel,
                    )
                    .await?;
                    self.set_state(AgentState::Conectado, Some(&link));
                    self.status.lock().unwrap().last_contact_at = Some(now_iso());
                }
                let wait = self.timing.claim_wait;
                let body = self
                    .post(
                        &link,
                        "/api/print-agent/claim",
                        json!({ "max": 10, "wait": wait }),
                        Duration::from_secs(wait + 15),
                        &cancel,
                    )
                    .await?;
                parse_claim_response(&body).map_err(PostError::other)
            };
            match round.await {
                Ok(jobs) => {
                    self.set_state(AgentState::Conectado, Some(&link));
                    self.status.lock().unwrap().last_contact_at = Some(now_iso());
                    failures = 0;
                    for job in jobs {
                        self.accept(&link, job, &cancel);
                    }
                }
                Err(e) => {
                    if cancel.is_cancelled() {
                        break;
                    }
                    if matches!(e.status, Some(401 | 403)) {
                        let msg = "El servidor ha rechazado el token del agente. Hay que volver a vincularlo.";
                        self.status.lock().unwrap().last_error = Some(msg.into());
                        self.set_state(AgentState::Revocado, Some(&link));
                        log::error(Source::Cola, msg);
                        continue;
                    }
                    let changed = self.status.lock().unwrap().last_error.as_deref() != Some(e.message.as_str());
                    if changed {
                        log::warn(Source::Cola, format!("Sin conexión con el servidor: {}", e.message));
                    }
                    self.status.lock().unwrap().last_error = Some(e.message);
                    self.set_state(AgentState::SinConexion, Some(&link));
                    let wait = self.timing.backoff[failures.min(self.timing.backoff.len() - 1)];
                    failures += 1;
                    sleep(wait, &cancel).await;
                }
            }
        }
    }

    fn accept(self: &Arc<Self>, link: &ServerLink, job: ClaimedJob, cancel: &CancellationToken) {
        {
            let mut in_flight = self.in_flight.lock().unwrap();
            if let Some(current) = in_flight.get_mut(&job.id) {
                // La reserva venció mientras esperaba su turno y el servidor la ha renovado: la
                // confirmación tiene que llevar el token nuevo.
                current.claim_token = job.claim_token;
                return;
            }
            in_flight.insert(job.id.clone(), job.clone());
        }
        let me = self.clone();
        let link = link.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let id = job.id.clone();
            me.process(&link, job, &cancel).await;
            me.in_flight.lock().unwrap().remove(&id);
        });
    }

    async fn process(&self, link: &ServerLink, job: ClaimedJob, cancel: &CancellationToken) {
        if self.journal.has(&job.id) {
            log::info(Source::Cola, format!("Trabajo {} ya impreso antes; solo se confirma", short(&job.id)));
            self.ack(link, &job, "printed", None, cancel).await;
            return;
        }
        let printed = match parse_job(&job.payload) {
            Ok(parsed) => (self.print)(parsed).await,
            Err(e) => Err(e),
        };
        match printed {
            Ok(res) => {
                if let Err(e) = self.journal.add(&job.id) {
                    log::warn(Source::Cola, format!("No se pudo anotar {} como impreso: {e}", short(&job.id)));
                }
                self.status.lock().unwrap().printed += 1;
                log::info(
                    Source::Cola,
                    format!("Trabajo {} impreso en {} ({} ms)", short(&job.id), res.target, res.ms),
                );
                self.ack(link, &job, "printed", None, cancel).await;
            }
            Err(e) => {
                {
                    let mut s = self.status.lock().unwrap();
                    s.failed += 1;
                    s.last_error = Some(e.message.clone());
                }
                log::error(Source::Cola, format!("Trabajo {}: {}", short(&job.id), e.message));
                self.ack(link, &job, "error", Some(truncate_chars(&e.message, 1000)), cancel).await;
            }
        }
    }

    async fn ack(
        &self,
        link: &ServerLink,
        job: &ClaimedJob,
        result: &'static str,
        error: Option<String>,
        cancel: &CancellationToken,
    ) {
        let mut attempt = 0;
        loop {
            let claim_token = self
                .in_flight
                .lock()
                .unwrap()
                .get(&job.id)
                .map_or_else(|| job.claim_token.clone(), |j| j.claim_token.clone());
            let body = AckRequest { id: job.id.clone(), claim_token, result, error: error.clone() };
            match self.post(link, "/api/print-agent/ack", json!(body), Duration::from_secs(15), cancel).await {
                Ok(_) => return,
                // 409: la reserva ya no es nuestra (venció y la cogió otro intento). El registro local
                // evitará reimprimirlo si vuelve; no tiene sentido insistir.
                Err(e) if e.status == Some(409) => return,
                Err(e) => {
                    if attempt >= self.timing.ack_backoff.len() || cancel.is_cancelled() {
                        log::warn(
                            Source::Cola,
                            format!(
                                "No se pudo confirmar {}: {}. Se confirmará cuando el servidor lo reenvíe.",
                                short(&job.id),
                                e.message
                            ),
                        );
                        return;
                    }
                    sleep(self.timing.ack_backoff[attempt], cancel).await;
                    attempt += 1;
                }
            }
        }
    }

    async fn heartbeat(&self) {
        let Some(link) = (self.get_config)().server else { return };
        if self.status.lock().unwrap().state == AgentState::Revocado {
            return;
        }
        // el bucle de /claim ya refleja el estado de la conexión
        let never = CancellationToken::new();
        let _ = self
            .post(&link, "/api/print-agent/heartbeat", json!(self.heartbeat_body()), Duration::from_secs(15), &never)
            .await;
    }

    fn heartbeat_body(&self) -> HeartbeatRequest {
        let s = self.status();
        HeartbeatRequest {
            version: VERSION.into(),
            machine: hostname(),
            uptime: self.started_at.elapsed().as_secs_f64().round() as u64,
            in_flight: s.in_flight,
            printed: s.printed,
            failed: s.failed,
            last_error: s.last_error,
        }
    }

    async fn post(
        &self,
        link: &ServerLink,
        path: &str,
        body: Value,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, PostError> {
        let req = self
            .http
            .post(format!("{}{path}", link.url))
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .header("authorization", format!("Bearer {}", link.token))
            .header("x-agent-id", &link.agent_id)
            .body(body.to_string())
            .timeout(timeout);
        let exchange = async {
            let res = req.send().await.map_err(|e| PostError::other(describe_http_error(&e)))?;
            let status = res.status().as_u16();
            if !res.status().is_success() {
                return Err(PostError { status: Some(status), message: format!("{path} respondió {status}") });
            }
            let text = res.text().await.map_err(|e| PostError::other(describe_http_error(&e)))?;
            if text.trim().is_empty() {
                return Ok(json!({}));
            }
            serde_json::from_str(&text).map_err(|e| PostError::other(format!("{path}: respuesta no válida ({e})")))
        };
        tokio::select! {
            r = exchange => r,
            _ = cancel.cancelled() => Err(PostError::other("agente parado")),
        }
    }

    fn set_state(&self, state: AgentState, link: Option<&ServerLink>) {
        let mut s = self.status.lock().unwrap();
        if s.state != state {
            if state == AgentState::Conectado
                && let Some(l) = link
            {
                log::info(Source::Cola, format!("Conectado a {} (TPV {})", l.url, tpv_label(l)));
            }
            s.state = state;
        }
        s.server = link.map(|l| l.url.clone());
        s.tpv_name = link.map(tpv_label);
    }
}

fn tpv_label(l: &ServerLink) -> String {
    if l.tpv_name.is_empty() { l.tpv_id.clone() } else { l.tpv_name.clone() }
}

/// Espera que se corta en cuanto se para el agente.
async fn sleep(d: Duration, cancel: &CancellationToken) {
    tokio::select! {
        _ = tokio::time::sleep(d) => {}
        _ = cancel.cancelled() => {}
    }
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Intercambia el código de 6 dígitos del admin del TPV por las credenciales del agente.
pub async fn pair_agent(http: &reqwest::Client, server_url: &str, code: &str) -> Result<ServerLink, String> {
    let url = normalize_server_url(server_url)?;
    let res = http
        .post(format!("{url}/api/print-agent/pair"))
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(json!({ "code": code.trim(), "machine": hostname(), "version": VERSION }).to_string())
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| describe_http_error(&e))?;
    let status = res.status().as_u16();
    if status == 404 || status == 422 {
        return Err("Código no válido o caducado. Genera uno nuevo en el admin del TPV.".into());
    }
    if !res.status().is_success() {
        return Err(format!("El servidor respondió {status}"));
    }
    let body: Value = res.json_value().await?;
    let data = parse_pair_response(&body)?;
    Ok(ServerLink {
        url,
        agent_id: data.agent_id,
        token: data.token,
        tpv_id: data.tpv_id,
        tpv_name: data.tpv_name.unwrap_or_default(),
    })
}

trait JsonValue {
    async fn json_value(self) -> Result<Value, String>;
}

impl JsonValue for reqwest::Response {
    async fn json_value(self) -> Result<Value, String> {
        let text = self.text().await.map_err(|e| describe_http_error(&e))?;
        serde_json::from_str(&text).map_err(|e| format!("Respuesta no válida del servidor: {e}"))
    }
}

pub fn normalize_server_url(value: &str) -> Result<String, String> {
    let u =
        reqwest::Url::parse(value.trim()).map_err(|_| "La dirección del servidor no es una URL válida".to_string())?;
    let local_http = u.scheme() == "http" && matches!(u.host_str(), Some("localhost" | "127.0.0.1"));
    if u.scheme() != "https" && !local_http {
        return Err("El servidor tiene que ir por https://".into());
    }
    Ok(format!("{}{}", u.origin().ascii_serialization(), u.path().trim_end_matches('/')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exige_https_salvo_en_localhost() {
        assert!(normalize_server_url("http://tpv.example.com").unwrap_err().contains("https"));
        assert_eq!(normalize_server_url("https://tpv.example.com/").unwrap(), "https://tpv.example.com");
        assert_eq!(normalize_server_url(" https://tpv.example.com/sub/ ").unwrap(), "https://tpv.example.com/sub");
        assert_eq!(normalize_server_url("http://127.0.0.1:8000").unwrap(), "http://127.0.0.1:8000");
        assert!(normalize_server_url("no es url").is_err());
    }
}
