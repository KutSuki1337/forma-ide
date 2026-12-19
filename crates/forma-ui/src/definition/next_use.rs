use super::{python_scope, valid_input, Key, Language, Outcome, Reason, Span, COORDS};
use crate::model::Lang;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame<'a> {
    schema_version: u8,
    operation: &'a str,
    language: &'a str,
    coordinate_system: &'a str,
    source_bytes: u32,
    query_byte: u32,
    result: Answer,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Answer {
    Found {
        origin: Span,
        target: Span,
        definition: Span,
        scope: Span,
    },
    NotFound {
        reason: Reason,
    },
    NoOtherUse {},
}

pub(super) fn read(key: Key, normalized: &str, data: &[u8]) -> Option<Outcome> {
    if key.language != Language::Python || !valid_input(key, normalized, data) {
        return None;
    }
    let wire: Frame<'_> = serde_json::from_slice(data).ok()?;
    if wire.schema_version != 1
        || wire.operation != "next-local-use"
        || wire.language != key.language.arg()
        || wire.coordinate_system != COORDS
        || wire.source_bytes != key.bytes
        || wire.query_byte != key.query()
    {
        return None;
    }
    let (origin, target, definition, scope) = match wire.result {
        Answer::Found {
            origin,
            target,
            definition,
            scope,
        } => (origin, target, definition, scope),
        Answer::NotFound { reason } => return Some(Outcome::Refused(reason)),
        Answer::NoOtherUse {} => return Some(Outcome::NoOtherUse),
    };
    if !scope.valid(normalized)
        || ![origin, target, definition]
            .iter()
            .all(|span| span.valid(normalized) && scope.contains(*span))
        || origin.start > wire.query_byte
        || wire.query_byte >= origin.end
        || definition.end > target.start
        || (origin != definition && definition.end > origin.start)
        || (origin.start < target.end && target.start < origin.end)
    {
        return None;
    }
    let scope_text = normalized.get(scope.start as usize..scope.end as usize)?;
    if !python_scope(scope_text)
        || normalized[..scope.start as usize]
            .chars()
            .next_back()
            .is_some_and(unicode_ident::is_xid_continue)
    {
        return None;
    }
    let spelling = origin.whole_identifier(normalized)?;
    if definition.whole_identifier(normalized)? != spelling
        || target.whole_identifier(normalized)? != spelling
    {
        return None;
    }
    if key.cursor != key.anchor
        && (origin.start != key.query() || origin.end != key.cursor.max(key.anchor))
    {
        return Some(Outcome::Refused(Reason::NotAReference));
    }
    Some(Outcome::Jump(
        u64::from(target.start)..u64::from(target.end),
    ))
}

pub(super) fn note(result: &Outcome, lang: Lang) -> Option<&'static str> {
    Some(match result {
        Outcome::Jump(_) => return None,
        Outcome::NoOtherUse => lang.t(
            "No other use of this Python local name",
            "Нет другого использования этого локального имени Python",
            "没有其他对该 Python 局部名称的使用",
        ),
        Outcome::Refused(Reason::NotAReference) => lang.t(
            "Place the caret in a Python local name or select the whole name",
            "Поставьте курсор внутри локального имени Python или выделите имя целиком",
            "将光标置于 Python 局部名称内，或选择整个名称",
        ),
        Outcome::Refused(Reason::NoLocalBinding | Reason::BeforeBinding) => lang.t(
            "No earlier supported Python local binding for this name",
            "Нет предшествующей поддерживаемой локальной привязки Python для этого имени",
            "此名称没有受支持的较早 Python 局部绑定",
        ),
        Outcome::Refused(Reason::AmbiguousBinding) => lang.t(
            "This Python name has more than one local binding",
            "У этого имени Python несколько локальных привязок",
            "此 Python 名称有多个局部绑定",
        ),
        Outcome::Refused(Reason::UnsupportedScope) => lang.t(
            "Next local use supports simple Python functions only",
            "Переход к следующему локальному использованию поддерживается только в простых функциях Python",
            "下一个局部用法仅支持简单的 Python 函数",
        ),
        Outcome::Refused(Reason::ParseError) => lang.t(
            "Fix the Python syntax before jumping to the next local use",
            "Исправьте синтаксис Python перед переходом к следующему локальному использованию",
            "跳转到下一个局部用法前，请修正 Python 语法",
        ),
        Outcome::Unavailable => lang.t(
            "Next Python local use unavailable",
            "Переход к следующему локальному использованию Python недоступен",
            "下一个 Python 局部用法不可用",
        ),
    })
}
