//! Ids de trabajos ya impresos (los últimos 1.000), en disco. Si se pierde una confirmación y el
//! servidor vuelve a entregar el trabajo, el agente lo reconoce y no lo imprime dos veces.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use crate::util::write_atomic;

const MAX: usize = 1000;

pub struct PrintedJournal {
    file: PathBuf,
    state: Mutex<(VecDeque<String>, HashSet<String>)>,
}

impl PrintedJournal {
    pub fn open(file: PathBuf) -> Self {
        // sin fichero o corrupto: se empieza vacío
        let ids: Vec<String> =
            std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let ids: VecDeque<String> = ids.into_iter().rev().take(MAX).rev().collect();
        let set = ids.iter().cloned().collect();
        PrintedJournal { file, state: Mutex::new((ids, set)) }
    }

    pub fn has(&self, id: &str) -> bool {
        self.state.lock().unwrap().1.contains(id)
    }

    /// Se anota justo después de imprimir y antes de confirmar. Escritura atómica.
    pub fn add(&self, id: &str) -> std::io::Result<()> {
        let mut st = self.state.lock().unwrap();
        if st.1.contains(id) {
            return Ok(());
        }
        st.0.push_back(id.to_string());
        st.1.insert(id.to_string());
        while st.0.len() > MAX {
            if let Some(old) = st.0.pop_front() {
                st.1.remove(&old);
            }
        }
        let json = serde_json::to_vec(&st.0).unwrap_or_default();
        write_atomic(&self.file, &json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sobrevive_a_un_reinicio() {
        let file = std::env::temp_dir().join(format!("tpvprint-{}", uuid::Uuid::new_v4())).join("printed.json");
        PrintedJournal::open(file.clone()).add("job-x").unwrap();
        assert!(PrintedJournal::open(file).has("job-x"));
    }

    #[test]
    fn guarda_los_ultimos_1000() {
        let file = std::env::temp_dir().join(format!("tpvprint-{}", uuid::Uuid::new_v4())).join("printed.json");
        let j = PrintedJournal::open(file);
        for i in 0..1005 {
            j.add(&format!("j{i}")).unwrap();
        }
        assert!(!j.has("j4"));
        assert!(j.has("j5") && j.has("j1004"));
    }
}
