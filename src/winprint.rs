//! Impresoras de Windows: la lista de impresoras instaladas (nombre, recurso compartido, puerto,
//! driver) y el envío de bytes en bruto (datatype RAW) a una cola de impresión con `winspool.drv`.
//! Es lo que hace el "Generic / Text Only" o un `copy /b` a la impresora: el driver no toca los
//! bytes. Fuera de Windows la lista está vacía y la cola no existe.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

#[cfg(not(windows))]
use crate::job::JobError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsPrinter {
    pub name: String,
    pub share_name: Option<String>,
    pub shared: bool,
    pub port_name: String,
    pub driver_name: String,
}

const TTL: Duration = Duration::from_secs(60);

/// Lista de impresoras con caché. Leerla de Windows es rápido, pero una impresora de red sin
/// conexión puede hacer esperar al spooler: ningún ticket espera por ello salvo la primera vez.
/// Con la lista caducada se devuelve la guardada y se refresca en segundo plano.
#[derive(Default)]
pub struct Printers {
    cache: Mutex<Option<(Instant, Arc<Vec<WindowsPrinter>>)>>,
    refreshing: AtomicBool,
}

impl Printers {
    /// `force` espera a una lista recién leída (panel, o impresora que no aparece).
    pub async fn list(self: &Arc<Self>, force: bool) -> Result<Arc<Vec<WindowsPrinter>>, String> {
        if !cfg!(windows) {
            return Ok(Arc::default());
        }
        let cached = self.cache.lock().unwrap().clone();
        if !force && let Some((at, list)) = cached {
            if at.elapsed() >= TTL && !self.refreshing.swap(true, Ordering::SeqCst) {
                let me = self.clone();
                tokio::spawn(async move {
                    let _ = me.refresh().await;
                    me.refreshing.store(false, Ordering::SeqCst);
                });
            }
            return Ok(list);
        }
        self.refresh().await
    }

    async fn refresh(&self) -> Result<Arc<Vec<WindowsPrinter>>, String> {
        let list = Arc::new(tokio::task::spawn_blocking(enum_printers).await.map_err(|e| e.to_string())??);
        *self.cache.lock().unwrap() = Some((Instant::now(), list.clone()));
        Ok(list)
    }

    /// Carga la lista al arrancar el agente, para que el primer ticket no espere.
    pub fn warm(self: &Arc<Self>) {
        if cfg!(windows) {
            let me = self.clone();
            tokio::spawn(async move {
                let _ = me.refresh().await;
            });
        }
    }

    pub async fn find_by_share(self: &Arc<Self>, share: &str) -> Option<String> {
        let s = share.to_lowercase();
        let find = |list: &[WindowsPrinter]| {
            list.iter()
                .find(|p| p.share_name.as_deref().is_some_and(|n| n.to_lowercase() == s))
                .or_else(|| list.iter().find(|p| p.name.to_lowercase() == s))
                .map(|p| p.name.clone())
        };
        if let Ok(list) = self.list(false).await
            && let Some(hit) = find(&list)
        {
            return Some(hit);
        }
        // recién instalada o renombrada
        self.list(true).await.ok().and_then(|list| find(&list))
    }
}

#[cfg(not(windows))]
fn enum_printers() -> Result<Vec<WindowsPrinter>, String> {
    Ok(Vec::new())
}

#[cfg(not(windows))]
pub async fn print_raw(_printer: String, _data: Arc<Vec<u8>>) -> Result<(), JobError> {
    Err(JobError::bad_request("La cola de impresión de Windows solo existe en Windows"))
}

#[cfg(windows)]
use win::enum_printers;
#[cfg(windows)]
pub use win::print_raw;

#[cfg(windows)]
mod win {
    use std::sync::Arc;

    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError};
    use windows_sys::Win32::Graphics::Printing::{
        ClosePrinter, DOC_INFO_1W, EndDocPrinter, EndPagePrinter, EnumPrintersW, OpenPrinterW,
        PRINTER_ATTRIBUTE_SHARED, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_HANDLE, PRINTER_INFO_2W,
        StartDocPrinterW, StartPagePrinter, WritePrinter,
    };
    use windows_sys::core::PWSTR;

    use super::WindowsPrinter;
    use crate::job::JobError;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn from_wide(p: PWSTR) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0;
        // SAFETY: cadena terminada en 0 que devuelve el spooler dentro del búfer de EnumPrintersW.
        unsafe {
            while *p.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        }
    }

    pub fn enum_printers() -> Result<Vec<WindowsPrinter>, String> {
        let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
        let mut needed = 0u32;
        let mut count = 0u32;
        // SAFETY: primera llamada sin búfer para saber el tamaño.
        let ok = unsafe { EnumPrintersW(flags, std::ptr::null(), 2, std::ptr::null_mut(), 0, &mut needed, &mut count) };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            if code != ERROR_INSUFFICIENT_BUFFER {
                return Err(format!("No se pudo leer la lista de impresoras (error de Windows {code})"));
            }
        }
        if needed == 0 {
            return Ok(Vec::new());
        }
        // u64 para que las estructuras queden alineadas.
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        let ok = unsafe {
            EnumPrintersW(flags, std::ptr::null(), 2, buf.as_mut_ptr().cast(), needed, &mut needed, &mut count)
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(format!("No se pudo leer la lista de impresoras (error de Windows {code})"));
        }
        // SAFETY: EnumPrintersW ha escrito `count` estructuras PRINTER_INFO_2W al principio del búfer.
        let infos = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<PRINTER_INFO_2W>(), count as usize) };
        Ok(infos
            .iter()
            .map(|p| unsafe {
                let share = from_wide(p.pShareName);
                WindowsPrinter {
                    name: from_wide(p.pPrinterName),
                    share_name: (!share.is_empty()).then_some(share),
                    shared: p.Attributes & PRINTER_ATTRIBUTE_SHARED != 0,
                    port_name: from_wide(p.pPortName),
                    driver_name: from_wide(p.pDriverName),
                }
            })
            .collect())
    }

    /// Las llamadas solo encolan en el spooler y son rápidas, pero bloquean: van fuera de los
    /// hilos que atienden la red.
    pub async fn print_raw(printer: String, data: Arc<Vec<u8>>) -> Result<(), JobError> {
        tokio::task::spawn_blocking(move || print_raw_sync(&printer, &data, "TPV"))
            .await
            .map_err(|e| JobError::failed(e.to_string()))?
    }

    fn fail(message: String) -> JobError {
        // SAFETY: sin parámetros; se llama justo después de la función que ha fallado.
        let code = unsafe { GetLastError() };
        JobError::failed(if code != 0 { format!("{message} (error de Windows {code})") } else { message })
    }

    fn print_raw_sync(printer: &str, data: &[u8], doc_name: &str) -> Result<(), JobError> {
        let name = wide(printer);
        let mut h = PRINTER_HANDLE::default();
        // SAFETY: nombre terminado en 0; `h` recibe el handle, que se cierra siempre más abajo.
        if unsafe { OpenPrinterW(name.as_ptr(), &mut h, std::ptr::null()) } == 0 {
            return Err(fail(format!("No se pudo abrir la impresora «{printer}»")));
        }
        let result = (|| {
            let mut doc = wide(doc_name);
            let mut datatype = wide("RAW");
            let info = DOC_INFO_1W {
                pDocName: doc.as_mut_ptr(),
                pOutputFile: std::ptr::null_mut(),
                pDatatype: datatype.as_mut_ptr(),
            };
            if unsafe { StartDocPrinterW(h, 1, &info) } == 0 {
                return Err(fail(format!("La impresora «{printer}» no aceptó el trabajo")));
            }
            let page = (|| {
                if unsafe { StartPagePrinter(h) } == 0 {
                    return Err(fail(format!("La impresora «{printer}» no aceptó la página")));
                }
                let mut written = 0u32;
                let ok = unsafe { WritePrinter(h, data.as_ptr().cast(), data.len() as u32, &mut written) };
                if ok == 0 || written as usize != data.len() {
                    return Err(fail(format!(
                        "Escritura incompleta en «{printer}» ({written} de {} bytes)",
                        data.len()
                    )));
                }
                unsafe { EndPagePrinter(h) };
                Ok(())
            })();
            unsafe { EndDocPrinter(h) };
            page
        })();
        unsafe { ClosePrinter(h) };
        result
    }
}
