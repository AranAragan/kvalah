use serde_json::{Map, Value, json};

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Both,
    Text,
    Structured,
}

impl Mode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Text => "text",
            Self::Structured => "structured",
        }
    }
}

pub(crate) fn success(value: Value, mode: Mode, max_chars: usize) -> Value {
    let value = capped(value, max_chars);
    let text = if matches!(mode, Mode::Structured) {
        let keys = value
            .as_object()
            .map(|object| {
                object
                    .keys()
                    .take(8)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let flag = if value["truncated"] == true {
            " (truncated)"
        } else {
            ""
        };
        format!("structuredContent: {}{}", keys.join(", "), flag)
            .chars()
            .take(190)
            .collect()
    } else {
        value.to_string()
    };
    let content = json!([{"type":"text","text":text}]);
    if matches!(mode, Mode::Text) {
        json!({"content":content})
    } else {
        json!({"content":content,"structuredContent":value})
    }
}

pub(crate) fn failure(code: &'static str, message: &'static str) -> Value {
    json!({
        "isError": true,
        "content": [{"type":"text","text":message}],
        "structuredContent": {"error":{"code":code,"message":message}}
    })
}

fn json_chars(value: &Value) -> usize {
    value.to_string().encode_utf16().count()
}

fn largest_array(value: &Value, path: &mut Vec<String>, best: &mut Option<(usize, Vec<String>)>) {
    let Some(object) = value.as_object() else {
        return;
    };
    for (name, field) in object {
        path.push(name.clone());
        if field.as_array().is_some_and(|list| list.len() > 1) {
            let size = json_chars(field);
            if best.as_ref().is_none_or(|(previous, _)| size > *previous) {
                *best = Some((size, path.clone()));
            }
        } else if path.len() < 3 {
            largest_array(field, path, best);
        }
        path.pop();
    }
}

fn capped(mut value: Value, max_chars: usize) -> Value {
    if json_chars(&value) <= max_chars {
        return value;
    }
    let mut dropped = Map::new();
    for _ in 0..60 {
        if json_chars(&value) <= max_chars {
            break;
        }
        let mut largest = None;
        largest_array(&value, &mut Vec::new(), &mut largest);
        let Some((_, path)) = largest else {
            break;
        };
        let target = path
            .iter()
            .try_fold(&mut value, |node, key| node.get_mut(key));
        let Some(array) = target.and_then(Value::as_array_mut) else {
            break;
        };
        let count = array.len() - array.len() / 2;
        array.truncate(array.len() / 2);
        let entry = dropped.entry(path.join(".")).or_insert(0.into());
        *entry = (entry.as_u64().unwrap_or(0) + count as u64).into();
    }
    dropped.insert("maxChars".into(), max_chars.into());
    value["truncated"] = true.into();
    value["payloadTruncated"] = Value::Object(dropped);
    if json_chars(&value) <= max_chars {
        value
    } else {
        json!({
            "truncated":true,
            "payloadTruncated":{"all":true,"maxChars":max_chars},
            "notice":"Result too large for KVALAH_MCP_MAX_CHARS; narrow the request (glob, maxResults, query)."
        })
    }
}
