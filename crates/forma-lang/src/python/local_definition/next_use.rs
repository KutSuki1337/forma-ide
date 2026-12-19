//! An explicit next-use query in the same conservative local binding scope.
use super::{scan, Scan, Walk, COORDS};
use crate::{
    active, check_analysis_source, parse_on_bounded_stack, DefinitionError, DefinitionRange, Error,
    Language, NoDefinition,
};
use serde::Serialize;
use std::sync::atomic::AtomicBool;

const OPERATION: &str = "next-local-use";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NextUseResult {
    Found {
        origin: DefinitionRange,
        target: DefinitionRange,
        definition: DefinitionRange,
        scope: DefinitionRange,
    },
    NotFound {
        reason: NoDefinition,
    },
    NoOtherUse,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct NextUseReply {
    pub schema_version: u8,
    pub operation: &'static str,
    pub language: Language,
    pub coordinate_system: &'static str,
    pub source_bytes: u32,
    pub query_byte: u32,
    pub result: NextUseResult,
}

fn missing(reason: NoDefinition) -> NextUseResult {
    NextUseResult::NotFound { reason }
}

/// Navigate from a verified Python local binding name or a load of that
/// binding to its next exact use in source order. The last use wraps to the
/// first distinct use. Stores, unbound earlier loads, and unsupported or
/// ambiguous scopes never become a destination.
pub fn python_next_local_use(
    source: &str,
    query_byte: u32,
    cancel: &AtomicBool,
) -> Result<NextUseReply, DefinitionError> {
    active(cancel)?;
    check_analysis_source(source)?;
    if !source.is_char_boundary(query_byte as usize) {
        return Err(DefinitionError::InvalidOffset);
    }
    Ok(parse_on_bounded_stack(|| {
        let result = match super::parse(source, cancel)? {
            super::Parsed::Syntax { .. } => missing(NoDefinition::ParseError),
            super::Parsed::Module { body, .. } => {
                match scan(source, query_byte, &body, cancel, true)? {
                    Scan::Walk(walk) => next(&walk)?,
                    Scan::Refused(reason) => missing(reason),
                }
            }
        };
        active(cancel)?;
        Ok(NextUseReply {
            schema_version: 1,
            operation: OPERATION,
            language: Language::Python,
            coordinate_system: COORDS,
            source_bytes: source.len() as u32,
            query_byte,
            result,
        })
    })?)
}

fn next(walk: &Walk<'_>) -> Result<NextUseResult, Error> {
    let uses = walk.uses.as_ref().ok_or(Error::InvalidSpan)?;
    let (id, origin, from_binding) = match (uses.origin_binding, walk.reference) {
        (Some((id, at)), None) => (id, at, true),
        (None, Some((id, at))) => (id, at, false),
        (None, None) => return Ok(missing(NoDefinition::NotAReference)),
        (Some(_), Some(_)) => return Err(Error::InvalidSpan),
    };
    let binding = match walk.unique_binding(id) {
        Ok(binding) => binding,
        Err(reason) => return Ok(missing(reason)),
    };
    if from_binding {
        if origin != binding.identifier {
            return Err(Error::InvalidSpan);
        }
    } else if origin.start < binding.available {
        return Ok(missing(NoDefinition::BeforeBinding));
    }

    let mut after = None;
    let mut first = None;
    for (i, &(use_id, range)) in uses.loads.iter().enumerate() {
        if i.is_multiple_of(128) {
            active(walk.cancel)?;
        }
        if use_id != id || range.start < binding.available || range == origin {
            continue;
        }
        let dest = if range.start >= origin.end {
            &mut after
        } else if range.end <= origin.start {
            &mut first
        } else {
            return Err(Error::InvalidSpan);
        };
        if dest.is_none_or(|old: DefinitionRange| range.start < old.start) {
            *dest = Some(range);
        }
    }
    Ok(match after.or(first) {
        Some(target) => NextUseResult::Found {
            origin,
            target,
            definition: binding.identifier,
            scope: walk.scope,
        },
        None => NextUseResult::NoOtherUse,
    })
}
