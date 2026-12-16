#![cfg_attr(not(windows), allow(dead_code))]
//! Dibujo del icono: impresora blanca sobre cuadrado azul corporativo, con un punto de estado. Se
//! dibuja en el tamaño que pide Windows (según la escala de la pantalla) con suavizado por
//! supermuestreo, sin depender de GDI+. Sin punto de estado es el icono de los .exe
//! (`assets/tpvprint.ico`, que se genera con `cargo test -- --ignored generar_ico`).

pub const NAVY: [u8; 3] = [0x00, 0x34, 0x57];
pub const GREEN: [u8; 3] = [0x16, 0xA3, 0x4A];
pub const AMBER: [u8; 3] = [0xD9, 0x77, 0x06];
pub const RED: [u8; 3] = [0xDC, 0x26, 0x26];
const WHITE: [u8; 3] = [0xff, 0xff, 0xff];

/// Muestras por lado de cada píxel.
const SS: u32 = 4;

/// Píxeles RGBA (alfa sin premultiplicar), fila a fila desde arriba.
pub fn render(size: u32, status: Option<[u8; 3]>) -> Vec<u8> {
    let s = size as f32;
    let u = s / 16.0;
    let mut out = vec![0u8; (size * size * 4) as usize];
    for py in 0..size {
        for px in 0..size {
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = px as f32 + (sx as f32 + 0.5) / SS as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SS as f32;
                    if let Some(c) = sample(x, y, s, u, status) {
                        r += u32::from(c[0]);
                        g += u32::from(c[1]);
                        b += u32::from(c[2]);
                        n += 1;
                    }
                }
            }
            if let (Some(r), Some(g), Some(b)) = (r.checked_div(n), g.checked_div(n), b.checked_div(n)) {
                let i = ((py * size + px) * 4) as usize;
                out[i] = r as u8;
                out[i + 1] = g as u8;
                out[i + 2] = b as u8;
                out[i + 3] = (n * 255 / (SS * SS)) as u8;
            }
        }
    }
    out
}

fn sample(x: f32, y: f32, s: f32, u: f32, status: Option<[u8; 3]>) -> Option<[u8; 3]> {
    let mut c = None;
    if in_round_rect(x, y, 0.0, 0.0, s, s, 3.0 * u) {
        c = Some(NAVY);
    }
    let pen = (1.2 * u).max(1.0);
    if stroke_rect(x, y, 4.5 * u, 2.5 * u, 7.0 * u, 3.0 * u, pen) // papel arriba
        || fill_rect(x, y, 2.5 * u, 5.5 * u, 11.0 * u, 5.0 * u) // cuerpo
        || stroke_rect(x, y, 4.5 * u, 9.5 * u, 7.0 * u, 4.0 * u, pen)
    // ticket
    {
        c = Some(WHITE);
    }
    let Some(status) = status else { return c };
    let d = 7.0 * u;
    let (cx, cy, r) = (s - d / 2.0 - 0.5, s - d / 2.0 - 0.5, d / 2.0);
    let ring = u.max(1.0);
    let dist = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
    if dist <= r {
        c = Some(status);
    }
    if (dist - r).abs() <= ring / 2.0 {
        c = Some(WHITE);
    }
    c
}

fn fill_rect(x: f32, y: f32, x0: f32, y0: f32, w: f32, h: f32) -> bool {
    x >= x0 && x <= x0 + w && y >= y0 && y <= y0 + h
}

fn stroke_rect(x: f32, y: f32, x0: f32, y0: f32, w: f32, h: f32, pen: f32) -> bool {
    let p = pen / 2.0;
    fill_rect(x, y, x0 - p, y0 - p, w + pen, h + pen) && !fill_rect(x, y, x0 + p, y0 + p, w - pen, h - pen)
}

fn in_round_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    if !(x >= x0 && x <= x1 && y >= y0 && y <= y1) {
        return false;
    }
    let cx = x.clamp(x0 + r, x1 - r);
    let cy = y.clamp(y0 + r, y1 - r);
    (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(img: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [img[i], img[i + 1], img[i + 2], img[i + 3]]
    }

    #[test]
    fn dibuja_fondo_impresora_y_punto_de_estado() {
        for size in [16, 20, 24, 32] {
            let img = render(size, Some(GREEN));
            assert_eq!(img.len() as u32, size * size * 4);
            // esquina redondeada transparente, fondo azul, cuerpo blanco y punto verde
            assert!(px(&img, size, 0, 0)[3] < 128, "{size}: esquina");
            assert_eq!(&px(&img, size, size / 16, size / 2)[..3], NAVY, "{size}: fondo");
            assert_eq!(px(&img, size, size / 4, size * 7 / 16), [255, 255, 255, 255], "{size}: cuerpo");
            let c = size - (size * 7 / 32) - 1;
            assert_eq!(&px(&img, size, c, c)[..3], GREEN, "{size}: estado");
        }
    }

    /// Regenera el icono de los .exe si cambia el dibujo.
    #[test]
    #[ignore]
    fn generar_ico() {
        let mut ico = Vec::new();
        let sizes = [16u32, 20, 24, 32, 40, 48, 64, 256];
        ico.extend_from_slice(&[0, 0, 1, 0]);
        ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
        let mut images = Vec::new();
        for size in sizes {
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_raw(size, size, render(size, None))
                .unwrap()
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            images.push((size, png.into_inner()));
        }
        let mut offset = 6 + 16 * images.len() as u32;
        for (size, png) in &images {
            let dim = if *size >= 256 { 0 } else { *size as u8 };
            ico.extend_from_slice(&[dim, dim, 0, 0, 1, 0, 32, 0]);
            ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
            ico.extend_from_slice(&offset.to_le_bytes());
            offset += png.len() as u32;
        }
        for (_, png) in images {
            ico.extend_from_slice(&png);
        }
        let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join("tpvprint.ico");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(out, ico).unwrap();
    }
}
