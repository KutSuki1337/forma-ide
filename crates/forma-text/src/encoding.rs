//! Strict codecs: decoding/encoding never silently substitutes a character.
use crate::Error;
use std::{borrow::Cow, fmt, io::Write};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1251,
    Windows1252,
}

impl fmt::Display for Encoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Windows1251 => "Windows-1251",
            Self::Windows1252 => "Windows-1252",
        })
    }
}

impl Encoding {
    pub(crate) fn bom(self) -> &'static [u8] {
        match self {
            Self::Utf8 => &[0xef, 0xbb, 0xbf],
            Self::Utf16Le => &[0xff, 0xfe],
            Self::Utf16Be => &[0xfe, 0xff],
            Self::Windows1251 | Self::Windows1252 => &[],
        }
    }

    fn table(self) -> Option<&'static [u16; 128]> {
        match self {
            Self::Windows1251 => Some(&CP1251),
            Self::Windows1252 => Some(&CP1252),
            _ => None,
        }
    }

    fn single(self, ch: char, table: &[u16; 128]) -> Result<u8, Error> {
        if ch.is_ascii() {
            Ok(ch as u8)
        } else {
            // 0xFFFF in the table denotes an unassigned byte, never U+FFFF.
            u16::try_from(u32::from(ch))
                .ok()
                .filter(|&cp| cp != 0xffff)
                .and_then(|cp| table.iter().position(|v| *v == cp))
                .map(|idx| 0x80 + idx as u8)
                .ok_or(Error::Unrepresentable { encoding: self, ch })
        }
    }

    pub(crate) fn check(self, text: &str) -> Result<(), Error> {
        if let Some(table) = self.table() {
            for ch in text.chars().filter(|ch| !ch.is_ascii()) {
                self.single(ch, table)?;
            }
        }
        Ok(())
    }

    pub(crate) fn write(self, text: &str, w: &mut impl Write) -> Result<(), Error> {
        match self {
            Self::Utf8 => w.write_all(text.as_bytes())?,
            Self::Utf16Le | Self::Utf16Be => {
                let mut buf = [0u8; 2048];
                let mut n = 0;
                for u in text.encode_utf16() {
                    let bytes = if self == Self::Utf16Le {
                        u.to_le_bytes()
                    } else {
                        u.to_be_bytes()
                    };
                    buf[n..n + 2].copy_from_slice(&bytes);
                    n += 2;
                    if n == buf.len() {
                        w.write_all(&buf)?;
                        n = 0;
                    }
                }
                w.write_all(&buf[..n])?;
            }
            Self::Windows1251 | Self::Windows1252 => {
                let table = self.table().unwrap();
                let mut buf = [0u8; 1024];
                let mut n = 0;
                for ch in text.chars() {
                    buf[n] = self.single(ch, table)?;
                    n += 1;
                    if n == buf.len() {
                        w.write_all(&buf)?;
                        n = 0;
                    }
                }
                w.write_all(&buf[..n])?;
            }
        }
        Ok(())
    }
}

pub(crate) fn decode(
    bytes: &[u8],
    hint: Option<Encoding>,
) -> Result<(Cow<'_, str>, Encoding, bool), Error> {
    // FF FE 00 00 could also be UTF-16LE BOM + NUL. Do not silently
    // mislabel a UTF-32 file as UTF-16. An explicit matching UTF-16 hint
    // still permits that valid but ambiguous UTF-16 prefix.
    if hint.is_none()
        && (bytes.starts_with(&[0xff, 0xfe, 0, 0]) || bytes.starts_with(&[0, 0, 0xfe, 0xff]))
    {
        return Err(Error::EncodingRequired);
    }
    let mark = [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be]
        .into_iter()
        .find(|e| bytes.starts_with(e.bom()));
    if hint.is_some() && mark.is_some() && mark != hint {
        return Err(Error::EncodingMismatch);
    }
    let encoding = mark.or(hint).unwrap_or_default();
    let data = &bytes[mark.map_or(0, |e| e.bom().len())..];
    if mark.is_none() && hint.is_none() && data.contains(&0) {
        return Err(Error::EncodingRequired);
    }
    let text = match encoding {
        Encoding::Utf8 => {
            Cow::Borrowed(
                std::str::from_utf8(data).map_err(|e| Error::InvalidEncoding {
                    encoding,
                    offset: e.valid_up_to() as u64,
                })?,
            )
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            if !data.len().is_multiple_of(2) {
                return Err(Error::InvalidEncoding {
                    encoding,
                    offset: data.len().saturating_sub(1) as u64,
                });
            }
            let units = data.chunks_exact(2).map(|p| {
                let b = [p[0], p[1]];
                if encoding == Encoding::Utf16Le {
                    u16::from_le_bytes(b)
                } else {
                    u16::from_be_bytes(b)
                }
            });
            let mut output = String::new();
            let mut offset = 0;
            for ch in char::decode_utf16(units) {
                let ch = ch.map_err(|_| Error::InvalidEncoding { encoding, offset })?;
                offset += (2 * ch.len_utf16()) as u64;
                output.push(ch);
            }
            Cow::Owned(output)
        }
        Encoding::Windows1251 | Encoding::Windows1252 => {
            let table = encoding.table().unwrap();
            let mut output = String::with_capacity(data.len());
            for (i, &byte) in data.iter().enumerate() {
                let cp = if byte < 128 {
                    u16::from(byte)
                } else {
                    table[usize::from(byte - 128)]
                };
                if cp == 0xffff {
                    return Err(Error::InvalidEncoding {
                        encoding,
                        offset: i as u64,
                    });
                }
                output.push(char::from_u32(u32::from(cp)).unwrap());
            }
            Cow::Owned(output)
        }
    };
    Ok((text, encoding, mark.is_some()))
}

// High half of the single-byte code page; 0xFFFF is undefined.
const CP1251: [u16; 128] = [
    0x0402, 0x0403, 0x201a, 0x0453, 0x201e, 0x2026, 0x2020, 0x2021, 0x20ac, 0x2030, 0x0409, 0x2039,
    0x040a, 0x040c, 0x040b, 0x040f, 0x0452, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
    0xffff, 0x2122, 0x0459, 0x203a, 0x045a, 0x045c, 0x045b, 0x045f, 0x00a0, 0x040e, 0x045e, 0x0408,
    0x00a4, 0x0490, 0x00a6, 0x00a7, 0x0401, 0x00a9, 0x0404, 0x00ab, 0x00ac, 0x00ad, 0x00ae, 0x0407,
    0x00b0, 0x00b1, 0x0406, 0x0456, 0x0491, 0x00b5, 0x00b6, 0x00b7, 0x0451, 0x2116, 0x0454, 0x00bb,
    0x0458, 0x0405, 0x0455, 0x0457, 0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417,
    0x0418, 0x0419, 0x041a, 0x041b, 0x041c, 0x041d, 0x041e, 0x041f, 0x0420, 0x0421, 0x0422, 0x0423,
    0x0424, 0x0425, 0x0426, 0x0427, 0x0428, 0x0429, 0x042a, 0x042b, 0x042c, 0x042d, 0x042e, 0x042f,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437, 0x0438, 0x0439, 0x043a, 0x043b,
    0x043c, 0x043d, 0x043e, 0x043f, 0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447,
    0x0448, 0x0449, 0x044a, 0x044b, 0x044c, 0x044d, 0x044e, 0x044f,
];
// High half of the single-byte code page; 0xFFFF is undefined.
const CP1252: [u16; 128] = [
    0x20ac, 0xffff, 0x201a, 0x0192, 0x201e, 0x2026, 0x2020, 0x2021, 0x02c6, 0x2030, 0x0160, 0x2039,
    0x0152, 0xffff, 0x017d, 0xffff, 0xffff, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
    0x02dc, 0x2122, 0x0161, 0x203a, 0x0153, 0xffff, 0x017e, 0x0178, 0x00a0, 0x00a1, 0x00a2, 0x00a3,
    0x00a4, 0x00a5, 0x00a6, 0x00a7, 0x00a8, 0x00a9, 0x00aa, 0x00ab, 0x00ac, 0x00ad, 0x00ae, 0x00af,
    0x00b0, 0x00b1, 0x00b2, 0x00b3, 0x00b4, 0x00b5, 0x00b6, 0x00b7, 0x00b8, 0x00b9, 0x00ba, 0x00bb,
    0x00bc, 0x00bd, 0x00be, 0x00bf, 0x00c0, 0x00c1, 0x00c2, 0x00c3, 0x00c4, 0x00c5, 0x00c6, 0x00c7,
    0x00c8, 0x00c9, 0x00ca, 0x00cb, 0x00cc, 0x00cd, 0x00ce, 0x00cf, 0x00d0, 0x00d1, 0x00d2, 0x00d3,
    0x00d4, 0x00d5, 0x00d6, 0x00d7, 0x00d8, 0x00d9, 0x00da, 0x00db, 0x00dc, 0x00dd, 0x00de, 0x00df,
    0x00e0, 0x00e1, 0x00e2, 0x00e3, 0x00e4, 0x00e5, 0x00e6, 0x00e7, 0x00e8, 0x00e9, 0x00ea, 0x00eb,
    0x00ec, 0x00ed, 0x00ee, 0x00ef, 0x00f0, 0x00f1, 0x00f2, 0x00f3, 0x00f4, 0x00f5, 0x00f6, 0x00f7,
    0x00f8, 0x00f9, 0x00fa, 0x00fb, 0x00fc, 0x00fd, 0x00fe, 0x00ff,
];
