//! Últimos trabajos impresos (o simulados), con los bytes exactos enviados, para la vista previa del
//! panel. Solo en memoria: los tickets llevan datos de clientes y no se guardan en disco; se pierden
//! al reiniciar el servicio.

use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::job::{Action, PrintJob};
use crate::util::now_iso;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum JobSource {
    #[serde(rename = "web")]
    Web,
    #[serde(rename = "cola")]
    Cola,
    #[serde(rename = "prueba")]
    Prueba,
    #[serde(rename = "vista-previa")]
    VistaPrevia,
}

impl JobSource {
    pub fn as_str(self) -> &'static str {
        match self {
            JobSource::Web => "web",
            JobSource::Cola => "cola",
            JobSource::Prueba => "prueba",
            JobSource::VistaPrevia => "vista-previa",
        }
    }
}

#[derive(Clone, Debug)]
pub struct JobRecord {
    pub id: String,
    pub at: String,
    pub source: JobSource,
    pub target: String,
    pub ok: bool,
    pub error: Option<String>,
    pub ms: u64,
    /// No se envió a la impresora (modo simulación, conexión «preview» o vista previa)
    pub simulated: bool,
    pub job: PrintJob,
    pub bytes: Option<Arc<Vec<u8>>>,
}

pub struct NewRecord {
    pub source: JobSource,
    pub target: String,
    pub ok: bool,
    pub error: Option<String>,
    pub ms: u64,
    pub simulated: bool,
    pub job: PrintJob,
    pub bytes: Option<Arc<Vec<u8>>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSummary {
    pub id: String,
    pub at: String,
    pub source: JobSource,
    pub target: String,
    pub ok: bool,
    pub error: Option<String>,
    pub ms: u64,
    pub simulated: bool,
    pub action: Action,
    pub title: String,
    pub lines: usize,
    pub bytes: usize,
}

const MAX_ITEMS: usize = 50;
const MAX_BYTES_PER_JOB: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub struct JobHistory {
    items: Mutex<Vec<JobRecord>>,
}

impl JobHistory {
    pub fn add(&self, rec: NewRecord) -> JobRecord {
        let full = JobRecord {
            id: uuid::Uuid::new_v4().to_string(),
            at: now_iso(),
            source: rec.source,
            target: rec.target,
            ok: rec.ok,
            error: rec.error,
            ms: rec.ms,
            simulated: rec.simulated,
            job: rec.job,
            bytes: rec.bytes.filter(|b| b.len() <= MAX_BYTES_PER_JOB),
        };
        let mut items = self.items.lock().unwrap();
        items.push(full.clone());
        if items.len() > MAX_ITEMS {
            items.remove(0);
        }
        full
    }

    pub fn get(&self, id: &str) -> Option<JobRecord> {
        self.items.lock().unwrap().iter().find(|r| r.id == id).cloned()
    }

    pub fn list(&self) -> Vec<JobSummary> {
        self.items.lock().unwrap().iter().rev().map(summarize).collect()
    }

    pub fn clear(&self) {
        self.items.lock().unwrap().clear();
    }
}

pub fn summarize(r: &JobRecord) -> JobSummary {
    JobSummary {
        id: r.id.clone(),
        at: r.at.clone(),
        source: r.source,
        target: r.target.clone(),
        ok: r.ok,
        error: r.error.clone(),
        ms: r.ms,
        simulated: r.simulated,
        action: r.job.action,
        title: job_title(&r.job),
        lines: r.job.lines.len(),
        bytes: r.bytes.as_ref().map_or(0, |b| b.len()),
    }
}

/// Primera línea de texto con contenido, para reconocer el ticket en la lista.
pub fn job_title(job: &PrintJob) -> String {
    if job.action == Action::OpenCash {
        return "Abrir cajón".into();
    }
    for l in &job.lines {
        if l.kind == "text" {
            for raw in l.content.split('\n') {
                let t = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                if !t.is_empty() && !t.chars().all(|c| matches!(c, '-' | '=' | '_' | '*' | '.') || c.is_whitespace()) {
                    return t.chars().take(80).collect();
                }
            }
        }
        if (l.kind == "url_image" || l.kind == "image") && !l.content.is_empty() {
            return "Ticket en imagen".into();
        }
    }
    "Sin texto".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::parse_job;
    use serde_json::json;

    #[test]
    fn titulo_primera_linea_con_contenido() {
        let t = |v| job_title(&parse_job(&v).unwrap());
        let c = json!({ "type": "x", "params": "x" });
        assert_eq!(
            t(
                json!({ "connection": c, "lines": [{ "type": "text", "content": "------\n" }, { "type": "text", "content": "  Ticket 7165 \n" }] })
            ),
            "Ticket 7165"
        );
        assert_eq!(t(json!({ "connection": c, "action": "open_cash" })), "Abrir cajón");
        assert_eq!(
            t(json!({ "connection": c, "lines": [{ "type": "text", "content": "COCINA\nMesa 4\n" }] })),
            "COCINA"
        );
    }

    #[test]
    fn guarda_los_ultimos_50() {
        let h = JobHistory::default();
        let job = parse_job(&json!({ "connection": { "type": "x", "params": "x" } })).unwrap();
        for i in 0..60 {
            h.add(NewRecord {
                source: JobSource::Web,
                target: format!("t{i}"),
                ok: true,
                error: None,
                ms: 0,
                simulated: false,
                job: job.clone(),
                bytes: None,
            });
        }
        let list = h.list();
        assert_eq!(list.len(), 50);
        assert_eq!(list[0].target, "t59");
    }
}
