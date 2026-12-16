//! Certificado HTTPS para la API local (la web del TPV llama a `https://127.0.0.1:<puerto>`).
//!
//! En cada equipo se genera una CA propia, se firma con ella el certificado de 127.0.0.1/localhost
//! y la clave privada de la CA se descarta en el acto: la CA queda como raíz de confianza de
//! Windows, pero nadie (ni quien lea el disco) puede usarla para firmar otros certificados.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, Utc};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, DnValue, ExtendedKeyUsagePurpose, IsCa, Issuer,
    KeyPair, KeyUsagePurpose, SanType, SerialNumber,
};
use serde::Serialize;

use crate::util::{iso, run_hidden, write_private};

#[derive(Clone, Debug)]
pub struct TlsFiles {
    pub dir: PathBuf,
    pub ca_cert: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// Dentro de `private/`: la clave del servidor no la deben leer los usuarios del equipo.
pub fn tls_files(data_dir: &Path) -> TlsFiles {
    let dir = data_dir.join("private").join("tls");
    TlsFiles { ca_cert: dir.join("ca.crt"), cert: dir.join("server.crt"), key: dir.join("server.key"), dir }
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TlsStatus {
    pub present: bool,
    pub not_after: Option<String>,
    /// Número de serie de la CA en hexadecimal (para `certutil -delstore`)
    pub ca_serial: Option<String>,
    pub ca_subject: Option<String>,
}

struct CertInfo {
    not_after: DateTime<Utc>,
    serial: String,
    subject: String,
}

fn read_cert(file: &Path) -> Option<CertInfo> {
    let pem = std::fs::read(file).ok()?;
    let (_, pem) = x509_parser::pem::parse_x509_pem(&pem).ok()?;
    let cert = pem.parse_x509().ok()?;
    let not_after = DateTime::from_timestamp(cert.validity().not_after.timestamp(), 0)?;
    let serial = cert.raw_serial().iter().map(|b| format!("{b:02X}")).collect::<String>();
    let serial = serial.trim_start_matches('0').to_string();
    Some(CertInfo { not_after, serial, subject: cert.subject().to_string() })
}

pub fn tls_status(files: &TlsFiles) -> TlsStatus {
    match (read_cert(&files.cert), read_cert(&files.ca_cert), std::fs::metadata(&files.key)) {
        (Some(cert), Some(ca), Ok(_)) => TlsStatus {
            present: true,
            not_after: Some(iso(cert.not_after)),
            ca_serial: Some(ca.serial),
            ca_subject: Some(ca.subject),
        },
        _ => TlsStatus::default(),
    }
}

const RENEW_BEFORE: chrono::Duration = chrono::Duration::days(60);

/// Formato del certificado. Se sube cuando cambia cómo se genera, para que la actualización lo
/// regenere en todos los equipos.
///   1 (0.1.0-0.2.0): nombres en PrintableString con el nombre del equipo. Chromium (Chrome, Edge,
///     Brave) lo rechaza con ERR_SSL_SERVER_CERT_BAD_FORMAT si el equipo se llama p. ej.
///     pos_malibu, porque el guion bajo no es válido en PrintableString.
///   2 (0.2.1-0.3.0): nombres en UTF8String, sin el nombre del equipo en el SAN y número de serie
///     con codificación DER mínima. Claves RSA de 2048 bits.
///   3 (0.4.0, Rust): igual que el 2, con claves ECDSA P-256.
pub const CERT_FORMAT: u32 = 3;

fn format_file(files: &TlsFiles) -> PathBuf {
    files.dir.join("format")
}

pub fn needs_new_certificate(files: &TlsFiles) -> bool {
    let st = tls_status(files);
    let Some(not_after) = st.not_after.as_deref().and_then(crate::util::parse_iso).filter(|_| st.present) else {
        return true;
    };
    // certificados de antes de que existiera el fichero: formato 1
    let format =
        std::fs::read_to_string(format_file(files)).ok().and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(1);
    if format < CERT_FORMAT {
        return true;
    }
    not_after - Utc::now() < RENEW_BEFORE
}

/// Genera CA + certificado de servidor. Devuelve el número de serie de la CA nueva.
pub fn generate_certificates(files: &TlsFiles, host: &str) -> Result<String, String> {
    let now = Utc::now();
    let err = |e: rcgen::Error| format!("No se pudo generar el certificado: {e}");

    // UTF8String: PrintableString no admite guion bajo ni acentos, y el nombre del equipo puede
    // tenerlos (pos_malibu). Chromium valida el juego de caracteres y rechaza el certificado.
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, DnValue::Utf8String(format!("TPV Print Service CA ({host})")));
    ca_dn.push(DnType::OrganizationName, DnValue::Utf8String("TPV Print Service".into()));

    let mut ca = CertificateParams::default();
    ca.distinguished_name = ca_dn;
    ca.serial_number = Some(random_serial());
    ca.not_before = to_time(now - chrono::Duration::hours(1));
    ca.not_after = to_time(add_years(now, 10));
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate().map_err(err)?;
    let ca_cert = ca.self_signed(&ca_key).map_err(err)?;

    let mut leaf_dn = DistinguishedName::new();
    leaf_dn.push(DnType::CommonName, DnValue::Utf8String("127.0.0.1".into()));
    let mut leaf = CertificateParams::default();
    leaf.distinguished_name = leaf_dn;
    leaf.serial_number = Some(random_serial());
    leaf.not_before = to_time(now - chrono::Duration::hours(1));
    leaf.not_after = to_time(add_years(now, 5));
    leaf.is_ca = IsCa::ExplicitNoCa;
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    // Sin el nombre del equipo: la web del TPV llama a 127.0.0.1, y un nombre con guion bajo o
    // acentos no es un dNSName válido.
    leaf.subject_alt_names = vec![
        SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        SanType::IpAddress(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        SanType::DnsName("localhost".try_into().map_err(err)?),
    ];
    leaf.use_authority_key_identifier_extension = true;
    let leaf_key = KeyPair::generate().map_err(err)?;
    let issuer = Issuer::new(ca, ca_key);
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).map_err(err)?;
    drop(issuer); // la clave de la CA no se guarda: sale de memoria aquí

    let io = |e: std::io::Error| format!("No se pudo guardar el certificado en {}: {e}", files.dir.display());
    std::fs::create_dir_all(&files.dir).map_err(io)?;
    std::fs::write(&files.ca_cert, ca_cert.pem()).map_err(io)?;
    std::fs::write(&files.cert, leaf_cert.pem()).map_err(io)?;
    write_private(&files.key, leaf_key.serialize_pem().as_bytes()).map_err(io)?;
    std::fs::write(format_file(files), CERT_FORMAT.to_string()).map_err(io)?;
    read_cert(&files.ca_cert).map(|c| c.serial).ok_or_else(|| "El certificado generado no se puede leer".into())
}

/// 16 bytes, positivo y con codificación DER mínima: el primer byte entre 0x40 y 0x7f (ni bit de
/// signo ni ceros a la izquierda, que Chromium rechaza).
fn random_serial() -> SerialNumber {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("generador aleatorio del sistema");
    b[0] = 0x40 | (b[0] & 0x3f);
    SerialNumber::from_slice(&b)
}

/// Como `setFullYear(año + n)`: el 29 de febrero pasa al 1 de marzo si el año no es bisiesto.
fn add_years(d: DateTime<Utc>, years: i32) -> DateTime<Utc> {
    d.with_year(d.year() + years)
        .unwrap_or_else(|| (d + chrono::Duration::days(1)).with_year(d.year() + years).unwrap_or(d))
}

fn to_time(d: DateTime<Utc>) -> time::OffsetDateTime {
    time::OffsetDateTime::from_unix_timestamp(d.timestamp()).expect("fecha válida")
}

/// Configuración TLS de la API local con el certificado y la clave guardados.
pub fn server_config(files: &TlsFiles) -> Result<Arc<rustls::ServerConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs = CertificateDer::pem_file_iter(&files.cert)
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("No se pudo leer {}: {e}", files.cert.display()))?;
    let key = PrivateKeyDer::from_pem_file(&files.key)
        .map_err(|e| format!("No se pudo leer {}: {e}", files.key.display()))?;
    let mut cfg = rustls::ServerConfig::builder_with_provider(crate::crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("Certificado HTTPS no válido: {e}"))?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Añade la CA a "Entidades de certificación raíz de confianza" del equipo (requiere administrador).
pub async fn trust_ca(files: &TlsFiles) -> Result<(), String> {
    if !cfg!(windows) {
        return Ok(());
    }
    let ca = files.ca_cert.to_string_lossy().into_owned();
    run_hidden("certutil.exe", &["-addstore", "-f", "Root", &ca], Duration::from_secs(30)).await.map(|_| ())
}

/// Quita del almacén raíz una CA anterior por su número de serie.
pub async fn untrust_ca(serial: &str) {
    if !cfg!(windows) || serial.is_empty() || !serial.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let _ = run_hidden("certutil.exe", &["-delstore", "Root", serial], Duration::from_secs(30)).await;
}
