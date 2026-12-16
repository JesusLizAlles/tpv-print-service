//! TPVPrintTray.exe: icono de TPV Print Service en el área de notificación (junto al reloj).
//!
//! El servicio de Windows no puede mostrar nada en el escritorio, así que este programa arranca con
//! la sesión de cada usuario y consulta al agente por su API local cada 5 segundos:
//!   verde  = el agente responde (y, si está vinculado, conectado a la cola del servidor)
//!   ámbar  = el agente responde pero no llega al servidor de la cola, o está en modo simulación
//!   rojo   = el agente no responde, o la vinculación ha sido revocada
//! Avisa con una notificación cuando falla un trabajo de la cola o el agente deja de responder.
//!
//! Argumentos:
//!   (ninguno)      icono en la bandeja (una instancia por sesión)
//!   --open-panel   abre el panel en el navegador y termina
//!   --check        comprueba que el agente responde; código de salida 0 si todo va bien (CI)
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod gui;
mod icon;
mod status;

use std::process::ExitCode;

fn main() -> ExitCode {
    tpvprint::init_crypto();
    match std::env::args().nth(1).as_deref() {
        Some("--check") => status::check(),
        Some("--open-panel") => {
            if let Err(e) = status::open_panel() {
                status::warn_user(&e);
            }
            ExitCode::SUCCESS
        }
        _ => run_icon(),
    }
}

#[cfg(windows)]
fn run_icon() -> ExitCode {
    gui::run()
}

#[cfg(not(windows))]
fn run_icon() -> ExitCode {
    eprintln!("El icono de la bandeja solo existe en Windows. Aquí: --check o --open-panel.");
    ExitCode::from(1)
}
