//! Protocolo entre el agente y Laravel (`/api/print-agent/*`). Ver `docs/protocolo.md`.

use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub struct ClaimedJob {
    pub id: String,
    pub claim_token: String,
    pub printer_id: Option<String>,
    pub created_at: String,
    /// El mismo JSON que acepta la API local: `{ connection, lines, action }`
    pub payload: Value,
}

#[derive(Clone, Debug, Serialize)]
pub struct AckRequest {
    pub id: String,
    pub claim_token: String,
    /// `printed` o `error`
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HeartbeatRequest {
    pub version: String,
    pub machine: String,
    pub uptime: u64,
    pub in_flight: usize,
    pub printed: u64,
    pub failed: u64,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PairResponse {
    pub agent_id: String,
    pub token: String,
    pub tpv_id: String,
    pub tpv_name: Option<String>,
}

pub fn parse_claim_response(v: &Value) -> Result<Vec<ClaimedJob>, String> {
    let jobs = v.get("jobs").and_then(Value::as_array).ok_or("Respuesta de /claim no válida")?;
    jobs.iter()
        .map(|j| {
            let (Some(id), Some(claim_token)) =
                (j.get("id").and_then(Value::as_str), j.get("claim_token").and_then(Value::as_str))
            else {
                return Err("Trabajo sin id o claim_token".to_string());
            };
            // La columna `payload` puede llegar como cadena JSON (longtext). Si no es JSON válido se
            // deja como está: el trabajo falla al leerlo y se confirma como error, sin bloquear la
            // cola (la versión en Node rechazaba toda la respuesta y volvía a pedirla sin fin).
            let payload = match j.get("payload") {
                Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone())),
                Some(v) => v.clone(),
                None => Value::Null,
            };
            Ok(ClaimedJob {
                id: id.to_string(),
                claim_token: claim_token.to_string(),
                printer_id: j.get("printer_id").and_then(Value::as_str).map(String::from),
                created_at: j.get("created_at").and_then(Value::as_str).unwrap_or_default().to_string(),
                payload,
            })
        })
        .collect()
}

pub fn parse_pair_response(v: &Value) -> Result<PairResponse, String> {
    let get = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
    let need = |k: &str| get(k).ok_or_else(|| format!("Respuesta de vinculación sin {k}"));
    Ok(PairResponse {
        agent_id: need("agent_id")?,
        token: need("token")?,
        tpv_id: need("tpv_id")?,
        tpv_name: get("tpv_name"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn payload_como_cadena_json() {
        let jobs =
            parse_claim_response(&json!({ "jobs": [{ "id": "a", "claim_token": "t", "payload": "{\"lines\":[]}" }] }))
                .unwrap();
        assert_eq!(jobs[0].payload, json!({ "lines": [] }));
    }

    #[test]
    fn payload_que_no_es_json_no_bloquea_la_respuesta() {
        let jobs =
            parse_claim_response(&json!({ "jobs": [{ "id": "a", "claim_token": "t", "payload": "{roto" }] })).unwrap();
        assert_eq!(jobs[0].payload, json!("{roto"));
    }

    #[test]
    fn rechaza_respuestas_sin_jobs_o_sin_id() {
        assert!(parse_claim_response(&json!({})).is_err());
        assert!(parse_claim_response(&json!({ "jobs": [{ "claim_token": "t" }] })).is_err());
    }
}
