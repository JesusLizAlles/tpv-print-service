//! Cliente de la cola del servidor contra un Laravel de mentira.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{fast, mock_server, temp_dir, test_config, until};
use serde_json::json;
use tpvprint::agent::journal::PrintedJournal;
use tpvprint::agent::{AgentState, PrintFn, QueueAgent, normalize_server_url, pair_agent};
use tpvprint::config::{Config, ServerLink};
use tpvprint::history::{JobHistory, JobSource};
use tpvprint::job::FetchImage;
use tpvprint::printer::{PrintOptions, Printer};
use tpvprint::winprint::Printers;

struct Setup {
    agent: Arc<QueueAgent>,
    journal: Arc<PrintedJournal>,
    dir: std::path::PathBuf,
    printed: Arc<AtomicUsize>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let agent = self.agent.clone();
        tokio::spawn(async move { agent.stop().await });
    }
}

fn setup(url: &str) -> Setup {
    let dir = temp_dir();
    let cfg = Config {
        server: Some(ServerLink {
            url: url.into(),
            agent_id: "ag-1".into(),
            token: "secreto".into(),
            tpv_id: "tpv-1".into(),
            tpv_name: "Barra piscina".into(),
        }),
        ..test_config()
    };
    let journal = Arc::new(PrintedJournal::open(dir.join("printed.json")));
    let no_images: FetchImage = Arc::new(|_| Box::pin(async { Ok(Vec::new()) }));
    let printer = Arc::new(Printer::new(no_images, Arc::new(JobHistory::default()), Arc::new(Printers::default())));
    let printed = Arc::new(AtomicUsize::new(0));
    let (c, p, n) = (cfg.clone(), printer, printed.clone());
    let print: PrintFn = Arc::new(move |job| {
        let (c, p) = (c.clone(), p.clone());
        n.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { p.print(job, &c, PrintOptions::from(JobSource::Cola)).await })
    });
    let cfg = Arc::new(Mutex::new(cfg));
    let agent = QueueAgent::new(
        Arc::new(move || cfg.lock().unwrap().clone()),
        print,
        journal.clone(),
        tpvprint::http_client(),
        fast(),
    );
    Setup { agent, journal, dir, printed }
}

#[tokio::test]
async fn reclama_imprime_y_confirma_con_el_token_de_la_reserva() {
    let srv = mock_server(0).await;
    let s = setup(&srv.url);
    let out = s.dir.join("cocina.bin");
    srv.push_job("job-1", json!({ "connection": { "type": "file", "params": out.to_string_lossy() }, "lines": [{ "type": "text", "content": "2 cañas\n" }] }));
    s.agent.start();
    until(|| srv.acks().len() == 1, 3000).await;
    let ack = &srv.acks()[0];
    assert_eq!(
        (ack["id"].as_str(), ack["claim_token"].as_str(), ack["result"].as_str()),
        (Some("job-1"), Some("tok-1"), Some("printed"))
    );
    let bytes = std::fs::read(&out).unwrap();
    assert!(bytes.windows(5).any(|w| w == [0x63, 0x61, 0xa4, 0x61, 0x73])); // "cañas" en PC858
    let st = s.agent.status();
    assert_eq!((st.state, st.printed, st.tpv_name.as_deref()), (AgentState::Conectado, 1, Some("Barra piscina")));
}

#[tokio::test]
async fn el_payload_puede_venir_como_cadena_json() {
    let srv = mock_server(0).await;
    let s = setup(&srv.url);
    let out = s.dir.join("barra.bin");
    srv.push_job(
        "job-s",
        json!(json!({ "connection": { "type": "file", "params": out.to_string_lossy() }, "lines": [] }).to_string()),
    );
    s.agent.start();
    until(|| srv.acks().len() == 1, 3000).await;
    assert_eq!(srv.acks()[0]["result"], "printed");
}

#[tokio::test]
async fn no_reimprime_un_trabajo_del_registro_local_solo_lo_confirma() {
    let srv = mock_server(0).await;
    let s = setup(&srv.url);
    s.journal.add("job-2").unwrap();
    srv.push_job("job-2", json!({ "connection": { "type": "lan", "params": "127.0.0.1:1" }, "lines": [] }));
    s.agent.start();
    until(|| srv.acks().len() == 1, 3000).await;
    assert_eq!((srv.acks()[0]["id"].as_str(), srv.acks()[0]["result"].as_str()), (Some("job-2"), Some("printed")));
    assert_eq!(s.printed.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn informa_del_error_de_la_impresora() {
    let srv = mock_server(0).await;
    let s = setup(&srv.url);
    srv.push_job("job-3", json!({ "connection": { "type": "lan", "params": "127.0.0.1:1" }, "lines": [] }));
    s.agent.start();
    until(|| srv.acks().len() == 1, 10_000).await;
    assert_eq!(srv.acks()[0]["result"], "error");
    assert!(srv.acks()[0]["error"].as_str().unwrap().contains("rechazada"));
    assert_eq!(s.agent.status().failed, 1);
}

#[tokio::test]
async fn un_payload_invalido_se_confirma_como_error_y_no_bloquea_la_cola() {
    let srv = mock_server(0).await;
    let s = setup(&srv.url);
    srv.push_job("job-bad", json!({ "lines": [] }));
    srv.push_job("job-roto", json!("{no es json"));
    s.agent.start();
    until(|| srv.acks().len() == 2, 3000).await;
    assert!(srv.acks().iter().all(|a| a["result"] == "error"));
}

#[tokio::test]
async fn envia_latidos() {
    let srv = mock_server(0).await;
    let s = setup(&srv.url);
    s.agent.start();
    until(|| !srv.state.lock().unwrap().heartbeats.is_empty(), 3000).await;
    let hb = srv.state.lock().unwrap().heartbeats[0].clone();
    assert_eq!(hb["version"], tpvprint::version::VERSION);
    assert_eq!(hb["printed"], 0);
}

#[tokio::test]
async fn si_el_servidor_rechaza_el_token_pasa_a_revocado() {
    let srv = mock_server(401).await;
    let s = setup(&srv.url);
    s.agent.start();
    until(|| s.agent.status().state == AgentState::Revocado, 3000).await;
    assert!(s.agent.status().last_error.unwrap().contains("volver a vincular"));
}

#[tokio::test]
async fn pasa_a_conectado_enseguida_aunque_la_cola_este_vacia() {
    let srv = mock_server(0).await;
    let s = setup(&srv.url);
    s.agent.start();
    until(|| s.agent.status().state == AgentState::Conectado, 500).await;
    assert!(!srv.state.lock().unwrap().heartbeats.is_empty());
}

#[tokio::test]
async fn sin_conexion_reintenta() {
    let s = setup("http://127.0.0.1:1");
    s.agent.start();
    // En Windows, conectar a un puerto cerrado tarda un par de segundos en fallar.
    until(|| s.agent.status().state == AgentState::SinConexion, 10_000).await;
}

#[tokio::test]
async fn parar_corta_la_espera_larga() {
    let srv = mock_server(0).await;
    let s = setup(&srv.url);
    s.agent.start();
    until(|| s.agent.status().state == AgentState::Conectado, 1000).await;
    tokio::time::timeout(std::time::Duration::from_millis(500), s.agent.stop())
        .await
        .expect("stop() no debería esperar a /claim");
}

#[tokio::test]
async fn vinculacion_intercambia_el_codigo_por_las_credenciales() {
    let srv = mock_server(0).await;
    let link = pair_agent(&tpvprint::http_client(), &format!("{}/", srv.url), "123456").await.unwrap();
    assert_eq!(
        link,
        ServerLink {
            url: srv.url.clone(),
            agent_id: "ag-1".into(),
            token: "secreto".into(),
            tpv_id: "tpv-1".into(),
            tpv_name: "Barra piscina".into()
        }
    );
    let e = pair_agent(&tpvprint::http_client(), &srv.url, "000000").await.unwrap_err();
    assert!(e.contains("caducado"));
}

#[test]
fn exige_https_salvo_en_localhost() {
    assert!(normalize_server_url("http://tpv.example.com").unwrap_err().contains("https"));
    assert_eq!(normalize_server_url("https://tpv.example.com/").unwrap(), "https://tpv.example.com");
}
