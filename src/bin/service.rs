//! TPVPrintService.exe: el agente de impresión. Comandos:
//!   run                          arranca el agente en primer plano (desarrollo y pruebas)
//!   setup [--port N]             crea la configuración y el certificado HTTPS y confía en su CA (instalador)
//!   teardown                     quita la CA del almacén de Windows (desinstalador)
//!   service install|uninstall|start|stop|restart
//!                                registra o controla el servicio de Windows (instalador e icono)
//!   open-admin                   abre el panel en el navegador
//!   version

use std::io::IsTerminal;
use std::process::ExitCode;

use tokio_util::sync::CancellationToken;
use tpvprint::config::data_dir;
use tpvprint::version::VERSION;

const USAGE: &str = "Uso: TPVPrintService.exe [run | setup [--port N] | teardown | service install|uninstall|start|stop|restart | open-admin | version]";

fn main() -> ExitCode {
    tpvprint::init_crypto();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("run");

    // En Windows, sin consola (instalador, tarea programada), el registro va a logs\agent.log: la
    // salida estándar se perdería.
    if cfg!(windows) && !std::io::stdout().is_terminal() {
        tpvprint::log::to_file(&data_dir());
    }

    let result = match cmd {
        "run" => block_on(async {
            let shutdown = CancellationToken::new();
            let stop = shutdown.clone();
            tokio::spawn(async move {
                wait_for_signal().await;
                stop.cancel();
            });
            tpvprint::app::run(&data_dir(), shutdown).await.map(|_| String::new())
        }),
        #[cfg(windows)]
        tpvprint::service::SERVICE_ARG => tpvprint::service::run_dispatcher().map(|_| String::new()),
        "setup" => {
            let port =
                args.iter().position(|a| a == "--port").map(|i| args.get(i + 1).map(String::as_str).unwrap_or(""));
            block_on(tpvprint::app::setup(&data_dir(), port))
        }
        "teardown" => block_on(async {
            tpvprint::app::teardown(&data_dir()).await;
            Ok("CA local retirada del almacén de Windows.".to_string())
        }),
        "service" => service_command(args.get(1).map(String::as_str).unwrap_or("")),
        "open-admin" => open_admin(),
        "version" | "--version" => Ok(VERSION.to_string()),
        other => Err(format!("Comando desconocido: {other}\n{USAGE}")),
    };

    match result {
        Ok(msg) => {
            if !msg.is_empty() {
                println!("{msg}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            if !std::io::stdout().is_terminal() {
                tpvprint::log::error(tpvprint::log::Source::Sistema, format!("{cmd}: {e}"));
            }
            ExitCode::from(if e.starts_with("Comando desconocido") { 2 } else { 1 })
        }
    }
}

fn block_on<T>(fut: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(fut)
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("señal SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(windows)]
fn service_command(sub: &str) -> Result<String, String> {
    use tpvprint::service;
    match sub {
        "install" => service::install(),
        "uninstall" => service::uninstall(),
        "start" => service::start(),
        "stop" => service::stop(),
        "restart" => service::restart(),
        other => Err(format!("Comando desconocido: service {other}\n{USAGE}")),
    }
}

#[cfg(not(windows))]
fn service_command(_sub: &str) -> Result<String, String> {
    Err("El servicio solo existe en Windows; en desarrollo usa `run`.".into())
}

fn open_admin() -> Result<String, String> {
    let url = tpvprint::app::admin_url(&data_dir());
    // FileProtocolHandler abre la URL con el navegador predeterminado, como un doble clic en un
    // enlace (con `cmd /c start` el navegador podía abrirse oculto).
    let status = if cfg!(windows) {
        std::process::Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", &url]).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(&url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(&url).spawn()
    };
    status.map(|_| String::new()).map_err(|e| format!("No se pudo abrir el navegador: {e}"))
}
