//! Generador de comandos ESC/POS. Solo lo que usa el TPV: texto, alineación, imagen raster, QR,
//! avance, corte y apertura del cajón. Referencia: Epson ESC/POS Application Programming Guide.

use unicode_normalization::UnicodeNormalization;

use super::image::RasterImage;
use super::{Align, Codepage};

const ESC: u8 = 0x1b;
const GS: u8 = 0x1d;

/// Filas por bloque de imagen: bloques pequeños para no desbordar el búfer de impresoras baratas.
pub const RASTER_BAND_ROWS: usize = 256;

pub struct EscPosEncoder {
    buf: Vec<u8>,
    codepage: Codepage,
}

impl EscPosEncoder {
    pub fn new(codepage: Codepage) -> Self {
        EscPosEncoder { buf: Vec::with_capacity(1024), codepage }
    }

    pub fn raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(bytes);
        self
    }

    /// ESC @ (reinicia la impresora) y ESC t (página de códigos).
    pub fn initialize(&mut self) -> &mut Self {
        let t = self.codepage.table();
        self.raw(&[ESC, 0x40, ESC, 0x74, t])
    }

    pub fn align(&mut self, value: Align) -> &mut Self {
        let n = match value {
            Align::Left => 0,
            Align::Center => 1,
            Align::Right => 2,
        };
        self.raw(&[ESC, 0x61, n])
    }

    /// Normaliza a NFC (acentos compuestos) y quita controles que la impresora interpretaría como
    /// comandos. Se conservan el tabulador y el salto de línea.
    pub fn text(&mut self, value: &str) -> &mut Self {
        let nfc: String = value.nfc().collect();
        let mut clean = String::with_capacity(nfc.len());
        let mut chars = nfc.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    clean.push('\n');
                }
                '\t' | '\n' => clean.push(c),
                '\u{0}'..='\u{1f}' | '\u{7f}' => {}
                _ => clean.push(c),
            }
        }
        let bytes = self.codepage.encode(&clean);
        self.raw(&bytes)
    }

    /// ESC d n: imprime y avanza n líneas.
    pub fn feed(&mut self, lines: f64) -> &mut Self {
        self.raw(&[ESC, 0x64, clamp_byte(lines)])
    }

    /// Avanza y corta. GS V 0 (corte total), como el servicio Python anterior.
    pub fn cut(&mut self) -> &mut Self {
        self.feed(6.0).raw(&[GS, 0x56, 0x00])
    }

    /// Pulso al cajón portamonedas por el pin 2: ESC p 0 25 250, el mismo que enviaba python-escpos.
    pub fn open_cash_drawer(&mut self) -> &mut Self {
        self.raw(&[ESC, 0x70, 0x00, 0x19, 0xfa])
    }

    /// QR nativo (GS ( k), modelo 2, corrección L. `size` es el tamaño del módulo en puntos (1-16).
    pub fn qr(&mut self, data: &str, size: u8) -> Result<&mut Self, String> {
        let payload = data.as_bytes();
        if payload.is_empty() {
            return Ok(self);
        }
        if payload.len() > 7089 {
            return Err("El contenido del QR es demasiado largo".into());
        }
        let store = payload.len() + 3;
        self.raw(&[GS, 0x28, 0x6b, 0x04, 0x00, 0x31, 0x41, 0x32, 0x00]); // modelo 2
        self.raw(&[GS, 0x28, 0x6b, 0x03, 0x00, 0x31, 0x43, size.clamp(1, 16)]); // tamaño
        self.raw(&[GS, 0x28, 0x6b, 0x03, 0x00, 0x31, 0x45, 0x30]); // corrección L
        self.raw(&[GS, 0x28, 0x6b, (store & 0xff) as u8, ((store >> 8) & 0xff) as u8, 0x31, 0x50, 0x30]);
        self.raw(payload);
        self.raw(&[GS, 0x28, 0x6b, 0x03, 0x00, 0x31, 0x51, 0x30]); // imprimir
        Ok(self.feed(1.0))
    }

    /// Imagen 1 bit con GS v 0, en bandas de [`RASTER_BAND_ROWS`] filas.
    pub fn image(&mut self, img: &RasterImage) -> &mut Self {
        let bpr = img.bytes_per_row;
        let mut y = 0;
        while y < img.height {
            let rows = RASTER_BAND_ROWS.min(img.height - y);
            self.raw(&[
                GS,
                0x76,
                0x30,
                0x00,
                (bpr & 0xff) as u8,
                ((bpr >> 8) & 0xff) as u8,
                (rows & 0xff) as u8,
                ((rows >> 8) & 0xff) as u8,
            ]);
            let band = &img.bits[y * bpr..(y + rows) * bpr];
            self.buf.extend_from_slice(band);
            y += RASTER_BAND_ROWS;
        }
        self
    }

    pub fn encode(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

/// `Math.max(0, Math.min(255, Math.trunc(n)))`
fn clamp_byte(n: f64) -> u8 {
    if n.is_nan() {
        return 0;
    }
    n.trunc().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::escpos::image::{Gray, to_raster};

    fn enc() -> EscPosEncoder {
        EscPosEncoder::new(Codepage::Cp858)
    }

    #[test]
    fn inicializa_con_pc858() {
        assert_eq!(enc().initialize().encode(), [0x1b, 0x40, 0x1b, 0x74, 19]);
    }

    #[test]
    fn acentos_y_euro_en_pc858() {
        assert_eq!(enc().text("ñÑáé€").encode(), [0xa4, 0xa5, 0xa0, 0x82, 0xd5]);
    }

    #[test]
    fn quita_controles() {
        assert_eq!(enc().text("a\u{1b}b\r\nc").encode(), b"ab\nc");
    }

    #[test]
    fn cajon_y_corte() {
        assert_eq!(enc().open_cash_drawer().encode(), [0x1b, 0x70, 0x00, 0x19, 0xfa]);
        assert_eq!(enc().cut().encode(), [0x1b, 0x64, 6, 0x1d, 0x56, 0x00]);
    }

    #[test]
    fn qr_con_la_longitud_correcta() {
        let data = "https://example.com/ticket/123";
        let bytes = enc().qr(data, 5).unwrap().encode();
        let len = data.len() + 3;
        let store = bytes.windows(3).enumerate().skip(20).find(|(_, w)| *w == [0x1d, 0x28, 0x6b]).unwrap().0;
        assert_eq!(bytes[store + 3] as usize, len & 0xff);
        assert_eq!(bytes[store + 4] as usize, len >> 8);
        assert!(bytes.windows(data.len()).any(|w| w == data.as_bytes()));
    }

    #[test]
    fn imagenes_altas_en_bandas() {
        let raster = to_raster(&Gray { width: 16, height: 600, data: vec![0.0; 16 * 600] }, false);
        let bytes = enc().image(&raster).encode();
        let bands = bytes.windows(4).filter(|w| *w == [0x1d, 0x76, 0x30, 0x00]).count();
        assert_eq!(bands, 3); // 256 + 256 + 88 filas
        assert_eq!(bytes.len(), 3 * 8 + 600 * 2);
    }

    #[test]
    fn avance_como_javascript() {
        assert_eq!(clamp_byte(2.7), 2);
        assert_eq!(clamp_byte(-3.0), 0);
        assert_eq!(clamp_byte(999.0), 255);
        assert_eq!(clamp_byte(f64::INFINITY), 255);
    }
}
