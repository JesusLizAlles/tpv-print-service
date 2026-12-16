//! Comandos ESC/POS: generador, imágenes a 1 bit e intérprete para la vista previa del panel.

mod codepages;
pub mod decoder;
pub mod encoder;
pub mod image;

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

pub use encoder::EscPosEncoder;

/// Páginas de códigos que admiten las térmicas habituales.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Codepage {
    /// PC858: como PC850, con el símbolo €
    #[serde(rename = "cp858")]
    Cp858,
    #[serde(rename = "cp850")]
    Cp850,
    #[serde(rename = "cp437")]
    Cp437,
    #[serde(rename = "cp1252")]
    Cp1252,
}

impl Codepage {
    pub const ALL: [Codepage; 4] = [Codepage::Cp858, Codepage::Cp850, Codepage::Cp437, Codepage::Cp1252];

    pub fn name(self) -> &'static str {
        match self {
            Codepage::Cp858 => "cp858",
            Codepage::Cp850 => "cp850",
            Codepage::Cp437 => "cp437",
            Codepage::Cp1252 => "cp1252",
        }
    }

    pub fn from_name(name: &str) -> Option<Codepage> {
        Codepage::ALL.into_iter().find(|c| c.name() == name)
    }

    /// Número de la tabla para `ESC t n`.
    pub fn table(self) -> u8 {
        match self {
            Codepage::Cp858 => 19,
            Codepage::Cp850 => 2,
            Codepage::Cp437 => 0,
            Codepage::Cp1252 => 16,
        }
    }

    pub fn from_table(n: u8) -> Option<Codepage> {
        Codepage::ALL.into_iter().find(|c| c.table() == n)
    }

    fn high(self) -> &'static [u16; 128] {
        match self {
            Codepage::Cp858 => &codepages::CP858,
            Codepage::Cp850 => &codepages::CP850,
            Codepage::Cp437 => &codepages::CP437,
            Codepage::Cp1252 => &codepages::CP1252,
        }
    }

    /// Carácter → byte. Si un carácter sale de dos bytes, gana el último, como en iconv-lite.
    fn encode_map(self) -> &'static HashMap<u16, u8> {
        static MAPS: OnceLock<[HashMap<u16, u8>; 4]> = OnceLock::new();
        let maps = MAPS.get_or_init(|| {
            Codepage::ALL.map(|cp| {
                let mut m = HashMap::with_capacity(256);
                for b in 0..128u16 {
                    m.insert(b, b as u8);
                }
                for (i, &c) in cp.high().iter().enumerate() {
                    m.insert(c, 128 + i as u8);
                }
                m
            })
        });
        &maps[Codepage::ALL.iter().position(|&c| c == self).unwrap()]
    }

    /// Codifica texto; lo que no existe en la página sale como `?` (un `?` por cada unidad UTF-16,
    /// como hacía iconv-lite con los emojis).
    pub fn encode(self, text: &str) -> Vec<u8> {
        let map = self.encode_map();
        let mut out = Vec::with_capacity(text.len());
        let mut units = [0u16; 2];
        for c in text.chars() {
            for &u in c.encode_utf16(&mut units).iter() {
                out.push(map.get(&u).copied().unwrap_or(b'?'));
            }
        }
        out
    }

    pub fn decode(self, bytes: &[u8]) -> String {
        let high = self.high();
        bytes
            .iter()
            .map(|&b| {
                if b < 128 { b as char } else { char::from_u32(high[(b - 128) as usize] as u32).unwrap_or('\u{fffd}') }
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}
