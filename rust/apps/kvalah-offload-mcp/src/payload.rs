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
    // These fields form one atomic group. Never trim a manifest, finding,
    // proof or coverage range independently, even for a nested batch.
    if contains_proof(&value) {
        return json!({"level":3,"code":"RESULT_TOO_LARGE","truncated":true,
          "claimVerified":false,"requiresVerification":true,
          "verificationContract":"kvalah/evidence/2",
          "coverage":{"complete":false,"searchComplete":false},
          "route":{"level":3,"returnToPrimary":true,"reason":"atomic-evidence-limit"}});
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

fn contains_proof(v: &Value) -> bool {
    match v {
        Value::Object(m) => {
            m.contains_key("verificationContract")
                || m.contains_key("findings")
                || m.contains_key("evidence")
                || m.values().any(contains_proof)
        }
        Value::Array(a) => a.iter().any(contains_proof),
        _ => false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proof_cannot_be_pruned_separately_even_in_batches() {
        let v = json!({"results":[{"claimVerified":true,"findings":[{"id":4}],"evidence":[{"quote":"🪐".repeat(1600)},{"id":4}],"sources":[1,2,3,4]}]});
        for mode in [Mode::Both, Mode::Text, Mode::Structured] {
            let capped = success(v.clone(), mode, 2000);
            let body = if matches!(mode, Mode::Text) {
                serde_json::from_str(capped["content"][0]["text"].as_str().unwrap()).unwrap()
            } else {
                capped["structuredContent"].clone()
            };
            assert_eq!(body["code"], "RESULT_TOO_LARGE");
            assert!(json_chars(&body) < 2000);
            assert_eq!(body["claimVerified"], false);
        }
        assert_eq!(capped(v.clone(), json_chars(&v)), v);
    }
}
