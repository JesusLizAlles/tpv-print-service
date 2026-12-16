//! Agente de impresión del TPV de SET Hotels.
//!
//! El ejecutable del servicio (`src/bin/service.rs`) y el icono de la bandeja (`src/bin/tray`)
//! comparten esta biblioteca. Cada módulo corresponde a una pieza del agente:
//!
//! | Módulo | |
//! |---|---|
//! | [`escpos`] | Comandos ESC/POS, imágenes a 1 bit e intérprete para la vista previa |
//! | [`job`] | Formato de los trabajos y render a bytes |
//! | [`transports`] | TCP, fichero y cola de Windows |
//! | [`winprint`] | `winspool.drv` y lista de impresoras de Windows |
//! | [`agent`] | Cliente de la cola del servidor |
//! | [`server`] | API local y panel (`src/admin/index.html`) |
//! | [`updater`] | Actualizaciones desde GitHub Releases |
//! | [`app`] | Arranque y parada del agente |

pub mod agent;
pub mod app;
pub mod config;
pub mod escpos;
pub mod history;
pub mod job;
pub mod log;
pub mod printer;
pub mod server;
#[cfg(windows)]
pub mod service;
pub mod tls;
pub mod transports;
pub mod updater;
pub mod util;
pub mod version;
pub mod winprint;

/// Proveedor criptográfico de rustls: `ring`, el mismo que usa rcgen para el certificado local.
///
/// rustls lo marca como obsoleto desde la 0.23.48 porque no tiene intercambio de claves
/// post-cuántico; su alternativa (aws-lc-rs) necesita CMake y NASM para compilar en Windows. Para
/// la API local en 127.0.0.1 y las llamadas al TPV y a GitHub, `ring` basta. Si un día rustls lo
/// retira, el cambio está solo aquí.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub fn crypto_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    std::sync::Arc::new(ring_provider())
}

/// rustls necesita un proveedor por proceso (reqwest lo usa). Se puede llamar varias veces.
pub fn init_crypto() {
    let _ = ring_provider().install_default();
}

/// Cliente HTTP del agente: cola del servidor, imágenes de los tickets y GitHub. Valida los
/// certificados con el almacén del sistema (en Windows, el mismo que usa el navegador).
pub fn http_client() -> reqwest::Client {
    init_crypto();
    reqwest::Client::builder()
        .user_agent(version::user_agent())
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()
        .expect("cliente HTTP")
}
