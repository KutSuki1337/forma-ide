//! Conservative on-device guard for known credential forms. Not a complete
//! secret-discovery product; callers fail closed for opaque/oversized blobs.
//! Never return a matching value or a diagnostic that contains one.

pub(super) fn bidi_control(ch: char) -> bool {
    matches!(ch,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
}

pub(super) fn sensitive_path(raw: &[u8]) -> bool {
    let lowered = raw.to_ascii_lowercase();
    let mut parts = lowered.split(|&b| b == b'/').peekable();
    while let Some(part) = parts.next() {
        if matches!(part, b".credentials" | b".ssh" | b".aws" | b".gnupg") {
            return true;
        }
        if parts.peek().is_none() {
            if part.starts_with(b".env.")
                && !matches!(part, b".env.example" | b".env.template" | b".env.sample")
            {
                return true;
            }
            if matches!(
                part,
                b".env"
                    | b"credentials.json"
                    | b"secrets.json"
                    | b"secrets.toml"
                    | b"id_rsa"
                    | b"id_ed25519"
                    | b"id_ecdsa"
            ) || [b".pem".as_slice(), b".key", b".p12", b".pfx"]
                .iter()
                .any(|suffix| part.ends_with(suffix))
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn credential_bytes(bytes: &[u8]) -> bool {
    for line in bytes.split(|&b| b == b'\n') {
        let line = trim(line);
        if line.starts_with(b"-----BEGIN ") && line.ends_with(b"PRIVATE KEY-----") {
            return true;
        }
        if suspicious_assignment(line) || url_credentials(line) {
            return true;
        }
    }
    if matches!(trim(bytes).first(), Some(b'{' | b'['))
        && serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|value| json_secret(&value))
    {
        return true;
    }
    // Length checks avoid reacting to placeholder mentions of a prefix.
    let patterns: [(&[u8], usize); 12] = [
        (b"sk-proj-", 24),
        (b"sk-svcacct-", 24),
        (b"sk-ant-", 24),
        (b"sk-", 24),
        (b"ghp_", 28),
        (b"github_pat_", 28),
        (b"glpat-", 20),
        (b"xoxb-", 20),
        (b"xoxp-", 20),
        (b"AIza", 32),
        (b"AKIA", 16),
        (b"ASIA", 16),
    ];
    patterns
        .iter()
        .any(|&(prefix, min)| prefix_signal(bytes, prefix, min))
}

fn prefix_signal(bytes: &[u8], prefix: &[u8], min: usize) -> bool {
    let token = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    bytes.windows(prefix.len()).enumerate().any(|(i, part)| {
        if part != prefix || (i > 0 && token(bytes[i - 1])) {
            return false;
        }
        let mut length = 0;
        for &b in &bytes[i + prefix.len()..] {
            if !token(b) {
                break;
            }
            length += 1;
            if length >= min {
                return true;
            }
        }
        false
    })
}

fn url_credentials(line: &[u8]) -> bool {
    [
        "https://",
        "http://",
        "postgres://",
        "postgresql://",
        "mysql://",
    ]
    .iter()
    .any(|lead| {
        line.windows(lead.len()).enumerate().any(|(i, look)| {
            if look != lead.as_bytes() {
                return false;
            }
            let rest = &line[i + lead.len()..];
            let end = rest
                .iter()
                .position(|&b| {
                    matches!(b, b'/' | b'?' | b'#' | b'"' | b'\'') || b.is_ascii_whitespace()
                })
                .unwrap_or(rest.len());
            let authority = &rest[..end];
            let Some(at) = authority.iter().position(|&b| b == b'@') else {
                return false;
            };
            let Some(colon) = authority[..at].iter().position(|&b| b == b':') else {
                return false;
            };
            colon != 0 && colon + 1 < at
        })
    })
}

fn suspicious_assignment(line: &[u8]) -> bool {
    let line = line.strip_prefix(b"export ").unwrap_or(line);
    let Some(at) = line.iter().position(|&b| matches!(b, b'=' | b':')) else {
        return false;
    };
    if at > 96 {
        return false;
    }
    let key = trim(&line[..at]);
    let key = key
        .strip_prefix(b"\"")
        .or_else(|| key.strip_prefix(b"'"))
        .unwrap_or(key);
    let key = key
        .strip_suffix(b"\"")
        .or_else(|| key.strip_suffix(b"'"))
        .unwrap_or(key);

    if !secret_key(key) {
        return false;
    }
    let value = trim(&line[at + 1..]);
    let value = value
        .strip_prefix(b"\"")
        .or_else(|| value.strip_prefix(b"'"))
        .unwrap_or(value);
    let tail = value
        .iter()
        .position(|&b| matches!(b, 34 | 39 | b',' | b'#' | b' ' | 9))
        .unwrap_or(value.len());
    sensitive_value(&value[..tail])
}

fn secret_key(key: &[u8]) -> bool {
    if key.is_empty()
        || key.len() > 96
        || !key
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return false;
    }
    let key = key.to_ascii_uppercase();
    matches!(
        key.as_slice(),
        b"PASSWORD"
            | b"PASSWD"
            | b"SECRET"
            | b"API_KEY"
            | b"ACCESS_TOKEN"
            | b"AUTH_TOKEN"
            | b"PRIVATE_KEY"
            | b"APIKEY"
            | b"ACCESSTOKEN"
            | b"AUTHTOKEN"
            | b"CLIENTSECRET"
    ) || [
        b"_API_KEY".as_slice(),
        b"_ACCESS_TOKEN",
        b"_AUTH_TOKEN",
        b"_ACCESS_KEY",
        b"_SECRET_KEY",
        b"_PASSWORD",
        b"_CLIENT_SECRET",
    ]
    .iter()
    .any(|suffix| key.ends_with(suffix))
}

fn sensitive_value(value: &[u8]) -> bool {
    let value = trim(value);
    !value.is_empty()
        && !matches!(
            value,
            b"null"
                | b"None"
                | b"false"
                | b"true"
                | b"example"
                | b"changeme"
                | b"placeholder"
                | b"REPLACE_ME"
        )
        && !value.starts_with(b"$")
        && !value.starts_with(b"<")
        && !value.starts_with(b"YOUR_")
}

fn json_secret(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            (secret_key(key.as_bytes())
                && match value {
                    Value::String(value) => sensitive_value(value.as_bytes()),
                    Value::Number(_) => true,
                    _ => false,
                })
                || json_secret(value)
        }),
        Value::Array(values) => values.iter().any(json_secret),
        _ => false,
    }
}

fn trim(mut text: &[u8]) -> &[u8] {
    while text.first().is_some_and(u8::is_ascii_whitespace) {
        text = &text[1..];
    }
    while text.last().is_some_and(u8::is_ascii_whitespace) {
        text = &text[..text.len() - 1];
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_synthetic_formats_without_matching_placeholder_mentions() {
        let fake = format!("prefix is {}{}", "sk-", &"0123456789".repeat(4));
        assert!(credential_bytes(fake.as_bytes()));
        assert!(credential_bytes(
            b"fixture_password = \"testing-fake-value\""
        ));
        let url = [
            "select ",
            "https://",
            "fixture-user",
            ":",
            "testing-fake-value",
            "@example.invalid/resource",
        ]
        .concat();
        assert!(credential_bytes(url.as_bytes()));
        assert!(!credential_bytes(
            b"use sk- followed by the configured value"
        ));
        assert!(credential_bytes(
            br#"{"fixture":{"api_key":"synthetic-unused-key"}}"#
        ));
        assert!(credential_bytes(br#"{"fixture":{"password":1234}}"#));
        assert!(!credential_bytes(b"MY_API_KEY=${API_KEY}"));
        assert!(!credential_bytes(b"PASSWORD=\"changeme\""));
        assert!(!sensitive_path(b".env.example"));
        assert!(sensitive_path(b"app/.env.local"));
    }
}
