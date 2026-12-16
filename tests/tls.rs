//! Certificado local: lo que exige Chromium (Chrome, Edge, Brave) y una conexión HTTPS real con la
//! API local validando contra la CA generada.

mod common;

use common::{start_server, temp_dir, test_config};
use tokio_rustls::TlsAcceptor;
use tpvprint::config::Config;
use tpvprint::tls::{CERT_FORMAT, generate_certificates, needs_new_certificate, server_config, tls_files, tls_status};
use x509_parser::extensions::{GeneralName, ParsedExtension};
use x509_parser::prelude::*;

const UTF8_STRING_TAG: u32 = 12;

fn parse(file: &std::path::Path) -> Vec<u8> {
    let pem = std::fs::read(file).unwrap();
    let (_, pem) = x509_parser::pem::parse_x509_pem(&pem).unwrap();
    pem.contents
}

#[test]
fn certificados_validos_para_chromium() {
    for host in ["SHCENPC018", "jesus_liz", "pos_malibu", "PC-JESÚS", "TPV-PONENT"] {
        let files = tls_files(&temp_dir());
        assert!(needs_new_certificate(&files));
        generate_certificates(&files, host).unwrap();
        assert!(!needs_new_certificate(&files));

        let ca_der = parse(&files.ca_cert);
        let (_, ca) = X509Certificate::from_der(&ca_der).unwrap();
        let leaf_der = parse(&files.cert);
        let (_, leaf) = X509Certificate::from_der(&leaf_der).unwrap();

        // Nombres en UTF8String (PrintableString no admite guion bajo ni acentos): el nombre del
        // equipo se conserva, con acentos, en la CA.
        for cert in [&ca, &leaf] {
            for attr in cert.subject().iter_attributes().chain(cert.issuer().iter_attributes()) {
                assert_eq!(attr.attr_value().header.tag().0, UTF8_STRING_TAG, "{host}: {:?}", attr.attr_type());
            }
        }
        let cn = ca.subject().iter_common_name().next().unwrap().attr_value().as_str().unwrap().to_string();
        assert_eq!(cn, format!("TPV Print Service CA ({host})"));

        // Número de serie positivo y con codificación mínima: 16 bytes, el primero entre 0x40 y 0x7f.
        for cert in [&ca, &leaf] {
            let serial = cert.raw_serial();
            assert_eq!(serial.len(), 16);
            assert!((0x40..=0x7f).contains(&serial[0]), "serie {serial:02x?}");
        }

        let bc = ca.basic_constraints().unwrap().unwrap();
        assert!(bc.critical && bc.value.ca && bc.value.path_len_constraint == Some(0));
        let ku = ca.key_usage().unwrap().unwrap();
        assert!(ku.critical && ku.value.key_cert_sign() && ku.value.crl_sign());

        assert!(!leaf.is_ca());
        assert!(leaf.extended_key_usage().unwrap().unwrap().value.server_auth);
        let san = leaf.subject_alternative_name().unwrap().unwrap();
        let names: Vec<String> = san
            .value
            .general_names
            .iter()
            .map(|n| match n {
                GeneralName::IPAddress(ip) => format!("ip:{ip:02x?}"),
                GeneralName::DNSName(d) => format!("dns:{d}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"dns:localhost".to_string()));
        assert!(
            leaf.extensions()
                .iter()
                .any(|e| matches!(e.parsed_extension(), ParsedExtension::AuthorityKeyIdentifier(_)))
        );

        // En la carpeta solo hay una clave privada: la del servidor.
        let keys: Vec<_> = std::fs::read_dir(&files.dir)
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                std::fs::read_to_string(&p)
                    .ok()
                    .filter(|s| s.contains("PRIVATE KEY"))
                    .map(|_| p.file_name().unwrap().to_owned())
            })
            .collect();
        assert_eq!(keys, ["server.key"]);
        assert!(tls_status(&files).present);
    }
}

#[test]
fn el_formato_antiguo_se_regenera() {
    let files = tls_files(&temp_dir());
    generate_certificates(&files, "x").unwrap();
    assert!(!needs_new_certificate(&files));
    std::fs::remove_file(files.dir.join("format")).unwrap(); // como los generados por 0.1.0 y 0.2.0
    assert!(needs_new_certificate(&files));
    std::fs::write(files.dir.join("format"), "2").unwrap(); // los de 0.2.1-0.3.0 (Node, RSA)
    assert!(needs_new_certificate(&files));
    std::fs::write(files.dir.join("format"), CERT_FORMAT.to_string()).unwrap();
    assert!(!needs_new_certificate(&files));
}

#[tokio::test]
async fn https_con_la_ca_local() {
    let files = tls_files(&temp_dir());
    generate_certificates(&files, "pos_malibu").unwrap();
    let acceptor = TlsAcceptor::from(server_config(&files).unwrap());
    let s = start_server(Config { https: true, ..test_config() }, None, Some(acceptor)).await;
    let ca = reqwest::Certificate::from_pem(&std::fs::read(&files.ca_cert).unwrap()).unwrap();
    let client = reqwest::Client::builder().tls_certs_only([ca]).build().unwrap();
    for host in ["127.0.0.1", "localhost"] {
        let url = format!("https://{host}:{}/health", s.addr.port());
        let res = client.get(&url).send().await.unwrap_or_else(|e| panic!("{url}: {e:?}"));
        assert_eq!(res.status(), 200);
    }
    // Sin la CA, el certificado no es de confianza.
    let strict = reqwest::Client::builder().tls_certs_only([]).build().unwrap();
    assert!(strict.get(format!("{}/health", s.base)).send().await.is_err());
}
