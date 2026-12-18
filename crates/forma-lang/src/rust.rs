use crate::{active, Error, Indexer, Kind, MAX_DEPTH, MAX_NAME, MAX_TOKENS};
use proc_macro2::{Span, TokenStream, TokenTree};
use std::str::FromStr;
use syn::{spanned::Spanned, visit::Visit, Fields, Ident, ImplItem, Item, TraitItem};

pub(super) fn analyze(out: &mut Indexer<'_>) -> Result<(), Error> {
    // Match syn's shebang convention without shifting any later byte positions.
    let mut masked;
    let input = if out.source.strip_prefix("#!").is_some_and(|tail| {
        let t = tail.trim_start();
        !(t.starts_with('[') || t.starts_with("//") || t.starts_with("/*"))
    }) {
        let n = out.source.find('\n').unwrap_or(out.source.len());
        masked = " ".repeat(n);
        masked.push_str(&out.source[n..]);
        &masked
    } else {
        out.source
    };
    let tokens = match TokenStream::from_str(input) {
        Ok(v) => v,
        Err(e) => return out.diagnose("RS-SYNTAX", &e.to_string(), e.span().byte_range()),
    };
    fn preflight(
        t: TokenStream,
        n: &mut usize,
        depth: usize,
        out: &Indexer<'_>,
    ) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(Error::Limit("превышена глубина вложения токенов Rust"));
        }
        let mut segment = 0usize;
        for tt in t {
            // Flat operator/type chains can nest the AST without delimiters.
            // Limit each segment independently of aggregate token count.
            segment += 1;
            if segment > 384 {
                return Err(Error::Limit("слишком сложное выражение Rust"));
            }
            if matches!(&tt,TokenTree::Punct(p) if matches!(p.as_char(),';' | ','))
                || matches!(&tt,TokenTree::Group(g) if g.delimiter()==proc_macro2::Delimiter::Brace)
            {
                segment = 0;
            }
            *n += 1;
            if *n > MAX_TOKENS {
                return Err(Error::Limit("слишком много токенов Rust"));
            }
            if (*n).is_multiple_of(256) {
                active(out.cancel)?;
            }
            if let TokenTree::Group(g) = tt {
                preflight(g.stream(), n, depth + 1, out)?;
            }
        }
        Ok(())
    }
    preflight(tokens.clone(), &mut 0, 0, out)?;
    let file = match syn::parse2::<syn::File>(tokens) {
        Ok(v) => v,
        Err(e) => {
            for one in e.into_iter().take(16) {
                out.diagnose("RS-SYNTAX", &one.to_string(), one.span().byte_range())?;
            }
            return Ok(());
        }
    };
    for item in &file.items {
        walk_item(out, "", item)?;
    }
    Ok(())
}

fn add(
    out: &mut Indexer<'_>,
    scope: &str,
    id: &Ident,
    kind: Kind,
    extent: Span,
) -> Result<String, Error> {
    // Keep source spelling including raw identifiers; it is the name users can select.
    let r = id.span().byte_range();
    let name = out.source.get(r.clone()).ok_or(Error::InvalidSpan)?;
    let named = name.strip_prefix("r#").unwrap_or(name);
    out.add(scope, named, kind, r, extent.byte_range())
}
fn walk_fields(out: &mut Indexer<'_>, scope: &str, fields: &Fields) -> Result<(), Error> {
    for v in fields {
        if let Some(id) = &v.ident {
            add(out, scope, id, Kind::Field, v.span())?;
        }
    }
    Ok(())
}
fn block(out: &mut Indexer<'_>, scope: &str, block: &syn::Block) -> Result<(), Error> {
    // Only the visitor for actual item AST nodes records declarations. It never
    // interprets macro token trees, string contents or code from other files.
    struct Nested<'a, 'b> {
        out: &'a mut Indexer<'b>,
        scope: &'a str,
        error: Option<Error>,
    }
    impl<'ast> Visit<'ast> for Nested<'_, '_> {
        fn visit_item(&mut self, v: &'ast Item) {
            if self.error.is_none() {
                self.error = walk_item(self.out, self.scope, v).err();
            }
        }
    }
    let mut v = Nested {
        out,
        scope,
        error: None,
    };
    v.visit_block(block);
    v.error.map_or(Ok(()), Err)
}
fn scope_for_impl(out: &Indexer<'_>, scope: &str, imp: &syn::ItemImpl) -> Result<String, Error> {
    // Use the written self type and trait path, never resolve or conflate
    // separate implementations via type inference.
    let written = |s: Span| out.source.get(s.byte_range()).ok_or(Error::InvalidSpan);
    let this = written(imp.self_ty.span())?.trim();
    let associated = if let Some((_, path, _)) = &imp.trait_ {
        let tr = written(path.span())?.trim();
        if tr.len() + this.len() + scope.len() + 8 > MAX_NAME {
            return Err(Error::Limit("слишком длинное имя impl"));
        }
        format!("<{this} as {tr}>")
    } else {
        if this.len() + scope.len() + 2 > MAX_NAME {
            return Err(Error::Limit("слишком длинное имя impl"));
        }
        this.to_owned()
    };
    Ok(if scope.is_empty() {
        associated
    } else {
        format!("{scope}::{associated}")
    })
}
fn associated(sig: &syn::Signature) -> Kind {
    if sig.receiver().is_some() {
        if sig.asyncness.is_some() {
            Kind::AsyncMethod
        } else {
            Kind::Method
        }
    } else {
        Kind::AssociatedFunction
    }
}
fn walk_item(out: &mut Indexer<'_>, scope: &str, item: &Item) -> Result<(), Error> {
    active(out.cancel)?;
    match item {
        Item::Fn(v) => {
            let kind = if v.sig.asyncness.is_some() {
                Kind::AsyncFunction
            } else {
                Kind::Function
            };
            let child = add(out, scope, &v.sig.ident, kind, v.span())?;
            block(out, &child, &v.block)?;
        }
        Item::Mod(v) => {
            let child = add(out, scope, &v.ident, Kind::Module, v.span())?;
            if let Some((_, contents)) = &v.content {
                for i in contents {
                    walk_item(out, &child, i)?;
                }
            }
        }
        Item::Struct(v) => {
            let child = add(out, scope, &v.ident, Kind::Struct, v.span())?;
            walk_fields(out, &child, &v.fields)?;
        }
        Item::Union(v) => {
            let child = add(out, scope, &v.ident, Kind::Union, v.span())?;
            for field in &v.fields.named {
                if let Some(id) = &field.ident {
                    add(out, &child, id, Kind::Field, field.span())?;
                }
            }
        }
        Item::Enum(v) => {
            let child = add(out, scope, &v.ident, Kind::Enum, v.span())?;
            for variant in &v.variants {
                let sub = add(out, &child, &variant.ident, Kind::Variant, variant.span())?;
                walk_fields(out, &sub, &variant.fields)?;
            }
        }
        Item::Trait(v) => {
            let child = add(out, scope, &v.ident, Kind::Trait, v.span())?;
            for a in &v.items {
                match a {
                    TraitItem::Fn(m) => {
                        let nested = add(out, &child, &m.sig.ident, associated(&m.sig), m.span())?;
                        if let Some(b) = &m.default {
                            block(out, &nested, b)?;
                        }
                    }
                    TraitItem::Const(c) => {
                        add(out, &child, &c.ident, Kind::Const, c.span())?;
                    }
                    TraitItem::Type(t) => {
                        add(out, &child, &t.ident, Kind::Type, t.span())?;
                    }
                    _ => {}
                }
            }
        }
        Item::Impl(v) => {
            let child = scope_for_impl(out, scope, v)?;
            for a in &v.items {
                match a {
                    ImplItem::Fn(m) => {
                        let nested = add(out, &child, &m.sig.ident, associated(&m.sig), m.span())?;
                        block(out, &nested, &m.block)?;
                    }
                    ImplItem::Const(c) => {
                        add(out, &child, &c.ident, Kind::Const, c.span())?;
                    }
                    ImplItem::Type(t) => {
                        add(out, &child, &t.ident, Kind::Type, t.span())?;
                    }
                    _ => {}
                }
            }
        }
        Item::Const(v) => {
            add(out, scope, &v.ident, Kind::Const, v.span())?;
        }
        Item::Static(v) => {
            add(out, scope, &v.ident, Kind::Static, v.span())?;
        }
        Item::Type(v) => {
            add(out, scope, &v.ident, Kind::Type, v.span())?;
        }
        Item::TraitAlias(v) => {
            add(out, scope, &v.ident, Kind::Trait, v.span())?;
        }
        Item::Macro(v) => {
            if let Some(id) = &v.ident {
                add(out, scope, id, Kind::Macro, v.span())?;
            }
        }
        _ => {}
    }
    Ok(())
}
