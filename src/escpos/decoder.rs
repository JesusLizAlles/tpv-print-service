//! Intérprete de ESC/POS para la vista previa: convierte los bytes que se envían a la impresora en
//! una lista de operaciones que el panel dibuja como un ticket. Cubre lo que genera el agente
//! ([`super::EscPosEncoder`]) y lo más habitual de otros generadores; lo desconocido queda como
//! `unknown`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use qrcode::bits::Bits;
use qrcode::{Color, EcLevel, QrCode, Version};
use serde::{Serialize, Serializer};

use super::{Align, Codepage};
use crate::util::hex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageSource {
    Raster,
    Qr,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum PreviewOp {
    Text {
        text: String,
        align: Align,
        bold: bool,
        size: u8,
    },
    Feed {
        lines: u32,
    },
    Image {
        align: Align,
        width: usize,
        height: usize,
        #[serde(rename = "bytesPerRow")]
        bytes_per_row: usize,
        /// Filas empaquetadas como en GS v 0; en el JSON van en base64.
        #[serde(serialize_with = "base64_bits")]
        bits: Vec<u8>,
        source: ImageSource,
    },
    Cut,
    Drawer,
    Unknown {
        bytes: String,
    },
}

fn base64_bits<S: Serializer>(bits: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&B64.encode(bits))
}

const ESC: u8 = 0x1b;
const GS: u8 = 0x1d;
const FS: u8 = 0x1c;

struct State<'a> {
    data: &'a [u8],
    ops: Vec<PreviewOp>,
    align: Align,
    bold: bool,
    size: u8,
    codepage: Codepage,
    line: Vec<u8>,
}

impl State<'_> {
    /// `data[i] ?? 0`
    fn at(&self, i: usize) -> u8 {
        self.data.get(i).copied().unwrap_or(0)
    }

    fn flush(&mut self, newline: bool) {
        if !self.line.is_empty() || newline {
            let text = self.codepage.decode(&self.line);
            self.ops.push(PreviewOp::Text { text, align: self.align, bold: self.bold, size: self.size });
        }
        self.line.clear();
    }

    fn unknown(&mut self, from: usize, to: usize) {
        let to = to.min(self.data.len()).max(from.min(self.data.len()));
        let from = from.min(to);
        self.ops.push(PreviewOp::Unknown { bytes: hex(&self.data[from..to]) });
    }
}

pub fn decode_escpos(data: &[u8]) -> Vec<PreviewOp> {
    let mut st = State {
        data,
        ops: Vec::new(),
        align: Align::Left,
        bold: false,
        size: 1,
        codepage: Codepage::Cp437,
        line: Vec::new(),
    };
    // QR en curso (GS ( k): el contenido llega en una función y la orden de imprimir en otra
    let mut qr_size: u8 = 3;
    let mut qr_level = EcLevel::L;
    let mut qr_data: Option<Vec<u8>> = None;

    let len = data.len();
    let mut i = 0usize;
    while i < len {
        let b = data[i];
        match b {
            0x0a => {
                st.flush(true);
                i += 1;
                continue;
            }
            0x0d => {
                i += 1;
                continue;
            }
            0x09 => {
                st.line.extend_from_slice(b"    ");
                i += 1;
                continue;
            }
            _ => {}
        }

        if b == ESC {
            let c = data.get(i + 1).copied();
            match c {
                Some(0x40) => {
                    // ESC @: inicializar
                    st.flush(false);
                    st.align = Align::Left;
                    st.bold = false;
                    st.size = 1;
                    i += 2;
                }
                Some(0x74) => {
                    // ESC t n: página de códigos
                    st.codepage = Codepage::from_table(st.at(i + 2)).unwrap_or(Codepage::Cp437);
                    i += 3;
                }
                Some(0x61) => {
                    // ESC a n: alineación (afecta a la línea que empieza)
                    if !st.line.is_empty() {
                        st.flush(false);
                    }
                    let n = st.at(i + 2);
                    st.align = match n {
                        1 | 49 => Align::Center,
                        2 | 50 => Align::Right,
                        _ => Align::Left,
                    };
                    i += 3;
                }
                Some(0x45) | Some(0x47) => {
                    // ESC E n: negrita; ESC G n: doble golpe (se ve como negrita)
                    st.bold = st.at(i + 2) & 1 == 1;
                    i += 3;
                }
                Some(0x21) => {
                    // ESC ! n: modo de impresión (negrita y doble alto/ancho)
                    let n = st.at(i + 2);
                    st.bold = n & 0x08 != 0;
                    st.size = if n & 0x30 != 0 { 2 } else { 1 };
                    i += 3;
                }
                Some(0x64) => {
                    // ESC d n: avanzar n líneas
                    st.flush(false);
                    let lines = u32::from(st.at(i + 2));
                    st.ops.push(PreviewOp::Feed { lines });
                    i += 3;
                }
                Some(0x4a) => {
                    // ESC J n: avanzar n puntos
                    st.flush(false);
                    let lines = ((f64::from(st.at(i + 2)) / 30.0).round() as u32).max(1);
                    st.ops.push(PreviewOp::Feed { lines });
                    i += 3;
                }
                Some(0x70) => {
                    // ESC p m t1 t2: abrir cajón
                    st.flush(false);
                    st.ops.push(PreviewOp::Drawer);
                    i += 5;
                }
                // ESC - n (subrayado), ESC M n (fuente), ESC 2 (interlineado por defecto): sin dibujo
                Some(0x2d) | Some(0x4d) => i += 3,
                Some(0x32) => i += 2,
                // ESC 3 n: interlineado
                Some(0x33) => i += 3,
                _ => {
                    st.unknown(i, i + 2);
                    i += 2;
                }
            }
            continue;
        }

        if b == GS {
            let c = data.get(i + 1).copied();
            if c == Some(0x56) {
                // GS V m [n]: corte
                st.flush(false);
                let m = st.at(i + 2);
                st.ops.push(PreviewOp::Cut);
                i += if m == 65 || m == 66 { 4 } else { 3 };
                continue;
            }
            if c == Some(0x76) && data.get(i + 2) == Some(&0x30) {
                // GS v 0 m xL xH yL yH d…: imagen raster
                st.flush(false);
                let bytes_per_row = usize::from(st.at(i + 4)) | (usize::from(st.at(i + 5)) << 8);
                let height = usize::from(st.at(i + 6)) | (usize::from(st.at(i + 7)) << 8);
                let start = i + 8;
                let end = start + bytes_per_row * height;
                let bits = &data[start.min(len)..end.min(len)];
                push_raster(&mut st.ops, st.align, bytes_per_row, height, bits);
                i = end;
                continue;
            }
            if c == Some(0x28) && data.get(i + 2) == Some(&0x6b) {
                // GS ( k pL pH cn fn …: QR
                let plen = usize::from(st.at(i + 3)) | (usize::from(st.at(i + 4)) << 8);
                let cn = data.get(i + 5).copied();
                let fun = data.get(i + 6).copied();
                let from = (i + 7).min(len);
                let to = (i + 5 + plen).min(len).max(from);
                let params = &data[from..to];
                if cn == Some(0x31) {
                    match fun {
                        Some(0x43) => qr_size = params.first().copied().unwrap_or(3).clamp(1, 16),
                        Some(0x45) => {
                            qr_level = match params.first().copied().unwrap_or(48).wrapping_sub(48) {
                                1 => EcLevel::M,
                                2 => EcLevel::Q,
                                3 => EcLevel::H,
                                _ => EcLevel::L,
                            }
                        }
                        Some(0x50) => qr_data = Some(params.get(1..).unwrap_or_default().to_vec()), // tras el byte 0x30
                        Some(0x51) => {
                            if let Some(d) = &qr_data {
                                st.flush(false);
                                if let Some(op) = qr_op(d, qr_size, qr_level, st.align) {
                                    st.ops.push(op);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                i += 5 + plen;
                continue;
            }
            if c == Some(0x21) {
                // GS ! n: tamaño de carácter
                let n = st.at(i + 2);
                st.size = if n & 0x77 != 0 { 2 } else { 1 };
                i += 3;
                continue;
            }
            if let Some(c @ (0x42 | 0x48 | 0x66 | 0x68 | 0x77 | 0x4c | 0x57)) = c {
                // GS B (inverso), GS H/f/h/w (código de barras), GS L/W (márgenes): sin dibujo
                i += if c == 0x4c || c == 0x57 { 4 } else { 3 };
                continue;
            }
            st.unknown(i, i + 2);
            i += 2;
            continue;
        }

        if b == FS {
            // FS: comandos de kanji y logotipos guardados; no se dibujan
            st.unknown(i, i + 2);
            i += 2;
            continue;
        }

        if b < 0x20 {
            st.unknown(i, i + 1);
            i += 1;
            continue;
        }

        st.line.push(b);
        i += 1;
    }
    st.flush(false);
    st.ops
}

/// Las imágenes grandes llegan en bandas consecutivas: se juntan en una sola para dibujarlas.
fn push_raster(ops: &mut Vec<PreviewOp>, align: Align, bytes_per_row: usize, height: usize, bits: &[u8]) {
    if let Some(PreviewOp::Image {
        align: a, bytes_per_row: bpr, source: ImageSource::Raster, height: h, bits: b, ..
    }) = ops.last_mut()
        && *bpr == bytes_per_row
        && *a == align
    {
        b.extend_from_slice(bits);
        *h += height;
        return;
    }
    ops.push(PreviewOp::Image {
        align,
        width: bytes_per_row * 8,
        height,
        bytes_per_row,
        bits: bits.to_vec(),
        source: ImageSource::Raster,
    });
}

/// El QR lo dibuja la impresora; aquí se genera uno equivalente para la vista previa, con los
/// bytes tal cual (modo byte) y la versión más pequeña en la que caben.
fn qr_op(data: &[u8], module_size: u8, level: EcLevel, align: Align) -> Option<PreviewOp> {
    let code = (1..=40).find_map(|v| {
        let mut bits = Bits::new(Version::Normal(v));
        bits.push_byte_data(data).ok()?;
        bits.push_terminator(level).ok()?;
        QrCode::with_bits(bits, level).ok()
    })?;
    let modules = code.width();
    let quiet = 4;
    let ms = usize::from(module_size);
    let width = (modules + quiet * 2) * ms;
    let bytes_per_row = width.div_ceil(8);
    let mut bits = vec![0u8; bytes_per_row * width];
    for r in 0..modules {
        for c in 0..modules {
            if code[(c, r)] != Color::Dark {
                continue;
            }
            for dy in 0..ms {
                let y = (r + quiet) * ms + dy;
                for dx in 0..ms {
                    let x = (c + quiet) * ms + dx;
                    bits[y * bytes_per_row + (x >> 3)] |= 0x80 >> (x & 7);
                }
            }
        }
    }
    Some(PreviewOp::Image { align, width, height: width, bytes_per_row, bits, source: ImageSource::Qr })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::escpos::EscPosEncoder;
    use crate::escpos::image::{Gray, to_raster};

    fn kinds(ops: &[PreviewOp]) -> Vec<&'static str> {
        ops.iter()
            .map(|o| match o {
                PreviewOp::Text { .. } => "text",
                PreviewOp::Feed { .. } => "feed",
                PreviewOp::Image { .. } => "image",
                PreviewOp::Cut => "cut",
                PreviewOp::Drawer => "drawer",
                PreviewOp::Unknown { .. } => "unknown",
            })
            .collect()
    }

    #[test]
    fn texto_con_acentos_y_alineacion() {
        let bytes = EscPosEncoder::new(Codepage::Cp858)
            .initialize()
            .align(Align::Center)
            .text("Señor Pérez\n")
            .align(Align::Right)
            .text("12,50 €\n")
            .encode();
        let texts: Vec<_> = decode_escpos(&bytes).into_iter().filter(|o| matches!(o, PreviewOp::Text { .. })).collect();
        assert_eq!(
            texts,
            [
                PreviewOp::Text { text: "Señor Pérez".into(), align: Align::Center, bold: false, size: 1 },
                PreviewOp::Text { text: "12,50 €".into(), align: Align::Right, bold: false, size: 1 },
            ]
        );
    }

    #[test]
    fn bandas_raster_en_una_sola_imagen() {
        let raster = to_raster(&Gray { width: 16, height: 600, data: vec![0.0; 16 * 600] }, false);
        let ops = decode_escpos(
            &EscPosEncoder::new(Codepage::Cp858).initialize().align(Align::Center).image(&raster).encode(),
        );
        let imgs: Vec<_> = ops.iter().filter(|o| matches!(o, PreviewOp::Image { .. })).collect();
        assert_eq!(imgs.len(), 1);
        let PreviewOp::Image { width, height, bytes_per_row, bits, align, source } = imgs[0] else { unreachable!() };
        assert_eq!(
            (*width, *height, *bytes_per_row, *align, *source),
            (16, 600, 2, Align::Center, ImageSource::Raster)
        );
        assert_eq!(bits, &raster.bits);
    }

    #[test]
    fn qr_cuadrado_con_el_modulo_indicado() {
        let ops = decode_escpos(
            &EscPosEncoder::new(Codepage::Cp858).initialize().qr("https://ejemplo.com/ticket/1", 4).unwrap().encode(),
        );
        let Some(PreviewOp::Image { width, height, source, .. }) =
            ops.iter().find(|o| matches!(o, PreviewOp::Image { .. }))
        else {
            panic!("sin imagen")
        };
        assert_eq!(*source, ImageSource::Qr);
        assert_eq!(width, height);
        assert_eq!(width % 4, 0);
    }

    #[test]
    fn corte_y_cajon() {
        let ops = decode_escpos(&EscPosEncoder::new(Codepage::Cp858).initialize().open_cash_drawer().cut().encode());
        assert_eq!(kinds(&ops), ["drawer", "feed", "cut"]);
    }

    #[test]
    fn lo_desconocido_no_rompe_el_resto() {
        let mut bytes = vec![0x1b, 0x7e];
        bytes.extend_from_slice(b"hola\n");
        let ops = decode_escpos(&bytes);
        assert_eq!(ops[0], PreviewOp::Unknown { bytes: "1b7e".into() });
        assert!(matches!(&ops[1], PreviewOp::Text { text, .. } if text == "hola"));
    }
}
