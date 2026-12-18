use forma_data::query_plan::{Limits, MAX_PLAN_PARAMETERS, MAX_PLAN_PARAMETER_BYTES};
use forma_data::{Cell, SqliteSession};
use std::{ffi::OsString, io::Write, path::Path, time::Duration};

type Error = Box<dyn std::error::Error>;

pub(super) fn run(
    db: &Path,
    sql: &str,
    args: &mut impl Iterator<Item = OsString>,
    out: &mut impl Write,
) -> Result<(), Error> {
    let mut limits = Limits::default();
    let mut params = Vec::new();
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or("expected explain option value")?
            .into_string()
            .map_err(|_| "explain option value must be UTF-8")?;
        match flag.to_str() {
            Some("--param") => {
                if params.len() == MAX_PLAN_PARAMETERS {
                    return Err("too many SQLite query plan parameters".into());
                }
                params.push(parameter(&value)?);
            }
            Some("--limit") => {
                limits.max_rows = value.parse().map_err(|_| "invalid plan row limit")?
            }
            Some("--max-bytes") => {
                limits.max_bytes = value.parse().map_err(|_| "invalid plan byte limit")?
            }
            Some("--timeout-ms") => {
                limits.timeout =
                    Duration::from_millis(value.parse().map_err(|_| "invalid plan timeout")?);
            }
            _ => return Err("unknown explain option (see --help)".into()),
        }
    }
    SqliteSession::open_read_only(db)?
        .explain_query_plan(sql, &params, limits)?
        .write_json(&mut *out)?;
    writeln!(out)?;
    Ok(())
}

fn parameter(input: &str) -> Result<Cell, Error> {
    const INVALID: &str = "expected explain parameter null, i:INTEGER, r:REAL, t:TEXT or b:HEX";
    if input == "null" {
        return Ok(Cell::Null);
    }
    let (kind, value) = input.split_once(':').ok_or(INVALID)?;
    match kind {
        "i" => value.parse().map(Cell::Integer).map_err(|_| INVALID.into()),
        "r" => {
            let number: f64 = value.parse().map_err(|_| INVALID)?;
            if number.is_finite() {
                Ok(Cell::Real(number))
            } else {
                Err(INVALID.into())
            }
        }
        "t" if value.len() <= MAX_PLAN_PARAMETER_BYTES => Ok(Cell::Text(value.to_owned())),
        "b" if value.len() <= 2 * MAX_PLAN_PARAMETER_BYTES && value.len().is_multiple_of(2) => {
            let decoded = value
                .as_bytes()
                .chunks_exact(2)
                .map(|p| {
                    fn digit(b: u8) -> Option<u8> {
                        match b {
                            b'0'..=b'9' => Some(b - b'0'),
                            b'a'..=b'f' => Some(b - b'a' + 10),
                            b'A'..=b'F' => Some(b - b'A' + 10),
                            _ => None,
                        }
                    }
                    Ok((digit(p[0]).ok_or(INVALID)? << 4) | digit(p[1]).ok_or(INVALID)?)
                })
                .collect::<Result<Vec<u8>, &str>>()?;
            Ok(Cell::Blob(decoded))
        }
        _ => Err(INVALID.into()),
    }
}
