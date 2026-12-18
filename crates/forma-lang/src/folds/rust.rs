use super::{Builder, Error, FoldKind as K, Groups};
use ra_ap_rustc_lexer::{
    strip_shebang, tokenize, FrontmatterAllowed, LiteralKind as L, TokenKind as T,
};

pub(super) fn scan(out: &mut Builder<'_>) -> Result<(), Error> {
    let source = out.source;
    let mut pos = strip_shebang(source).unwrap_or(0);
    let mut groups = Groups::default();
    for token in tokenize(&source[pos..], FrontmatterAllowed::No) {
        out.token()?;
        let start = pos;
        pos += token.len as usize;
        let r = start..pos;
        match token.kind {
            T::OpenBrace => groups.open(b'}', start, K::Block)?,
            T::OpenParen => groups.open(b')', start, K::Group)?,
            T::OpenBracket => groups.open(b']', start, K::Group)?,
            T::CloseBrace | T::CloseParen | T::CloseBracket => {
                if !groups.close(source.as_bytes()[start], pos, out)? {
                    out.issue(start, r, "RS-FOLD-DELIMITER")?;
                    return Ok(());
                }
            }
            T::LineComment { doc_style } => {
                out.line_comment(
                    r,
                    if doc_style.is_some() {
                        K::DocComment
                    } else {
                        K::Comment
                    },
                )?;
            }
            T::BlockComment {
                doc_style,
                terminated,
            } => {
                if !terminated {
                    out.issue(start, r, "RS-FOLD-UNCLOSED-COMMENT")?;
                    return Ok(());
                }
                out.add(
                    r,
                    if doc_style.is_some() {
                        K::DocComment
                    } else {
                        K::Comment
                    },
                )?;
            }
            T::Literal { kind, .. } => {
                let (string, closed) = match kind {
                    L::Str { terminated } | L::ByteStr { terminated } | L::CStr { terminated } => {
                        (true, terminated)
                    }
                    L::RawStr { n_hashes }
                    | L::RawByteStr { n_hashes }
                    | L::RawCStr { n_hashes } => (true, n_hashes.is_some()),
                    L::Char { terminated } | L::Byte { terminated } => (false, terminated),
                    L::Int { empty_int, .. } => (false, !empty_int),
                    L::Float { empty_exponent, .. } => (false, !empty_exponent),
                };
                if !closed {
                    out.issue(start, r, "RS-FOLD-LITERAL")?;
                    return Ok(());
                }
                if string {
                    out.add(r, K::String)?;
                }
            }
            T::InvalidIdent | T::Unknown => {
                out.issue(start, r, "RS-FOLD-TOKEN")?;
                return Ok(());
            }
            _ => {}
        }
    }
    if pos != source.len() {
        return Err(Error::InvalidSpan);
    }
    if let Some(open) = groups.last_opener() {
        out.issue(pos, open..open + 1, "RS-FOLD-UNCLOSED-DELIMITER")?;
    }
    Ok(())
}
