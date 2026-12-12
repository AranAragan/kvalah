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
