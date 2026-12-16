//! Arranque y parada del agente, y los comandos que usa el instalador (`setup`, `teardown`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use crate::agent::journal::PrintedJournal;
use crate::agent::{PrintFn, QueueAgent, Timing};
use crate::config::{ConfigStore, load_config, save_config, valid_port};
use crate::history::{JobHistory, JobSource};
use crate::job::{FetchImage, fetch_image};
use crate::log::{self, Source};
use crate::printer::{PrintOptions, Printer};
use crate::server::{PrintHandler, ServerCtx, serve};
use crate::tls::{
    TlsFiles, generate_certificates, needs_new_certificate, server_config, tls_files, tls_status, trust_ca, untrust_ca,
};
use crate::updater::Updater;
use crate::util::hostname;
use crate::version::{PRODUCT, VERSION};
use crate::winprint::Printers;

/// Si el puerto está ocupado se vuelve a intentar cada tanto: mientras, la cola del servidor sigue
/// imprimiendo.
const RETRY_BIND: Duration = Duration::from_secs(15);

/// Arranca el agente y lo mantiene hasta que se cancela `shutdown` (parada del servicio o Ctrl+C).
pub async fn run(data_dir: &Path, shutdown: CancellationToken) -> Result<(), String> {
    crate::init_crypto();
    let cfg = load_config(data_dir);
    let files = tls_files(data_dir);
    log::info(Source::Sistema, format!("{PRODUCT} {VERSION} arrancando (datos en {})", data_dir.display()));

    let tls = if cfg.https {
        if needs_new_certificate(&files) {
            renew_certificate(&files).await?;
        }
        Some(TlsAcceptor::from(server_config(&files)?))
    } else {
        None
    };

    let http = crate::http_client();
    let config = Arc::new(ConfigStore::new(data_dir.to_path_buf(), cfg));
    let history = Arc::new(JobHistory::default());
    let printers = Arc::new(Printers::default());
    let images = http.clone();
    let fetch: FetchImage = Arc::new(move |url| {
        let client = images.clone();
        Box::pin(async move { fetch_image(&client, &url).await })
    });
    let printer = Arc::new(Printer::new(fetch, history.clone(), printers.clone()));

    let (cq, pq) = (config.clone(), printer.clone());
    let print_queue: PrintFn = Arc::new(move |job| {
        let (cfg, p) = (cq.get(), pq.clone());
        Box::pin(async move { p.print(job, &cfg, PrintOptions::from(JobSource::Cola)).await })
    });
    let ca = config.clone();
    let agent = QueueAgent::new(
        Arc::new(move || ca.get()),
        print_queue,
        Arc::new(PrintedJournal::open(data_dir.join("printed.json"))),
        http.clone(),
        Timing::default(),
    );
    let (cu, au) = (config.clone(), agent.clone());
    let updater = Updater::new(
        Arc::new(move || cu.get()),
        Arc::new(move || au.in_flight() > 0),
        http.clone(),
        data_dir.to_path_buf(),
    );

    let (restart_tx, mut restart_rx) = mpsc::unbounded_channel::<String>();
    let (cw, pw) = (config.clone(), printer.clone());
    let print_web: PrintHandler = Arc::new(move |job, opts| {
        let (cfg, p) = (cw.get(), pw.clone());
        Box::pin(async move { p.print(job, &cfg, opts).await })
    });
    let ctx = Arc::new(ServerCtx {
        config: config.clone(),
        print: print_web,
        agent: agent.clone(),
        updater: updater.clone(),
        tls: files,
        history,
        printers: printers.clone(),
        data_dir: data_dir.to_path_buf(),
        http,
        request_restart: Arc::new(move |reason| {
            // Un momento para que la respuesta del panel salga antes de cerrar el puerto.
            let tx = restart_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = tx.send(reason);
            });
        }),
    });

    printers.warm();
    agent.start();
    updater.start();

    let mut last_bind_error = None;
    loop {
        let cfg = config.get();
        let proto = if tls.is_some() { "https" } else { "http" };
        let listener = match TcpListener::bind((cfg.listen_host.as_str(), cfg.port)).await {
            Ok(l) => {
                log::info(Source::Sistema, format!("API local en {proto}://{}:{}", cfg.listen_host, cfg.port));
                last_bind_error = None;
                l
            }
            Err(e) => {
                let msg = if e.kind() == std::io::ErrorKind::AddrInUse {
                    format!(
                        "El puerto {} está ocupado. ¿Sigue arrancado el servicio de impresión anterior (Python)?",
                        cfg.port
                    )
                } else {
                    format!("Error del servidor local: {e}")
                };
                if last_bind_error.as_ref() != Some(&msg) {
                    log::error(Source::Sistema, format!("{msg} Se vuelve a intentar cada {} s.", RETRY_BIND.as_secs()));
                    last_bind_error = Some(msg);
                }
                tokio::select! {
                    _ = tokio::time::sleep(RETRY_BIND) => continue,
                    _ = restart_rx.recv() => continue,
                    _ = shutdown.cancelled() => break,
                }
            }
        };
        let server_stop = shutdown.child_token();
        let server = tokio::spawn(serve(listener, tls.clone(), ctx.clone(), server_stop.clone()));
        tokio::select! {
            reason = restart_rx.recv() => {
                log::info(Source::Sistema, format!("Reiniciando la API local: {}", reason.unwrap_or_default()));
                server_stop.cancel();
                let _ = server.await;
            }
            _ = shutdown.cancelled() => {
                let _ = server.await;
                break;
            }
        }
    }

    log::info(Source::Sistema, "Parando: señal de parada");
    updater.stop();
    let _ = tokio::time::timeout(Duration::from_secs(3), agent.stop()).await;
    Ok(())
}

async fn renew_certificate(files: &TlsFiles) -> Result<(), String> {
    let old = tls_status(files).ca_serial;
    let files2 = files.clone();
    let host = hostname();
    let serial = tokio::task::spawn_blocking(move || generate_certificates(&files2, &host))
        .await
        .map_err(|e| e.to_string())??;
    log::info(Source::Sistema, format!("Certificado HTTPS generado (CA {serial})"));
    match trust_ca(files).await {
        Ok(()) => {
            if let Some(old) = old.filter(|o| *o != serial) {
                untrust_ca(&old).await;
            }
        }
        Err(e) => log::warn(Source::Sistema, format!("No se pudo registrar la CA en Windows: {e}")),
    }
    Ok(())
}

/// Lo que ejecuta el instalador: crea la configuración y el certificado HTTPS y confía en su CA.
pub async fn setup(data_dir: &Path, port: Option<&str>) -> Result<String, String> {
    crate::init_crypto();
    let mut cfg = load_config(data_dir);
    if let Some(p) = port {
        let n: serde_json::Value = p.parse::<i64>().map(Into::into).unwrap_or(serde_json::Value::Null);
        if !valid_port(&n) {
            return Err(format!("Puerto no válido: {p}"));
        }
        cfg.port = n.as_u64().unwrap_or_default() as u16;
    }
    save_config(data_dir, &cfg)
        .map_err(|e| format!("No se pudo guardar la configuración en {}: {e}", data_dir.display()))?;
    let files = tls_files(data_dir);
    if needs_new_certificate(&files) {
        renew_certificate(&files).await?;
    } else {
        trust_ca(&files).await?; // idempotente: repara la confianza si alguien quitó la CA
    }
    Ok(format!(
        "Configuración en {} (puerto {}). Certificado válido hasta {}.",
        data_dir.display(),
        cfg.port,
        tls_status(&files).not_after.unwrap_or_default()
    ))
}

/// Lo que ejecuta el desinstalador: quita la CA del almacén de Windows.
pub async fn teardown(data_dir: &Path) {
    if let Some(serial) = tls_status(&tls_files(data_dir)).ca_serial {
        untrust_ca(&serial).await;
    }
}

/// Dirección del panel según `config.json` (legible por todos los usuarios).
pub fn admin_url(data_dir: &Path) -> String {
    let cfg = load_config(data_dir);
    format!("{}://127.0.0.1:{}/admin", if cfg.https { "https" } else { "http" }, cfg.port)
}
