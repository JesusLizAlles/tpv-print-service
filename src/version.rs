/// Versión de `Cargo.toml`. El CI comprueba que coincide con la etiqueta `vX.Y.Z` de la Release.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PRODUCT: &str = "TPV Print Service";
/// Repositorio público del que se descargan las actualizaciones
pub const REPO: &str = "JesusLizAlles/tpv-print-service";
/// Nombre del servicio de Windows
pub const SERVICE_ID: &str = "TPVPrintService";

pub fn user_agent() -> String {
    format!("tpv-print-service/{VERSION}")
}
