//! Punto único para imprimir un trabajo, venga de la web del TPV, de la cola o del panel. Cada
//! trabajo queda en el historial ([`crate::history`]) con los bytes enviados, para la vista previa.

use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;

use crate::config::Config;
use crate::history::{JobHistory, JobSource, NewRecord};
use crate::job::{FetchImage, JobError, PrintJob, RenderOptions, render_job};
use crate::log;
use crate::transports::{SerialQueues, describe_target, resolve_target, send};
use crate::util::ms;
use crate::winprint::Printers;

#[derive(Clone, Debug)]
pub struct PrintResult {
    pub target: String,
    pub bytes: usize,
    pub ms: u64,
    pub simulated: bool,
    pub history_id: String,
}

#[derive(Clone, Copy, Debug)]
pub struct PrintOptions {
    pub source: JobSource,
    /// Solo genera los bytes y los guarda para la vista previa, sin tocar la impresora
    pub preview_only: bool,
}

impl PrintOptions {
    pub fn from(source: JobSource) -> Self {
        PrintOptions { source, preview_only: false }
    }
}

/// Lo que necesita la impresión: compartido por la API local y la cola.
pub struct Printer {
    pub fetch_image: FetchImage,
    pub history: Arc<JobHistory>,
    pub queues: SerialQueues,
    pub printers: Arc<Printers>,
}

const SIMULATED_TARGET: &str = "vista previa (sin imprimir)";

impl Printer {
    pub fn new(fetch_image: FetchImage, history: Arc<JobHistory>, printers: Arc<Printers>) -> Self {
        Printer { fetch_image, history, queues: SerialQueues::default(), printers }
    }

    pub async fn print(&self, job: PrintJob, cfg: &Config, opts: PrintOptions) -> Result<PrintResult, JobError> {
        let started = Instant::now();
        let simulated = opts.preview_only || cfg.is_simulating(Utc::now()) || job.connection.kind == "preview";

        // El turno en la cola de la impresora se coge al llegar, para respetar el orden de llegada,
        // pero el render (que puede descargar imágenes) empieza ya en paralelo y no espera a los
        // anteriores.
        let render_opts = RenderOptions {
            codepage: cfg.codepage,
            max_image_width: cfg.max_image_width as usize,
            fetch_image: self.fetch_image.clone(),
        };
        let render_job_copy = job.clone();
        let rendering = tokio::spawn(async move { render_job(&render_job_copy, &render_opts).await.map(Arc::new) });
        let rendered = async { rendering.await.map_err(|e| JobError::failed(e.to_string()))? };

        let mut bytes: Option<Arc<Vec<u8>>> = None;
        let mut target = if simulated {
            SIMULATED_TARGET.to_string()
        } else {
            format!("{}: {}", job.connection.kind, job.connection.params)
        };
        let result: Result<(), JobError> = if simulated {
            match rendered.await {
                Ok(b) => {
                    bytes = Some(b);
                    if opts.source != JobSource::VistaPrevia {
                        log::warn(
                            log::Source::Local,
                            format!("Simulación: trabajo de {} guardado sin imprimir", opts.source.as_str()),
                        );
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        } else {
            let key = format!("{}|{}", job.connection.kind, job.connection.params.to_lowercase());
            self.queues
                .run(&key, async {
                    let t = resolve_target(&job.connection, &self.printers).await?;
                    target = describe_target(&t);
                    let b = rendered.await?;
                    bytes = Some(b.clone());
                    send(&t, b).await
                })
                .await
        };

        let elapsed = ms(started.elapsed());
        match result {
            Err(e) => {
                self.history.add(NewRecord {
                    source: opts.source,
                    target,
                    ok: false,
                    error: Some(e.message.clone()),
                    ms: elapsed,
                    simulated,
                    job,
                    bytes,
                });
                Err(e)
            }
            Ok(()) => {
                let n = bytes.as_ref().map_or(0, |b| b.len());
                let rec = self.history.add(NewRecord {
                    source: opts.source,
                    target: target.clone(),
                    ok: true,
                    error: None,
                    ms: elapsed,
                    simulated,
                    job,
                    bytes,
                });
                Ok(PrintResult { target, bytes: n, ms: elapsed, simulated, history_id: rec.id })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::parse_job;
    use serde_json::json;

    fn printer() -> Printer {
        let no_images: FetchImage = Arc::new(|_| Box::pin(async { Ok(Vec::new()) }));
        Printer::new(no_images, Arc::new(JobHistory::default()), Arc::new(Printers::default()))
    }

    fn job() -> PrintJob {
        parse_job(&json!({ "connection": { "type": "lan", "params": "127.0.0.1:1" }, "lines": [{ "type": "text", "content": "Mesa 7 · 1 café\n" }] }))
            .unwrap()
    }

    #[tokio::test]
    async fn en_simulacion_no_toca_la_impresora_y_guarda_los_bytes() {
        let p = printer();
        let cfg = Config {
            simulate_until: Some(crate::util::iso(Utc::now() + chrono::Duration::minutes(1))),
            ..Config::default()
        };
        let r = p.print(job(), &cfg, PrintOptions::from(JobSource::Web)).await.unwrap();
        assert!(r.simulated);
        let rec = &p.history.list()[0];
        assert!(rec.ok && rec.simulated);
        assert_eq!((rec.source, rec.title.as_str()), (JobSource::Web, "Mesa 7 · 1 café"));
        assert!(rec.bytes > 0);
    }

    #[tokio::test]
    async fn la_simulacion_caducada_vuelve_a_imprimir() {
        let p = printer();
        let cfg = Config {
            simulate_until: Some(crate::util::iso(Utc::now() - chrono::Duration::seconds(1))),
            ..Config::default()
        };
        let e = p.print(job(), &cfg, PrintOptions::from(JobSource::Cola)).await.unwrap_err();
        assert!(e.message.contains("rechazada"), "{}", e.message);
        let rec = &p.history.list()[0];
        assert!(!rec.ok && !rec.simulated);
        assert_eq!((rec.source, rec.target.as_str()), (JobSource::Cola, "127.0.0.1:1"));
    }
}
