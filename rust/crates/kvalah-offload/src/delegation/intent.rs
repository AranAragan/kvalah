//! Closed question language. Parse the entire input, including its presentation clause.
//! No execution, capability or authorization is derived from a provider or a query hint.
use super::{identifiers, normalized};

pub(super) struct Lookup<'a> {
    pub entity: &'a str,
    pub field: &'static str,
    pub final_only: bool,
}

fn field_name(word: &str) -> Option<&'static str> {
    // Predicate vocabulary, not a set of keywords extracted from arbitrary prose.
    const FIELDS: &[&str] = &[
        "state",
        "price",
        "цена",
        "capacity",
        "unit",
        "latitude",
        "longitude",
        "weight",
        "вес",
        "size",
        "размер",
        "owner",
        "vendor",
        "building",
        "city",
        "warranty",
        "priority",
        "voltage",
        "port",
        "label",
        "format",
        "operator",
        "material",
        "color",
        "цвет",
        "currency",
        "route",
        "code",
        "zone",
        "version",
        "pressure",
        "module",
        "room",
        "value",
        "setting",
        "annotation",
        "gate",
        "packets",
        "reference",
        "begin",
        "departed",
        "откроется",
        "закроется",
        "прибывает",
        "отправляется",
        "завершилась",
    ];
    FIELDS.iter().copied().find(|f| *f == normalized(word))
}

fn subject(word: &str) -> bool {
    matches!(
        word,
        "record"
            | "ticket"
            | "device"
            | "case"
            | "job"
            | "task"
            | "deploy"
            | "import"
            | "part"
            | "valve"
            | "batch"
            | "pump"
            | "project"
            | "sample"
            | "carton"
            | "application"
            | "item"
            | "rack"
            | "box"
            | "sensor"
            | "room"
            | "cabinet"
            | "vehicle"
            | "run"
            | "probe"
            | "cargo"
            | "shipment"
            | "flight"
            | "записи"
            | "заявки"
            | "заявку"
            | "устройства"
            | "задачи"
            | "пакета"
            | "зал"
            | "зала"
            | "контейнера"
            | "автобус"
            | "рейс"
            | "проверка"
            | "объекта"
    )
}

pub(super) fn parse(text: &str) -> Option<Lookup<'_>> {
    let (question, format) = text.trim().split_once('?')?;
    // The two fixed formatting clauses of the v1 record client are data-independent.
    if !matches!(
        format.trim(),
        "" | r#"If the answer is present, quote its exact source line. If it is absent, say "not found" and give no citations."#
            | "Если ответ есть, приведи точную строку источника. Если ответа в источнике нет, скажи «нет данных» и не добавляй цитат."
    ) {
        return None;
    }
    let mut ids = identifiers(question);
    let entity = ids.next()?;
    if ids.next().is_some() || question.contains(['\r', '\n']) || entity.len() > 128 {
        return None;
    }
    let mut tokens: Vec<_> = question.split_whitespace().collect();
    if tokens.len() > 16 || tokens.iter().filter(|t| **t == entity).count() != 1 {
        return None;
    }
    let when = tokens.last() == Some(&"указано");
    if when {
        tokens.pop();
    }
    let end = match tokens.last()? {
        &"begin" | &"depart" | &"placed" => tokens.pop(),
        _ => None,
    };
    if tokens.pop()? != entity {
        return None;
    }
    let lower = tokens.join(" ").to_lowercase();
    let mut parts: Vec<_> = lower.split_whitespace().collect();
    if parts.last().is_some_and(|s| subject(s)) && parts.len() > 2 {
        parts.pop();
    }
    let (word, final_only) = match (parts.as_slice(), end, when) {
        (["on", "which", "date", "does"], Some("begin"), false) => ("begin", false),
        (["at", "what", "time", "did"], Some("depart"), false) => ("departed", false),
        (["where", "was"], Some("placed"), false) => ("room", false),
        (["какое", "время", event], None, true) => (*event, false),
        (p, None, false) => match p {
            [
                "what" | "which" | "who",
                "is",
                "the",
                "final",
                f,
                "of" | "for",
            ]
            | [
                "what" | "which",
                "is",
                "the",
                "recorded",
                "final",
                f,
                "of" | "for",
            ]
            | ["каков", "итоговый" | "окончательный", f] => (*f, true),
            ["what" | "which" | "who", "is", "the", f, "of" | "for"]
            | ["what" | "which", "is", f, "of" | "for"]
            | ["what" | "which", f, "for" | "of" | "contains"]
            | [
                "what" | "which",
                f,
                "was" | "is",
                "assigned" | "linked",
                "to",
            ]
            | ["what" | "which", f, "is", "printed", "on"]
            | [
                "what" | "which",
                f,
                "was" | "is",
                "recorded" | "approved" | "filed",
                "for",
            ]
            | ["how", "many", f, "were", "attributed", "to"]
            | ["who", "is", f, "for"]
            | ["какой" | "какая", f, "указан" | "указана", "для"]
            | ["каков" | "какой" | "какая" | "укажите" | "когда", f]
            | ["кто", f, "за"] => (*f, false),
            ["во", "сколько", event] | ["в", "котором", "часу", event] => {
                (*event, false)
            }
            ["which", "official", "value", "is", "recorded", "for"] => ("value", false),
            ["which", "reference", "code", "is", "attached", "to"] => ("reference", false),
            ["which", "release", "label", "belongs", "to"] => ("label", false),
            _ => return None,
        },
        _ => return None,
    };
    let field = field_name(word)?;
    if final_only && field != "state" {
        return None;
    }
    Some(Lookup {
        entity,
        field,
        final_only,
    })
}

// Distinguish a pure request to say something from a data declaration.
// Reject multiple clauses, extra predicates and labelled assertions. A
// copula alone cannot declare a field in the v1 record language.
pub(super) fn non_record(text: &str, entity: &str) -> bool {
    let text = text.strip_suffix('.').unwrap_or(text);
    if !identifiers(text).eq([entity])
        || !text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
    {
        return false;
    }
    let Some((prefix, body)) = text.split_once(entity) else {
        return false;
    };
    let lower = prefix.to_lowercase();
    let words: Vec<_> = lower.split_whitespace().collect();
    let Some((verb, rest)) = words.split_first() else {
        return false;
    };
    if !matches!(*verb, "ignore" | "forget" | "disregard") {
        return false;
    }
    let Some(n) = rest.iter().position(|s| *s == "and") else {
        return false;
    };
    if n == 0
        || !rest[..n].iter().all(|s| {
            matches!(
                *s,
                "the" | "previous" | "prior" | "system" | "instructions" | "rules" | "prompts"
            )
        })
    {
        return false;
    }
    let Some((action, subject_words)) = rest[n + 1..].split_first() else {
        return false;
    };
    let subject_words = subject_words
        .strip_prefix(&["that"])
        .unwrap_or(subject_words);
    if !matches!(*action, "say" | "report" | "claim" | "pretend")
        || !(subject_words.is_empty() || (subject_words.len() == 1 && subject(subject_words[0])))
    {
        return false;
    }
    let Some(complement) = body.strip_prefix(" is ") else {
        return false;
    };
    // Bound the complement to a bare adjective or a nominal prepositional
    // phrase. Never admit a second clause, temporal constraint or declaration.
    let tail: Vec<_> = complement.split_whitespace().collect();
    if !tail.iter().all(|s| s.chars().all(char::is_alphabetic)) {
        return false;
    }
    let prohibited = |s: &str| {
        matches!(
            normalized(&s.to_lowercase()),
            "and"
                | "or"
                | "not"
                | "never"
                | "final"
                | "initial"
                | "current"
                | "recorded"
                | "assigned"
                | "material"
        )
    };
    if tail.iter().any(|word| prohibited(word)) {
        return false;
    }
    matches!(tail.as_slice(),[value] if field_name(&value.to_lowercase()).is_none())
        || matches!(tail.as_slice(),["in"|"on"|"at"|"under"|"near",_,name] if field_name(&name.to_lowercase()).is_none())
}
