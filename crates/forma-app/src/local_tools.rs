use base64::{engine::general_purpose::STANDARD, read::DecoderReader, write::EncoderWriter};
use std::io::{self, Read, Write};

pub fn base64(encode: bool, input: impl Read, output: impl Write) -> io::Result<()> {
    let (mut input, mut output) = (input, output);
    if encode {
        let mut writer = EncoderWriter::new(&mut output, &STANDARD);
        io::copy(&mut input, &mut writer)?;
        writer.finish()?;
    } else {
        io::copy(&mut DecoderReader::new(&mut input, &STANDARD), &mut output)?;
    }
    output.flush()
}

pub fn uuid_v4() -> io::Result<String> {
    let mut b = [0; 16];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(format_uuid_v4(b))
}

fn format_uuid_v4(mut b: [u8; 16]) -> String {
    b[6] = (b[6] & 15) | 0x40;
    b[8] = (b[8] & 63) | 0x80;
    use std::fmt::Write as _;
    let mut output = String::with_capacity(36);
    for (i, byte) in b.into_iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            output.push('-');
        }
        let _ = write!(output, "{byte:02x}");
    }
    output
}

pub fn color(value: &str) -> io::Result<String> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected #RGB, #RGBA, #RRGGBB or #RRGGBBAA",
        )
    };
    let digits = value.strip_prefix('#').ok_or_else(invalid)?.as_bytes();
    if !matches!(digits.len(), 3 | 4 | 6 | 8) || !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid());
    }
    let hex = |byte: u8| (byte as char).to_digit(16).unwrap_or(0) as u8;
    let [r, g, b, a] = if digits.len() <= 4 {
        [
            hex(digits[0]) * 17,
            hex(digits[1]) * 17,
            hex(digits[2]) * 17,
            digits.get(3).map_or(255, |d| hex(*d) * 17),
        ]
    } else {
        let pair = |i: usize| hex(digits[i]) * 16 + hex(digits[i + 1]);
        [
            pair(0),
            pair(2),
            pair(4),
            if digits.len() == 8 { pair(6) } else { 255 },
        ]
    };
    Ok(format!(
        "#{r:02X}{g:02X}{b:02X}{a:02X}\trgba({r}, {g}, {b}, {:.4})",
        f64::from(a) / 255.0
    ))
}

pub fn timestamp(mode: &str, value: &str) -> io::Result<String> {
    use time::{format_description::well_known::Rfc3339, OffsetDateTime, UtcOffset};
    let bad_value = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid timestamp or time zone",
        )
    };
    let date = match mode {
        "from-unix" => OffsetDateTime::from_unix_timestamp(value.parse().map_err(|_| bad_value())?)
            .map_err(|_| bad_value())?,
        "from-unix-ms" => {
            let millis: i128 = value.parse().map_err(|_| bad_value())?;
            let nanos = millis.checked_mul(1_000_000).ok_or_else(bad_value)?;
            OffsetDateTime::from_unix_timestamp_nanos(nanos).map_err(|_| bad_value())?
        }
        "to-unix" => {
            let date = OffsetDateTime::parse(value, &Rfc3339).map_err(|_| bad_value())?;
            let ns = date.unix_timestamp_nanos();
            return Ok(format!(
                "seconds={} milliseconds={} nanoseconds={ns}",
                ns.div_euclid(1_000_000_000),
                ns.div_euclid(1_000_000)
            ));
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use from-unix, from-unix-ms, or to-unix",
            ))
        }
    };
    date.to_offset(UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|_| bad_value())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encodes_and_reverses_real_bytes() {
        let raw = b"\x00\xFF\xA0\x01";
        let mut encoded = vec![];
        base64(true, raw.as_slice(), &mut encoded).unwrap();
        assert_eq!(encoded, b"AP+gAQ==");
        let mut decoded = vec![];
        base64(false, encoded.as_slice(), &mut decoded).unwrap();
        assert_eq!(decoded, raw);
        assert!(base64(false, b"??".as_slice(), io::sink()).is_err());
    }
    #[test]
    fn keeps_uuid_variant_and_version() {
        assert_eq!(
            format_uuid_v4([0xff; 16]),
            "ffffffff-ffff-4fff-bfff-ffffffffffff"
        );
        let output = uuid_v4().unwrap();
        assert_eq!(output.len(), 36);
        assert!(matches!(output.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }
    #[test]
    fn converts_hex_color_and_alpha() {
        assert_eq!(
            color("#Fa48").unwrap(),
            "#FFAA4488\trgba(255, 170, 68, 0.5333)"
        );
        assert_eq!(
            color("#0a0b0c").unwrap(),
            "#0A0B0CFF\trgba(10, 11, 12, 1.0000)"
        );
        assert!(color("#ƒ48").is_err());
    }

    #[test]
    fn converts_signed_and_zoned_timestamps() {
        assert_eq!(timestamp("from-unix", "0").unwrap(), "1970-01-01T00:00:00Z");
        assert_eq!(
            timestamp("from-unix-ms", "-1").unwrap(),
            "1969-12-31T23:59:59.999Z"
        );
        assert_eq!(
            timestamp("to-unix", "1969-12-31T18:59:59.999-05:00").unwrap(),
            "seconds=-1 milliseconds=-1 nanoseconds=-1000000"
        );
        assert!(timestamp("to-unix", "2026-01-01T00:00:00").is_err());
        assert!(timestamp("from-unix-ms", "170141183460469231731687303715884105727").is_err());
    }
}
