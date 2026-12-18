use super::{Error, LexKind as K, Output};
use rustpython_parser::{lexer, Mode, Tok};

pub(super) fn scan(out: &mut Output<'_>) -> Result<(), Error> {
    for item in lexer::lex(out.source, Mode::Module) {
        out.token()?;
        let (tok, r) = match item {
            Ok(v) => v,
            Err(e) => {
                let offset = usize::from(e.location).min(out.source.len());
                let next = out
                    .source
                    .get(offset..)
                    .ok_or(Error::InvalidSpan)?
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(0);
                out.issue(offset..offset + next, "PY-LEX", &e.error.to_string())?;
                out.state.complete = false;
                break;
            }
        };
        let r = usize::from(r.start())..usize::from(r.end());
        if r.end > out.source.len() || !out.source.is_char_boundary(r.end) {
            // RustPython synthesizes a final logical newline for a file with
            // no trailing LF. It has no byte to color in the input.
            if matches!(tok, Tok::Newline | Tok::Dedent | Tok::EndOfFile) {
                continue;
            }
            return Err(Error::InvalidSpan);
        }
        out.state.complete_until = out.state.complete_until.max(r.end as u32);
        let k = match tok {
            Tok::Name { .. } => K::Identifier,
            Tok::Int { .. } | Tok::Float { .. } | Tok::Complex { .. } => K::Number,
            Tok::String { .. } => K::String,
            Tok::Comment(_) => K::Comment,
            Tok::False | Tok::True | Tok::None => K::Literal,
            Tok::And
            | Tok::As
            | Tok::Assert
            | Tok::Async
            | Tok::Await
            | Tok::Break
            | Tok::Class
            | Tok::Continue
            | Tok::Def
            | Tok::Del
            | Tok::Elif
            | Tok::Else
            | Tok::Except
            | Tok::Finally
            | Tok::For
            | Tok::From
            | Tok::Global
            | Tok::If
            | Tok::Import
            | Tok::In
            | Tok::Is
            | Tok::Lambda
            | Tok::Nonlocal
            | Tok::Not
            | Tok::Or
            | Tok::Pass
            | Tok::Raise
            | Tok::Return
            | Tok::Try
            | Tok::While
            | Tok::Match
            | Tok::Type
            | Tok::Case
            | Tok::With
            | Tok::Yield => K::Keyword,
            Tok::Lpar
            | Tok::Rpar
            | Tok::Lsqb
            | Tok::Rsqb
            | Tok::Lbrace
            | Tok::Rbrace
            | Tok::Colon
            | Tok::Semi
            | Tok::Comma
            | Tok::Dot
            | Tok::Ellipsis => K::Punctuation,
            Tok::Indent
            | Tok::Dedent
            | Tok::Newline
            | Tok::NonLogicalNewline
            | Tok::EndOfFile
            | Tok::StartModule
            | Tok::StartInteractive
            | Tok::StartExpression => continue,
            _ => K::Operator,
        };
        if !r.is_empty() {
            out.span(r, k)?;
        }
    }
    Ok(())
}
