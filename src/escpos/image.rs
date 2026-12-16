//! Convierte un PNG o JPEG en una imagen de 1 bit lista para GS v 0: escala de grises sobre fondo
//! blanco, reducción al ancho del papel y difuminado Floyd-Steinberg (lo mismo que hacía PIL en el
//! servicio Python al convertir a modo '1').
//!
//! Los cálculos siguen exactamente a la versión en JavaScript (operaciones en f64, almacenadas en
//! f32), así que el resultado es el mismo bit a bit: lo comprueban los tests con los ficheros de
//! referencia generados por ella.

use std::io::Cursor;

use image::{ImageFormat, ImageReader, Limits};

pub struct RasterImage {
    pub width: usize,
    pub height: usize,
    pub bytes_per_row: usize,
    /// Filas empaquetadas, bit 7 = píxel más a la izquierda, 1 = negro.
    pub bits: Vec<u8>,
}

pub struct Gray {
    pub width: usize,
    pub height: usize,
    /// 0 = negro, 255 = blanco
    pub data: Vec<f32>,
}

const MAX_PIXELS: u64 = 4096 * 8192;

pub fn decode_image(buf: &[u8]) -> Result<Gray, String> {
    let format = if is_png(buf) {
        ImageFormat::Png
    } else if is_jpeg(buf) {
        ImageFormat::Jpeg
    } else {
        return Err("Formato de imagen no admitido (solo PNG y JPEG)".into());
    };
    // Primero las medidas: una imagen enorme se rechaza sin reservar memoria para ella.
    let reader = || ImageReader::with_format(Cursor::new(buf), format);
    let (width, height) = reader().into_dimensions().map_err(|e| e.to_string())?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(format!("Imagen demasiado grande ({width}×{height})"));
    }
    let mut r = reader();
    let mut limits = Limits::default();
    limits.max_alloc = Some(256 * 1024 * 1024);
    r.limits(limits);
    let rgba = r.decode().map_err(|e| e.to_string())?.into_rgba8();
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);

    let px = rgba.as_raw();
    let mut data = vec![0f32; width * height];
    for (i, d) in data.iter_mut().enumerate() {
        let p = i * 4;
        let a = f64::from(px[p + 3]) / 255.0;
        let lum = 0.299 * f64::from(px[p]) + 0.587 * f64::from(px[p + 1]) + 0.114 * f64::from(px[p + 2]);
        *d = (lum * a + 255.0 * (1.0 - a)) as f32; // la transparencia se imprime como papel
    }
    Ok(Gray { width, height, data })
}

/// Reduce por promedio de área. Nunca amplía: una imagen estrecha se imprime a su tamaño.
pub fn fit_width(img: Gray, max_width: usize) -> Gray {
    if img.width <= max_width {
        return img;
    }
    let scale = max_width as f64 / img.width as f64;
    let width = max_width;
    let height = ((img.height as f64 * scale).round() as usize).max(1);
    let mut out = vec![0f32; width * height];
    let sx = img.width as f64 / width as f64;
    let sy = img.height as f64 / height as f64;
    for y in 0..height {
        let y0 = (y as f64 * sy).floor() as usize;
        let y1 = (y0 + 1).max(((y + 1) as f64 * sy).floor() as usize);
        for x in 0..width {
            let x0 = (x as f64 * sx).floor() as usize;
            let x1 = (x0 + 1).max(((x + 1) as f64 * sx).floor() as usize);
            let mut sum = 0f64;
            let mut n = 0u32;
            for yy in y0..y1.min(img.height) {
                for xx in x0..x1.min(img.width) {
                    sum += f64::from(img.data[yy * img.width + xx]);
                    n += 1;
                }
            }
            out[y * width + x] = if n > 0 { (sum / f64::from(n)) as f32 } else { 255.0 };
        }
    }
    Gray { width, height, data: out }
}

pub fn to_raster(img: &Gray, dither: bool) -> RasterImage {
    let (width, height) = (img.width, img.height);
    let mut data = img.data.clone();
    let bytes_per_row = width.div_ceil(8);
    let mut bits = vec![0u8; bytes_per_row * height];
    let add = |data: &mut [f32], i: usize, v: f64| data[i] = (f64::from(data[i]) + v) as f32;
    for y in 0..height {
        for x in 0..width {
            let i = y * width + x;
            let old = f64::from(data[i]);
            let black = old < 128.0;
            if black {
                bits[y * bytes_per_row + (x >> 3)] |= 0x80 >> (x & 7);
            }
            if !dither {
                continue;
            }
            let err = old - if black { 0.0 } else { 255.0 };
            if x + 1 < width {
                add(&mut data, i + 1, (err * 7.0) / 16.0);
            }
            if y + 1 < height {
                if x > 0 {
                    add(&mut data, i + width - 1, (err * 3.0) / 16.0);
                }
                add(&mut data, i + width, (err * 5.0) / 16.0);
                if x + 1 < width {
                    add(&mut data, i + width + 1, err / 16.0);
                }
            }
        }
    }
    RasterImage { width, height, bytes_per_row, bits }
}

pub fn image_to_raster(buf: &[u8], max_width: usize, dither: bool) -> Result<RasterImage, String> {
    Ok(to_raster(&fit_width(decode_image(buf)?, max_width), dither))
}

fn is_png(b: &[u8]) -> bool {
    b.len() > 8 && b[..4] == [0x89, 0x50, 0x4e, 0x47]
}

fn is_jpeg(b: &[u8]) -> bool {
    b.len() > 3 && b[..3] == [0xff, 0xd8, 0xff]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// PNG de `width`×`height`: mitad izquierda negra, mitad derecha blanca.
    pub fn make_png(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(width, height, |x, _| {
            let v = if x < width / 2 { 0 } else { 255 };
            image::Rgba([v, v, v, 255])
        });
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn reduce_al_ancho_del_papel_sin_ampliar() {
        let big = fit_width(decode_image(&make_png(1152, 20)).unwrap(), 576);
        assert_eq!((big.width, big.height), (576, 10));
        let small = fit_width(decode_image(&make_png(300, 20)).unwrap(), 576);
        assert_eq!(small.width, 300);
    }

    #[test]
    fn negro_a_la_izquierda_bit_7_primer_pixel() {
        let r = image_to_raster(&make_png(16, 1), 576, false).unwrap();
        assert_eq!(r.bytes_per_row, 2);
        assert_eq!(r.bits, [0xff, 0x00]);
    }

    #[test]
    fn rechaza_otros_formatos() {
        let e = decode_image(b"GIF89a......").err().unwrap();
        assert!(e.contains("Formato de imagen no admitido"));
    }
}
