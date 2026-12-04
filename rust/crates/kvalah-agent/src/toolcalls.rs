//! Provider tool decoding and schema normalization.
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{io, sync::LazyLock};

const MAX_BYTES: usize = 2 << 20;
const MAX_DEPTH: usize = 64;
static SCHEMAS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tool-definitions.json")).expect("tool schemas")
});

pub fn definitions(distributed: bool) -> Vec<Value> {
    SCHEMAS
        .iter()
        .filter(|tool| {
            distributed
                || !matches!(
                    tool["function"]["name"].as_str(),
                    Some("parallel_tasks" | "batch_files")
                )
        })
        .cloned()
        .collect()
}

pub fn names(tools: &[Value]) -> Vec<&str> {
    tools
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect()
}

pub fn text_prompt(tools: &[Value]) -> String {
    let rows = tools
        .iter()
        .map(|tool| {
            let f = &tool["function"];
            let schema = &f["parameters"];
            let required = schema["required"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let params = schema["properties"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(key, spec)| {
                    let kind = spec["enum"]
                        .as_array()
                        .map(|options| {
                            options
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("|")
                        })
                        .unwrap_or_else(|| spec["type"].as_str().unwrap_or("any").into());
                    format!(
                        "{key}{}: {kind}",
                        if required.iter().any(|v| v == key) {
                            ""
                        } else {
                            "?"
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "- {}({params}) — {}",
                f["name"].as_str().unwrap_or("tool"),
                f["description"].as_str().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "\n\nTOOLS (text protocol). Native tool calling is unavailable for this model. To call a tool, output exactly one or more blocks and nothing after them:\n<tool_call>\n{{\"name\": \"tool_name\", \"arguments\": {{\"param\": \"value\"}}}}\n</tool_call>\nUse valid JSON with double quotes. Wait for <tool_result> before continuing. Available tools:\n{rows}"
    )
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

struct Loose<'a> {
    text: &'a str,
    pos: usize,
}
impl<'a> Loose<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.pos..]
    }
    fn next(&mut self) -> Option<char> {
        let c = self.rest().chars().next()?;
        self.pos += c.len_utf8();
        Some(c)
    }
    fn space(&mut self) {
        loop {
            self.pos = self.text.len() - self.rest().trim_start().len();
            if self.rest().starts_with("//") {
                self.pos += self.rest().find('\n').unwrap_or(self.rest().len());
            } else if self.rest().starts_with("/*") {
                self.pos += self
                    .rest()
                    .find("*/")
                    .map(|n| n + 2)
                    .unwrap_or(self.rest().len());
            } else {
                break;
            }
        }
    }
    fn word(&mut self) -> &'a str {
        let n = self
            .rest()
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || b"_$.-".contains(b))
            .count();
        let value = &self.rest()[..n];
        self.pos += n;
        value
    }
    fn string(&mut self) -> String {
        let quote = self.next();
        let mut output = String::new();
        while let Some(c) = self.next() {
            if Some(c) == quote {
                break;
            }
            if c != '\\' {
                output.push(c);
                continue;
            }
            let Some(escaped) = self.next() else {
                break;
            };
            if escaped == 'u'
                && self
                    .rest()
                    .as_bytes()
                    .get(..4)
                    .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
            {
                let n = u16::from_str_radix(&self.rest()[..4], 16).expect("four hex digits");
                self.pos += 4;
                let code = if (0xd800..=0xdbff).contains(&n)
                    && self.rest().starts_with("\\u")
                    && self
                        .rest()
                        .as_bytes()
                        .get(2..6)
                        .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
                {
                    let low = u16::from_str_radix(&self.rest()[2..6], 16).expect("four hex digits");
                    if (0xdc00..=0xdfff).contains(&low) {
                        self.pos += 6;
                        0x10000 + (((n as u32 - 0xd800) << 10) | (low as u32 - 0xdc00))
                    } else {
                        n as u32
                    }
                } else {
                    n as u32
                };
                output.push(char::from_u32(code).unwrap_or('\u{fffd}'));
            } else {
                output.push(match escaped {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    '0' => '\0',
                    c => c,
                });
            }
        }
        output
    }
    fn value(&mut self, depth: usize) -> io::Result<Value> {
        if depth > MAX_DEPTH {
            return Err(invalid("JSON nesting limit"));
        }
        static NUM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^-?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?").unwrap()
        });
        self.space();
        match self.rest().chars().next() {
            None => Err(invalid("Неожиданный конец JSON")),
            Some('"' | '\'') => Ok(Value::String(self.string())),
            Some('{') => {
                self.pos += 1;
                let mut obj = Map::new();
                loop {
                    self.space();
                    let key = match self.rest().chars().next() {
                        None => return Ok(Value::Object(obj)),
                        Some('}') => {
                            self.pos += 1;
                            return Ok(Value::Object(obj));
                        }
                        Some(',') => {
                            self.pos += 1;
                            continue;
                        }
                        Some('"' | '\'') => self.string(),
                        Some(_) => {
                            let key = self.word();
                            if key.is_empty() {
                                self.next();
                                continue;
                            }
                            key.into()
                        }
                    };
                    self.space();
                    if self.rest().starts_with([':', '=']) {
                        self.pos += 1;
                    }
                    self.space();
                    let value = if self.rest().is_empty() {
                        Value::Null
                    } else {
                        self.value(depth + 1)?
                    };
                    // These names are ordinary JSON fields. No JS prototypes are involved.
                    obj.insert(key, value);
                }
            }
            Some('[') => {
                self.pos += 1;
                let mut arr = vec![];
                loop {
                    self.space();
                    match self.rest().chars().next() {
                        None => return Ok(Value::Array(arr)),
                        Some(']') => {
                            self.pos += 1;
                            return Ok(Value::Array(arr));
                        }
                        Some(',') => self.pos += 1,
                        _ => arr.push(self.value(depth + 1)?),
                    }
                }
            }
            _ => {
                if let Some(num) = NUM.find(self.rest()) {
                    let raw = num.as_str();
                    self.pos += raw.len();
                    return Ok(serde_json::from_str(raw).unwrap_or_else(|_| {
                        json!(raw.parse::<f64>().ok().filter(|x| x.is_finite()))
                    }));
                }
                let word = self.word();
                if word.is_empty() {
                    self.next();
                }
                Ok(match word {
                    "true" | "True" => Value::Bool(true),
                    "false" | "False" => Value::Bool(false),
                    "null" | "None" | "undefined" => Value::Null,
                    _ => Value::String(word.into()),
                })
            }
        }
    }
}

pub fn loose_json(input: &str) -> io::Result<Value> {
    if input.len() > MAX_BYTES {
        return Err(invalid("Tool arguments exceed limit"));
    }
    if let Ok(value) = serde_json::from_str(input) {
        return Ok(value);
    }
    let trimmed = input.trim();
    let text = trimmed
        .strip_prefix("```")
        .and_then(|s| s.split_once('\n').map(|(_, body)| body))
        .unwrap_or(trimmed)
        .trim_end_matches("```")
        .trim();
    if let Ok(value) = serde_json::from_str(text) {
        return Ok(value);
    }
    let pos = text
        .find(['{', '['])
        .ok_or_else(|| invalid("JSON не найден"))?;
    Loose { text, pos }.value(0)
}

fn alias(raw: &str) -> Option<&'static str> {
    Some(match raw {
        "readfile" | "read" | "cat" | "open_file" | "view_file" | "view" | "get_file" => {
            "read_file"
        }
        "writefile" | "create_file" | "save_file" | "write" => "write_file",
        "str_replace" | "str_replace_editor" | "replace_in_file" | "edit" | "replace" => {
            "edit_file"
        }
        "append" | "append_to_file" => "append_file",
        "ls" | "list_dir" | "list_directory" | "dir" => "list_files",
        "shell" | "bash" | "powershell" | "execute_command" | "run_command" | "exec"
        | "terminal" => "run_shell",
        "grep" | "search" | "ripgrep" | "rg" | "search_files" => "search_code",
        "glob" | "find" | "file_search" => "find_files",
        "patch" | "apply_diff" => "apply_patch",
        "outline" | "symbols" => "outline_file",
        "plan" | "todo_write" => "update_plan",
        "finish" | "done" | "complete_task" => "finish_task",
        _ => return None,
    })
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<_> = b.encode_utf16().collect();
    let mut row: Vec<_> = (0..=b.len()).collect();
    for (i, ai) in a.encode_utf16().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, bj) in b.iter().enumerate() {
            let old = row[j + 1];
            row[j + 1] = (prev + usize::from(ai != *bj)).min(old + 1).min(row[j] + 1);
            prev = old;
        }
    }
    row[b.len()]
}

pub fn normalize_name<'a>(raw: &str, known: &[&'a str]) -> Option<&'a str> {
    if let Some(name) = known.iter().find(|name| **name == raw) {
        return Some(name);
    }
    if raw.len() > 512 {
        return None;
    }
    let raw = raw.trim();
    let raw = raw
        .split_once(['.', ':'])
        .filter(|(prefix, _)| {
            ["functions", "function", "tools", "tool", "default_api"]
                .iter()
                .any(|p| p.eq_ignore_ascii_case(prefix))
        })
        .map(|(_, word)| word)
        .unwrap_or(raw);
    let mut name = String::new();
    let mut prev = false;
    for c in raw.chars() {
        if c.is_whitespace() || c == '-' {
            if !name.ends_with('_') {
                name.push('_');
            }
        } else {
            if prev && c.is_ascii_uppercase() {
                name.push('_');
            }
            name.extend(c.to_lowercase());
        }
        prev = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    let synonymous = alias(&name).or_else(|| alias(&name.replace('_', "")));
    if let Some(k) = known
        .iter()
        .find(|k| **k == name || Some(**k) == synonymous)
    {
        return Some(k);
    }
    let mut close: Vec<_> = known
        .iter()
        .map(|&k| (distance(&name, k), k))
        .filter(|(d, _)| *d <= 2)
        .collect();
    close.sort_by_key(|(d, _)| *d);
    let (score, best) = close.first()?;
    (close.get(1).is_none_or(|(d, _)| d > score)).then_some(*best)
}

const ARG_ALIASES: &[(&str, &[&str])] = &[
    (
        "path",
        &[
            "file_path",
            "filepath",
            "filename",
            "file",
            "target_file",
            "absolute_path",
            "relative_path",
            "path_name",
            "dir_path",
            "directory",
            "folder",
        ],
    ),
    (
        "command",
        &[
            "cmd",
            "script",
            "commandline",
            "command_line",
            "shell_command",
        ],
    ),
    (
        "old_text",
        &[
            "old",
            "old_string",
            "oldtext",
            "old_str",
            "search",
            "find",
            "original",
            "old_content",
            "from",
        ],
    ),
    (
        "new_text",
        &[
            "new",
            "new_string",
            "newtext",
            "new_str",
            "replacement",
            "new_content",
            "to",
        ],
    ),
    (
        "content",
        &[
            "text",
            "contents",
            "data",
            "body",
            "file_text",
            "file_content",
            "code",
        ],
    ),
    (
        "cwd",
        &["working_directory", "workdir", "working_dir", "dir"],
    ),
    (
        "pattern",
        &["query", "regex", "search_term", "term", "glob", "keyword"],
    ),
    ("patch", &["patch_text", "diff", "input", "changes"]),
    ("summary", &["message", "result", "text"]),
    ("name", &["project_name", "title"]),
];

fn normalize_args(name: &str, mut args: Map<String, Value>, tool: &Value) -> Map<String, Value> {
    let Some(props) = tool["function"]["parameters"]["properties"].as_object() else {
        return args;
    };
    for (target, aliases) in ARG_ALIASES {
        if props.contains_key(*target)
            && !args.contains_key(*target)
            && let Some(old) = aliases
                .iter()
                .find(|a| args.contains_key(**a) && !props.contains_key(**a))
            && let Some(value) = args.remove(*old)
        {
            args.insert((*target).into(), value);
        }
    }
    for (key, spec) in props {
        let Some(value) = args.get_mut(key) else {
            continue;
        };
        if value.is_null() {
            args.remove(key);
            continue;
        }
        match spec["type"].as_str() {
            Some("integer") if value.is_string() => {
                if let Ok(n) = value.as_str().unwrap().trim().parse::<i64>() {
                    *value = json!(n);
                }
            }
            Some("boolean") if value.is_string() => {
                *value = json!(matches!(
                    value.as_str().unwrap().trim().to_lowercase().as_str(),
                    "true" | "1" | "yes" | "да"
                ));
            }
            Some("string") if !value.is_string() => {
                *value = json!(
                    if key == "content" && (value.is_object() || value.is_array()) {
                        serde_json::to_string_pretty(value).expect("JSON")
                    } else {
                        value.to_string()
                    }
                );
            }
            Some("array" | "object") if value.is_string() => {
                if let Ok(decoded) = loose_json(value.as_str().unwrap()) {
                    *value = decoded;
                }
            }
            _ => {}
        }
    }
    match name {
        "list_files" => {
            args.entry("path").or_insert(json!("."));
        }
        "update_plan" => {
            args.entry("note").or_insert(json!(""));
        }
        "verify_project" => {
            args.entry("artifacts").or_insert(json!([]));
        }
        _ => {}
    }
    args
}

pub fn normalize_call(raw: &Value, tools: &[Value]) -> io::Result<Value> {
    let function = raw
        .get("function")
        .filter(|f| f.is_object())
        .ok_or_else(|| invalid("Отсутствует function.name"))?;
    let raw_name = function["name"]
        .as_str()
        .ok_or_else(|| invalid("Отсутствует function.name"))?;
    let known = names(tools);
    let name = normalize_name(raw_name, &known)
        .ok_or_else(|| invalid(format!("Неизвестный инструмент: {raw_name}")))?;
    let arguments = match &function["arguments"] {
        Value::String(s) if !s.trim().is_empty() => loose_json(s)?,
        Value::String(_) | Value::Null => json!({}),
        args => args.clone(),
    };
    let args = arguments
        .as_object()
        .ok_or_else(|| invalid("arguments должен быть объектом"))?
        .clone();
    let schema = tools
        .iter()
        .find(|t| t["function"]["name"] == name)
        .expect("name comes from tools");
    let args = normalize_args(name, args, schema);
    validate(name, &args, schema)?;
    let mut result = json!({"function":{"name":name,"arguments":args}});
    if let Some(id) = raw.get("id").filter(|v| v.is_string()) {
        result["id"] = id.clone();
    }
    Ok(result)
}

fn validate(name: &str, args: &Map<String, Value>, tool: &Value) -> io::Result<()> {
    let schema = &tool["function"]["parameters"];
    if let Some(required) = schema["required"].as_array() {
        for key in required.iter().filter_map(Value::as_str) {
            if !args.contains_key(key) {
                return Err(invalid(format!("Обязательное поле: {key}")));
            }
        }
    }
    if let Some(props) = schema["properties"].as_object() {
        for (key, value) in args {
            let Some(spec) = props.get(key) else {
                continue;
            };
            let matches = match spec["type"].as_str() {
                Some("string") => value.is_string(),
                Some("integer") => value.as_i64().is_some(),
                Some("boolean") => value.is_boolean(),
                Some("array") => value.is_array(),
                Some("object") => value.is_object(),
                _ => true,
            };
            if !matches
                || spec["enum"]
                    .as_array()
                    .is_some_and(|options| !options.contains(value))
            {
                return Err(invalid(format!("Недопустимый аргумент: {key}")));
            }
        }
    }
    let arg = |key: &str| args.get(key).unwrap_or(&Value::Null);
    let text = |key| arg(key).as_str().unwrap_or("");
    let strs = |value: &Value| {
        value
            .as_array()
            .is_some_and(|rows| rows.iter().all(Value::is_string))
    };
    let bounded = |key, lo, hi| {
        arg(key).is_null() || arg(key).as_i64().is_some_and(|n| (lo..=hi).contains(&n))
    };
    let rows = |key: &str| arg(key).as_array().map(Vec::as_slice).unwrap_or(&[]);
    let valid = match name {
        "write_file" | "append_file" => text("content").len() <= 500_000,
        "edit_file" => {
            text("old_text").encode_utf16().count() + text("new_text").encode_utf16().count()
                <= 500_000
        }
        "apply_patch" => text("patch").encode_utf16().count() <= 600_000,
        "run_shell" => {
            text("command").encode_utf16().count() <= 20_000 && bounded("timeoutSeconds", 30, 900)
        }
        "read_file" => bounded("startLine", 1, i64::MAX) && bounded("endLine", 1, i64::MAX),
        "search_code" => {
            text("pattern").encode_utf16().count() <= 500 && bounded("maxResults", 1, 300)
        }
        "git_commit" => {
            !text("message").trim().is_empty()
                && text("message").encode_utf16().count() <= 5000
                && (arg("files").is_null() || strs(arg("files")))
        }
        "update_plan" => {
            (1..=20).contains(&rows("steps").len())
                && rows("steps").iter().all(|s| {
                    s["title"].as_str().is_some_and(|t| !t.trim().is_empty())
                        && (s.get("status").is_none()
                            || matches!(
                                s["status"].as_str(),
                                Some("pending" | "in_progress" | "done")
                            ))
                })
        }
        "verify_project" => {
            text("command").encode_utf16().count() <= 20_000
                && rows("artifacts").len() <= 8
                && rows("artifacts").iter().all(|a| {
                    a["path"].is_string() && matches!(a["kind"].as_str(), Some("file" | "exe"))
                })
        }
        "parallel_tasks" => {
            (1..=8).contains(&rows("tasks").len())
                && rows("tasks").iter().all(|t| {
                    t["instruction"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
                        && (t.get("files").is_none() || strs(&t["files"]))
                })
        }
        "batch_files" => {
            rows("files").len() <= 300 && (arg("files").is_null() || strs(arg("files")))
        }
        _ => true,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid(format!(
            "Недопустимые аргументы инструмента: {name}"
        )))
    }
}

fn function_tag(name: &str, body: &str, known: &[&str]) -> Vec<Value> {
    static XML: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<parameter=([\w.-]+)>\n?(.*?)\n?</parameter>").unwrap());
    let Some(name) = normalize_name(name, known) else {
        return vec![];
    };
    let args = if body.contains("<parameter=") {
        Value::Object(
            XML.captures_iter(body)
                .map(|p| (p[1].into(), json!(p[2])))
                .collect(),
        )
    } else {
        loose_json(body).unwrap_or(json!({}))
    };
    vec![json!({"function":{"name":name,"arguments":args}})]
}

fn from_json(text: &str, known: &[&str]) -> Vec<Value> {
    let Ok(value) = loose_json(text) else {
        return vec![];
    };
    let list = match value {
        Value::Array(list) => list,
        one => vec![one],
    };
    list.into_iter().filter_map(|v| {
        let v=v.get("function").filter(|f|f.is_object()).unwrap_or(&v);
        let obj=v.as_object()?;
        let first=|keys: &[&str]|keys.iter().find_map(|key|obj.get(*key).filter(|value|!value.is_null()));
        let name=normalize_name(first(&["name","tool","tool_name","function","action"])?.as_str()?,known)?;
        let args=match first(&["arguments","parameters","args","input","params"]) {
            Some(Value::String(s))=>loose_json(s).unwrap_or(json!({})),
            Some(args)=>args.clone(),
            None=>Value::Object(obj.iter().filter(|(key,_)|!matches!(key.as_str(),"name"|"tool"|"tool_name"|"action")).map(|(k,v)|(k.clone(),v.clone())).collect()),
        };
        Some(json!({"function":{"name":name,"arguments":if args.is_object(){args}else{json!({})}}}))
    }).collect()
}

#[derive(Serialize)]
pub struct ParsedText {
    pub calls: Vec<Value>,
    pub cleaned: String,
    pub malformed: bool,
}
pub fn parse_text(src: &str, known: &[&str]) -> ParsedText {
    static TOOL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<tool_call>\s*(.*?)\s*(?:</tool_call>|\z)").unwrap());
    static FUNCTION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<function=([\w.-]+)>(.*?)(?:</function>|\z)").unwrap());
    static MISTRAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[TOOL_CALLS\]").unwrap());
    static MISTRAL_PAIR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)^([\w.-]+)\s*\[ARGS\]\s*(.*)$").unwrap());
    static PYTHON: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)<\|python_tag\|>\s*(.*?)(?:<\|eom_id\|>|<\|eot_id\|>|\z)").unwrap()
    });
    static HARMONY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)to=functions\.([\w-]+)[^\n<]*?(?:<\|constrain\|>\s*json)?\s*<\|message\|>(.*?)(?:<\|call\|>|<\|end\|>|\z)").unwrap()
    });
    static FENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)```[ \t]*(json|tool_call|tool|function_call|tool_code)?[ \t]*\n(.*?)```")
            .unwrap()
    });
    static CALL_FIELDS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""(?:arguments|parameters|args)"\s*:"#).unwrap());
    static BARE_NAMES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"["']?(?:name|tool)["']?\s*:"#).unwrap());
    static CHAT_TOKENS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<\|(?:start|end|channel|message|call|return)\|>").unwrap());
    if src.len() > MAX_BYTES {
        return ParsedText {
            calls: vec![],
            cleaned: src.into(),
            malformed: false,
        };
    }
    let mut spans: Vec<(usize, usize, Vec<Value>)> = vec![];
    let mut add = |start, end, calls: Vec<Value>| {
        if !calls.is_empty() && !spans.iter().any(|(a, b, _)| (*a..*b).contains(&start)) {
            spans.push((start, end, calls));
        }
    };
    for m in TOOL.captures_iter(src) {
        let span = m.get(0).unwrap();
        let body = m[1].trim();
        let f = FUNCTION
            .captures(body)
            .filter(|m| m.get(0).unwrap().start() == 0);
        add(
            span.start(),
            span.end(),
            match f {
                Some(f) => function_tag(&f[1], &f[2], known),
                None => from_json(body, known),
            },
        );
    }
    for m in FUNCTION.captures_iter(src) {
        let span = m.get(0).unwrap();
        add(span.start(), span.end(), function_tag(&m[1], &m[2], known));
    }
    let mistral: Vec<_> = MISTRAL.find_iter(src).collect();
    for (i, mark) in mistral.iter().enumerate() {
        let end = mistral.get(i + 1).map(|m| m.start()).unwrap_or(src.len());
        let body = src[mark.end()..end].trim();
        let calls = MISTRAL_PAIR
            .captures(body)
            .map(|m| function_tag(&m[1], &m[2], known))
            .unwrap_or_else(|| from_json(body, known));
        add(mark.start(), end, calls);
    }
    for m in PYTHON.captures_iter(src) {
        let span = m.get(0).unwrap();
        add(span.start(), span.end(), from_json(&m[1], known));
    }
    for m in HARMONY.captures_iter(src) {
        let span = m.get(0).unwrap();
        add(span.start(), span.end(), function_tag(&m[1], &m[2], known));
    }
    for m in FENCE.captures_iter(src) {
        let span = m.get(0).unwrap();
        let body = m[2].trim();
        if body.starts_with(['{', '[']) && (m.get(1).is_some() || CALL_FIELDS.is_match(body)) {
            add(span.start(), span.end(), from_json(body, known));
        }
    }
    let trim = src.trim();
    if spans.is_empty() && trim.starts_with(['{', '[']) && BARE_NAMES.is_match(trim) {
        let calls = from_json(trim, known);
        if !calls.is_empty() {
            spans.push((src.len() - src.trim_start().len(), src.len(), calls));
        }
    }
    spans.sort_by_key(|(start, _, _)| *start);
    let mut cleaned = String::new();
    let mut calls = vec![];
    let mut pos = 0;
    for (start, end, found) in spans {
        if start >= pos {
            cleaned.push_str(&src[pos..start]);
            pos = end;
        }
        calls.extend(found);
    }
    cleaned.push_str(&src[pos..]);
    let malformed = calls.is_empty()
        && [
            "<tool_call>",
            "[TOOL_CALLS]",
            "<|python_tag|>",
            "to=functions.",
            "<function=",
        ]
        .iter()
        .any(|m| src.contains(m));
    ParsedText {
        calls,
        cleaned: CHAT_TOKENS.replace_all(&cleaned, "").trim().into(),
        malformed,
    }
}

pub fn to_text(messages: &[Value]) -> Vec<Value> {
    messages.iter().map(|m| {
        match (m["role"].as_str(), m["tool_calls"].as_array().filter(|v| !v.is_empty())) {
            (Some("assistant"),Some(calls)) => {
                let content=m["content"].as_str().unwrap_or("").trim();
                let blocks=calls.iter().map(|call|{
                    let f=&call["function"];
                    let args=if let Some(s)=f["arguments"].as_str(){loose_json(s).unwrap_or(json!({}))}else if f["arguments"].is_null(){json!({})}else{f["arguments"].clone()};
                    format!("<tool_call>\n{{\"name\":{},\"arguments\":{args}}}\n</tool_call>",f["name"])
                }).collect::<Vec<_>>().join("\n");
                json!({"role":"assistant","content":format!("{content}\n{blocks}").trim()})
            }
            (Some("tool"),_)=>json!({"role":"user","content":format!("<tool_result name=\"{}\">\n{}\n</tool_result>",m["tool_name"].as_str().unwrap_or("tool"),m["content"].as_str().unwrap_or(""))}),
            _ => {
                let mut m=m.clone();
                if let Some(fields) = m.as_object_mut() {
                    for name in ["tool_calls","tool_name","tool_call_id"]{fields.remove(name);}
                }
                m
            }
        }
    }).collect()
}
