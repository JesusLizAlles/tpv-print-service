//! API local: compatible con la web del TPV y con el panel protegido.

mod common;

use std::sync::Arc;

use common::{start_server, test_config};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tpvprint::config::{Config, ServerLink};
use tpvprint::escpos::Codepage;
use tpvprint::job::JobError;

fn job() -> Value {
    json!({ "connection": { "type": "file", "params": "x" }, "lines": [{ "type": "text", "content": "hola" }], "action": "print" })
}

fn client() -> reqwest::Client {
    tpvprint::http_client()
}

#[tokio::test]
async fn post_imprime_y_responde_ok_con_cors_abierto() {
    let s = start_server(test_config(), None, None).await;
    let res = client()
        .post(format!("{}/", s.base))
        .header("origin", "https://tpv.example.com")
        .json_body(&job())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["access-control-allow-origin"], "*");
    let body: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(s.printed.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn devuelve_el_error_real_de_la_impresora() {
    let s = start_server(test_config(), Some(Arc::new(|_| Err(JobError::failed("Sin papel")))), None).await;
    let res = client().post(format!("{}/", s.base)).json_body(&job()).send().await.unwrap();
    assert_eq!(res.status(), 502);
    assert_eq!(res.text().await.unwrap(), r#"{"ok":false,"error":"Sin papel"}"#);
}

#[tokio::test]
async fn json_mal_formado_400() {
    let s = start_server(test_config(), None, None).await;
    let res = client()
        .post(format!("{}/", s.base))
        .header("content-type", "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    let res =
        client().post(format!("{}/", s.base)).header("content-type", "image/png").body("{}").send().await.unwrap();
    assert_eq!(res.status(), 400);
}

#[tokio::test]
async fn con_origenes_restringidos_rechaza_los_demas() {
    let cfg = Config { allowed_origins: vec!["https://tpv.example.com".into()], ..test_config() };
    let s = start_server(cfg, None, None).await;
    let ok =
        client().get(format!("{}/health", s.base)).header("origin", "https://tpv.example.com").send().await.unwrap();
    assert_eq!(ok.headers()["access-control-allow-origin"], "https://tpv.example.com");
    assert_eq!(ok.headers()["vary"], "Origin");
    let ko = client()
        .post(format!("{}/", s.base))
        .header("origin", "https://otro.example")
        .json_body(&job())
        .send()
        .await
        .unwrap();
    assert_eq!(ko.status(), 403);
}

#[tokio::test]
async fn responde_la_peticion_previa_de_red_privada_de_chrome() {
    let s = start_server(test_config(), None, None).await;
    let res = client()
        .request(reqwest::Method::OPTIONS, format!("{}/", s.base))
        .header("origin", "https://tpv.example.com")
        .header("access-control-request-method", "POST")
        .header("access-control-request-private-network", "true")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 204);
    assert_eq!(res.headers()["access-control-allow-private-network"], "true");
}

#[tokio::test]
async fn health() {
    let s = start_server(test_config(), None, None).await;
    let body: Value =
        serde_json::from_str(&client().get(format!("{}/health", s.base)).send().await.unwrap().text().await.unwrap())
            .unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["name"], "TPV Print Service");
    assert_eq!(body["queue"]["state"], "sin-vincular");
}

#[tokio::test]
async fn sirve_el_panel_y_su_estado_sin_el_token() {
    let server = ServerLink {
        url: "https://tpv".into(),
        agent_id: "a".into(),
        token: "SECRETO".into(),
        tpv_id: "t".into(),
        tpv_name: "Barra".into(),
    };
    let s = start_server(Config { server: Some(server), ..test_config() }, None, None).await;
    let admin = client().get(format!("{}/admin", s.base)).send().await.unwrap();
    assert_eq!(admin.headers()["x-frame-options"], "DENY");
    assert!(admin.text().await.unwrap().contains("TPV Print Service"));
    let state = client().get(format!("{}/api/admin/state", s.base)).send().await.unwrap().text().await.unwrap();
    assert!(state.contains("Barra"));
    assert!(!state.contains("SECRETO"));
}

#[tokio::test]
async fn rechaza_llamadas_a_la_api_del_panel_desde_otra_web() {
    let s = start_server(test_config(), None, None).await;
    let res = client()
        .post(format!("{}/api/admin/unpair", s.base))
        .header("origin", "https://evil.example")
        .json_body(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    let res = client()
        .post(format!("{}/api/admin/unpair", s.base))
        .header("origin", &s.base)
        .header("sec-fetch-site", "cross-site")
        .json_body(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
}

#[tokio::test]
async fn guarda_la_configuracion_y_valida_el_puerto() {
    let s = start_server(test_config(), None, None).await;
    let post = |body: Value| {
        client().post(format!("{}/api/admin/config", s.base)).header("origin", &s.base).json_body(&body).send()
    };
    assert_eq!(post(json!({ "port": 70000 })).await.unwrap().status(), 400);
    assert_eq!(post(json!({ "codepage": "utf8" })).await.unwrap().status(), 400);
    let ok: Value = serde_json::from_str(
        &post(json!({ "codepage": "cp850", "autoUpdate": false })).await.unwrap().text().await.unwrap(),
    )
    .unwrap();
    assert_eq!(ok, json!({ "ok": true, "restart": false, "port": 3000 }));
    let cfg = s.config.get();
    assert_eq!((cfg.codepage, cfg.updates.auto), (Codepage::Cp850, false));
}

#[tokio::test]
async fn simulacion_y_vista_previa_desde_el_panel() {
    let s = start_server(test_config(), None, None).await;
    let post = |route: &str, body: Value| {
        client().post(format!("{}/api/admin/{route}", s.base)).header("origin", &s.base).json_body(&body).send()
    };
    assert_eq!(post("simulate", json!({ "minutes": 7 })).await.unwrap().status(), 400);
    let r: Value =
        serde_json::from_str(&post("simulate", json!({ "minutes": 30 })).await.unwrap().text().await.unwrap()).unwrap();
    assert!(r["simulateUntil"].is_string());
    assert!(s.config.get().simulate_until.is_some());
    let r: Value =
        serde_json::from_str(&post("simulate", json!({ "minutes": "0" })).await.unwrap().text().await.unwrap())
            .unwrap();
    assert_eq!(r["simulateUntil"], Value::Null);
    assert_eq!(post("preview", json!({ "job": { "lines": [] } })).await.unwrap().status(), 400);
    assert_eq!(post("nada", json!({})).await.unwrap().status(), 404);
}

#[tokio::test]
async fn no_sirve_el_panel_si_el_host_no_es_local() {
    let s = start_server(test_config(), None, None).await;
    let mut stream = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let req = format!("GET /admin HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: close\r\n\r\n", s.addr.port());
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut res = String::new();
    stream.read_to_string(&mut res).await.unwrap();
    assert!(res.starts_with("HTTP/1.1 403"), "{res}");
}

/// `reqwest` sin la característica `json`: el cuerpo se manda a mano.
trait JsonBody {
    fn json_body(self, v: &Value) -> Self;
}

impl JsonBody for reqwest::RequestBuilder {
    fn json_body(self, v: &Value) -> Self {
        self.header("content-type", "application/json").body(v.to_string())
    }
}
