//! Formato de un trabajo de impresión. Es el mismo JSON que el TPV enviaba al servicio Python:
//!   `{ connection: { type, params }, lines: [{ type, content }], action: 'print' | 'open_cash' }`
//! y el mismo que viaja en la columna `payload` de la tabla `impresiones`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::escpos::image::image_to_raster;
use crate::escpos::{Align, Codepage, EscPosEncoder};
use crate::util::{js_number, js_string, js_trim};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    /// file | usb | serial | lan | tcp | ip | windows | preview
    #[serde(rename = "type")]
    pub kind: String,
    pub params: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobLine {
    #[serde(rename = "type")]
    pub kind: String,
    pub content: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Print,
    OpenCash,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrintJob {
    pub connection: Connection,
    pub lines: Vec<JobLine>,
    pub action: Action,
}

/// Error de un trabajo. `status` es el código HTTP de la API local: 400 si el trabajo está mal
/// formado, 502 si falló la impresora o la descarga de una imagen.
#[derive(Clone, Debug, PartialEq)]
pub struct JobError {
    pub message: String,
    pub status: u16,
}

impl JobError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        JobError { message: message.into(), status: 400 }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        JobError { message: message.into(), status: 502 }
    }
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JobError {}

const MAX_LINES: usize = 5000;

pub fn parse_job(input: &Value) -> Result<PrintJob, JobError> {
    let Some(obj) = input.as_object() else {
        return Err(JobError::bad_request("El cuerpo debe ser un objeto JSON"));
    };
    let conn = obj.get("connection").and_then(Value::as_object);
    let (Some(kind), Some(params)) = (
        conn.and_then(|c| c.get("type")).and_then(Value::as_str),
        conn.and_then(|c| c.get("params")).and_then(Value::as_str),
    ) else {
        return Err(JobError::bad_request("Falta connection.type o connection.params"));
    };
    let action = match obj.get("action") {
        None => Action::Print,
        Some(Value::String(s)) if s == "print" => Action::Print,
        Some(Value::String(s)) if s == "open_cash" => Action::OpenCash,
        Some(other) => return Err(JobError::bad_request(format!("Acción desconocida: {}", js_string(other)))),
    };
    let raw_lines = match obj.get("lines") {
        None => &[][..],
        Some(Value::Array(a)) => a.as_slice(),
        Some(_) => return Err(JobError::bad_request("lines debe ser una lista")),
    };
    if raw_lines.len() > MAX_LINES {
        return Err(JobError::bad_request(format!("Demasiadas líneas (máximo {MAX_LINES})")));
    }
    let mut lines = Vec::with_capacity(raw_lines.len());
    for (i, l) in raw_lines.iter().enumerate() {
        let Some(kind) = l.as_object().and_then(|o| o.get("type")).and_then(Value::as_str) else {
            return Err(JobError::bad_request(format!("Línea {i} sin tipo")));
        };
        let content = match l.get("content") {
            None | Some(Value::Null) => String::new(),
            Some(v) => js_string(v),
        };
        lines.push(JobLine { kind: kind.to_string(), content });
    }
    Ok(PrintJob {
        connection: Connection { kind: js_trim(kind).to_lowercase(), params: js_trim(params).to_string() },
        lines,
        action,
    })
}

/// Descarga de las imágenes de los tickets; en los tests se sustituye por una función que no sale
/// a la red.
pub type FetchImage =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, JobError>> + Send>> + Send + Sync>;

pub struct RenderOptions {
    pub codepage: Codepage,
    pub max_image_width: usize,
    pub fetch_image: FetchImage,
}

/// Traduce el trabajo a bytes ESC/POS. Los tipos de línea desconocidos se ignoran, como antes.
pub async fn render_job(job: &PrintJob, opts: &RenderOptions) -> Result<Vec<u8>, JobError> {
    let mut enc = EscPosEncoder::new(opts.codepage);
    enc.initialize();

    if job.action == Action::OpenCash {
        return Ok(enc.open_cash_drawer().encode());
    }

    enc.align(Align::Center); // el servicio Python centraba todo por defecto
    for line in &job.lines {
        match line.kind.as_str() {
            "text" => {
                enc.text(&line.content);
            }
            "setJustification" => {
                enc.align(to_align(&line.content));
            }
            "url_image" | "image" => {
                if line.content.is_empty() {
                    continue;
                }
                let img = (opts.fetch_image)(line.content.clone()).await?;
                let max = opts.max_image_width;
                // El tramado es cálculo puro: fuera de los hilos que atienden la red.
                let raster = tokio::task::spawn_blocking(move || image_to_raster(&img, max, true))
                    .await
                    .map_err(|e| JobError::failed(e.to_string()))?
                    .map_err(|e| JobError::failed(format!("No se pudo procesar la imagen {}: {e}", line.content)))?;
                enc.image(&raster);
            }
            "qr" | "qr_code" => {
                enc.qr(&line.content, 5).map_err(JobError::failed)?;
            }
            "feed" => {
                let n = js_number(&line.content);
                enc.feed(if n.is_nan() || n == 0.0 { 1.0 } else { n });
            }
            "open_cash" => {
                enc.open_cash_drawer();
            }
            _ => {}
        }
    }
    Ok(enc.cut().encode())
}

fn to_align(v: &str) -> Align {
    match js_trim(v).to_lowercase().as_str() {
        "center" => Align::Center,
        "right" => Align::Right,
        _ => Align::Left,
    }
}

const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Descarga una imagen por http(s), con 15 s de tiempo máximo y 8 MB de tamaño máximo.
pub async fn fetch_image(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, JobError> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| JobError::bad_request(format!("URL de imagen no válida: {url}")))?;
    if parsed.scheme() != "https" && parsed.scheme() != "http" {
        return Err(JobError::bad_request(format!("Solo se admiten imágenes por http(s): {url}")));
    }
    let fail = |e: &dyn std::fmt::Display| JobError::failed(format!("No se pudo descargar la imagen {url}: {e}"));
    let download = async {
        let mut res = client.get(parsed).send().await.map_err(|e| fail(&describe_http_error(&e)))?;
        if !res.status().is_success() {
            return Err(JobError::failed(format!("La imagen {url} respondió {}", res.status().as_u16())));
        }
        if res.content_length().unwrap_or(0) > MAX_IMAGE_BYTES as u64 {
            return Err(JobError::failed(format!("La imagen {url} supera 8 MB")));
        }
        let mut buf = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| fail(&describe_http_error(&e)))? {
            buf.extend_from_slice(&chunk);
            if buf.len() > MAX_IMAGE_BYTES {
                return Err(JobError::failed(format!("La imagen {url} supera 8 MB")));
            }
        }
        Ok(buf)
    };
    tokio::time::timeout(Duration::from_secs(15), download).await.map_err(|_| fail(&"tiempo agotado"))?
}

/// Mensaje legible de un error de reqwest, con la causa (conexión rechazada, DNS, certificado…).
pub fn describe_http_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "tiempo agotado".into();
    }
    let mut msg = if e.is_connect() { "no se pudo conectar".to_string() } else { "error de red".to_string() };
    let mut source = std::error::Error::source(e);
    let mut last = String::new();
    while let Some(s) = source {
        last = s.to_string();
        source = s.source();
    }
    if !last.is_empty() {
        msg.push_str(&format!(" ({last})"));
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::escpos::image::tests::make_png;
    use serde_json::json;

    fn base() -> Value {
        json!({ "connection": { "type": "FILE", "params": " \\\\PC\\tickets " }, "lines": [] })
    }

    fn with(mut v: Value, key: &str, val: Value) -> Value {
        v[key] = val;
        v
    }

    pub fn png_fetcher(png: Vec<u8>) -> FetchImage {
        Arc::new(move |_| {
            let png = png.clone();
            Box::pin(async move { Ok(png) })
        })
    }

    #[test]
    fn acepta_el_formato_del_tpv_y_normaliza_la_conexion() {
        let job = parse_job(&with(base(), "lines", json!([{ "type": "text", "content": "hola" }]))).unwrap();
        assert_eq!(job.connection, Connection { kind: "file".into(), params: "\\\\PC\\tickets".into() });
        assert_eq!(job.action, Action::Print);
    }

    #[test]
    fn action_opcional_y_content_null() {
        let job = parse_job(&with(base(), "lines", json!([{ "type": "text", "content": null }]))).unwrap();
        assert_eq!(job.action, Action::Print);
        assert_eq!(job.lines[0].content, "");
    }

    #[test]
    fn rechaza_lo_mal_formado() {
        for (input, msg) in [
            (json!(null), "objeto JSON"),
            (json!({ "lines": [] }), "connection"),
            (with(base(), "action", json!("borrar")), "Acción desconocida: borrar"),
            (with(base(), "action", json!(null)), "Acción desconocida: null"),
            (with(base(), "lines", json!("x")), "lista"),
            (with(base(), "lines", json!([{ "content": "x" }])), "Línea 0 sin tipo"),
        ] {
            let e = parse_job(&input).unwrap_err();
            assert!(e.message.contains(msg), "{input}: {}", e.message);
            assert_eq!(e.status, 400);
        }
    }

    #[tokio::test]
    async fn open_cash_solo_envia_el_pulso() {
        let opts = RenderOptions {
            codepage: Codepage::Cp858,
            max_image_width: 576,
            fetch_image: png_fetcher(make_png(16, 2)),
        };
        let out = render_job(&parse_job(&with(base(), "action", json!("open_cash"))).unwrap(), &opts).await.unwrap();
        assert_eq!(out, [0x1b, 0x40, 0x1b, 0x74, 19, 0x1b, 0x70, 0x00, 0x19, 0xfa]);
    }

    #[tokio::test]
    async fn centra_justifica_imprime_imagenes_y_corta() {
        let opts = RenderOptions {
            codepage: Codepage::Cp858,
            max_image_width: 576,
            fetch_image: png_fetcher(make_png(16, 2)),
        };
        let job = parse_job(&with(
            base(),
            "lines",
            json!([
                { "type": "url_image", "content": "https://tpv/ticket/1/image" },
                { "type": "setJustification", "content": "right" },
                { "type": "text", "content": "Total 3,00 €\n" },
                { "type": "tipo_desconocido", "content": "x" }
            ]),
        ))
        .unwrap();
        let out = render_job(&job, &opts).await.unwrap();
        assert_eq!(&out[5..8], [0x1b, 0x61, 1]);
        assert!(out.windows(8).any(|w| w == [0x1d, 0x76, 0x30, 0x00, 2, 0, 2, 0]));
        assert!(out.windows(3).any(|w| w == [0x1b, 0x61, 2]));
        assert_eq!(&out[out.len() - 3..], [0x1d, 0x56, 0x00]);
    }

    #[tokio::test]
    async fn un_fallo_de_imagen_hace_fallar_el_trabajo() {
        let failing: FetchImage = Arc::new(|_| Box::pin(async { Err(JobError::failed("404")) }));
        let opts = RenderOptions { codepage: Codepage::Cp858, max_image_width: 576, fetch_image: failing };
        let job = parse_job(&with(base(), "lines", json!([{ "type": "url_image", "content": "https://x" }]))).unwrap();
        assert_eq!(render_job(&job, &opts).await.unwrap_err().message, "404");
    }

    #[tokio::test]
    async fn urls_de_imagen_no_validas() {
        let client = crate::http_client();
        assert_eq!(fetch_image(&client, "no es una url").await.unwrap_err().status, 400);
        assert!(fetch_image(&client, "file:///etc/passwd").await.unwrap_err().message.contains("http(s)"));
    }
}
