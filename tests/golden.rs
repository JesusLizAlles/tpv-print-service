//! Compara la versión en Rust con la anterior en Node byte a byte. Los ficheros de
//! `tests/fixtures/` los generó la versión 0.3.0 (Node) con los mismos trabajos e imágenes:
//! - `codepages.json`: cada byte de cada página de códigos y textos de muestra codificados;
//! - `render.json`: trabajos completos (texto, QR, cajón, imágenes de todos los tipos de PNG) y los
//!   bytes ESC/POS que salían hacia la impresora;
//! - `decode.json`: lo que el intérprete de la vista previa sacaba de esos bytes y de secuencias
//!   hechas a mano;
//! - `misc.json`: el tramado de una imagen sintética y la luminancia de cada PNG.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tpvprint::escpos::Codepage;
use tpvprint::escpos::decoder::decode_escpos;
use tpvprint::escpos::image::{Gray, decode_image, to_raster};
use tpvprint::job::{FetchImage, JobError, RenderOptions, parse_job, render_job};
use tpvprint::util::hex;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

fn load(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(fixtures().join(name)).unwrap()).unwrap()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn images() -> HashMap<String, Vec<u8>> {
    std::fs::read_dir(fixtures().join("img"))
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            (format!("https://img.test/{}", p.file_name().unwrap().to_string_lossy()), std::fs::read(&p).unwrap())
        })
        .collect()
}

fn first_difference(a: &[u8], b: &[u8]) -> String {
    let i = a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
    format!("longitud {} frente a {}; primera diferencia en el byte {i}", a.len(), b.len())
}

#[test]
fn paginas_de_codigos() {
    let data = load("codepages.json");
    for cp in Codepage::ALL {
        let fixture = &data[cp.name()];
        let all: Vec<u8> = (0..=255).collect();
        let decoded: Vec<u32> = cp.decode(&all).chars().map(|c| c as u32).collect();
        let expected: Vec<u32> =
            fixture["decode"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u32).collect();
        assert_eq!(decoded, expected, "decodificación de {}", cp.name());
        for s in fixture["samples"].as_array().unwrap() {
            let text = s["text"].as_str().unwrap();
            assert_eq!(hex(&cp.encode(text)), s["hex"].as_str().unwrap(), "{} codificando {text:?}", cp.name());
        }
    }
}

#[tokio::test]
async fn trabajos_completos_byte_a_byte() {
    let imgs = Arc::new(images());
    let fetch: FetchImage = Arc::new(move |url| {
        let imgs = imgs.clone();
        Box::pin(async move { imgs.get(&url).cloned().ok_or_else(|| JobError::failed(format!("sin imagen {url}"))) })
    });
    let cases = load("render.json");
    for c in cases.as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let opts = RenderOptions {
            codepage: Codepage::from_name(c["codepage"].as_str().unwrap()).unwrap(),
            max_image_width: c["maxImageWidth"].as_u64().unwrap() as usize,
            fetch_image: fetch.clone(),
        };
        let bytes = render_job(&parse_job(&c["job"]).unwrap(), &opts).await.unwrap();
        let expected = unhex(c["hex"].as_str().unwrap());
        assert!(bytes == expected, "{name}: {}", first_difference(&bytes, &expected));
    }
}

#[test]
fn vista_previa_igual_que_en_node() {
    let cases = load("decode.json");
    let mut qr_checked = 0;
    let mut qr_identical = 0;
    for c in cases.as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let ops = serde_json::to_value(decode_escpos(&unhex(c["hex"].as_str().unwrap()))).unwrap();
        let expected = &c["ops"];
        assert_eq!(ops.as_array().unwrap().len(), expected.as_array().unwrap().len(), "{name}: número de operaciones");
        for (i, (got, exp)) in ops.as_array().unwrap().iter().zip(expected.as_array().unwrap()).enumerate() {
            if exp["source"] == "qr" {
                // El QR de la vista previa lo dibuja otra biblioteca: misma versión y tamaño, y el
                // mismo contenido al leerlo; la máscara elegida puede variar.
                for k in ["op", "align", "width", "height", "bytesPerRow", "source"] {
                    assert_eq!(got[k], exp[k], "{name}, operación {i}: {k}");
                }
                qr_checked += 1;
                if got["bits"] == exp["bits"] {
                    qr_identical += 1;
                }
            } else {
                assert_eq!(got, exp, "{name}, operación {i}");
            }
        }
    }
    assert!(qr_checked >= 3, "se esperaban QR en los casos de referencia");
    eprintln!("QR de la vista previa idénticos píxel a píxel: {qr_identical} de {qr_checked}");
}

#[test]
fn tramado_e_imagenes_igual_que_en_node() {
    let misc = load("misc.json");

    let d = &misc["dither"];
    let (w, h) = (d["width"].as_u64().unwrap() as usize, d["height"].as_u64().unwrap() as usize);
    let data = (0..w * h).map(|i| (((i * 37) % 256) as f64 * 0.97 + 3.3) as f32).collect();
    let raster = to_raster(&Gray { width: w, height: h, data }, true);
    assert_eq!(hex(&raster.bits), d["hex"].as_str().unwrap(), "tramado Floyd-Steinberg");

    let imgs = images();
    for (file, exp) in misc["lum"].as_object().unwrap() {
        let g = decode_image(&imgs[&format!("https://img.test/{file}")]).unwrap();
        assert_eq!(
            (g.width as u64, g.height as u64),
            (exp["width"].as_u64().unwrap(), exp["height"].as_u64().unwrap()),
            "{file}"
        );
        let bytes: Vec<u8> = g.data.iter().flat_map(|f| f.to_le_bytes()).collect();
        assert_eq!(hex(&Sha256::digest(&bytes)), exp["sha256"].as_str().unwrap(), "luminancia de {file}");
    }

    let jpg = decode_image(&imgs["https://img.test/photo.jpg"]).unwrap();
    assert_eq!(
        (jpg.width as u64, jpg.height as u64),
        (misc["jpeg"]["width"].as_u64().unwrap(), misc["jpeg"]["height"].as_u64().unwrap())
    );
}
