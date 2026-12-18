use super::{Error, LexKind as K, Output};
use ra_ap_rustc_lexer::{
    strip_shebang, tokenize, FrontmatterAllowed, LiteralKind as L, TokenKind as T,
};

fn word(s: &str) -> K {
    // Strict / reserved words through the 2021 edition. Contextual words
    // such as union stay ordinary identifiers without syntactic evidence.
    match s {
        "true" | "false" => K::Literal,
        "as" | "break" | "const" | "continue" | "crate" | "else" | "enum" | "extern" | "fn"
        | "for" | "if" | "impl" | "in" | "let" | "loop" | "match" | "mod" | "move" | "mut"
        | "pub" | "ref" | "return" | "self" | "Self" | "static" | "struct" | "super" | "trait"
        | "type" | "unsafe" | "use" | "where" | "while" | "async" | "await" | "dyn"
        | "abstract" | "become" | "box" | "do" | "final" | "macro" | "override" | "priv"
        | "typeof" | "unsized" | "virtual" | "yield" | "try" => K::Keyword,
        _ => K::Identifier,
    }
}
fn literal(k: L) -> (K, Option<&'static str>) {
    let (kind, valid) = match k {
        L::Int { empty_int, .. } => (K::Number, !empty_int),
        L::Float { empty_exponent, .. } => (K::Number, !empty_exponent),
        L::Char { terminated } | L::Byte { terminated } => (K::Character, terminated),
        L::Str { terminated } | L::ByteStr { terminated } | L::CStr { terminated } => {
            (K::String, terminated)
        }
        L::RawStr { n_hashes } | L::RawByteStr { n_hashes } | L::RawCStr { n_hashes } => {
            (K::String, n_hashes.is_some())
        }
    };
    (
        kind,
        (!valid).then_some("incomplete or malformed Rust literal"),
    )
}
pub(super) fn scan(out: &mut Output<'_>) -> Result<(), Error> {
    let mut offset = strip_shebang(out.source).unwrap_or(0);
    if offset > 0 {
        out.token()?;
        out.span(0..offset, K::Comment)?;
    }
    for token in tokenize(&out.source[offset..], FrontmatterAllowed::No) {
        out.token()?;
        let start = offset;
        offset += token.len as usize;
        let s = out.source.get(start..offset).ok_or(Error::InvalidSpan)?;
        let (kind, issue) = match token.kind {
            T::LineComment { doc_style } => (
                if doc_style.is_some() {
                    K::DocComment
                } else {
                    K::Comment
                },
                None,
            ),
            T::BlockComment {
                doc_style,
                terminated,
            } => (
                if doc_style.is_some() {
                    K::DocComment
                } else {
                    K::Comment
                },
                (!terminated).then_some("unterminated Rust block comment"),
            ),
            T::Whitespace | T::Eof => continue,
            T::Ident => (word(s), None),
            T::RawIdent | T::UnknownPrefix => (K::Identifier, None),
            T::InvalidIdent => (K::Invalid, Some("invalid Rust identifier")),
            T::RawLifetime | T::UnknownPrefixLifetime => (K::Lifetime, None),
            T::Lifetime { starts_with_number } => (
                K::Lifetime,
                starts_with_number.then_some("invalid Rust lifetime"),
            ),
            T::Literal { kind, .. } => literal(kind),
            T::Semi
            | T::Comma
            | T::Dot
            | T::OpenParen
            | T::CloseParen
            | T::OpenBracket
            | T::CloseBracket
            | T::OpenBrace
            | T::CloseBrace
            | T::Colon
            | T::Pound
            | T::At
            | T::Dollar => (K::Punctuation, None),
            T::Unknown => (K::Invalid, Some("unrecognized Rust token")),
            T::Frontmatter { .. } | T::GuardedStrPrefix => (K::Punctuation, None),
            _ => (K::Operator, None),
        };
        out.span(start..offset, kind)?;
        if let Some(message) = issue {
            out.issue(start..offset, "RS-LEX", message)?;
        }
    }
    if offset != out.source.len() {
        return Err(Error::InvalidSpan);
    }
    Ok(())
}
