use super::*;

fn arguments(operation: &str, path: &str, term: &str) -> Option<Value> {
    if path.trim().is_empty()
        || path.len() > 256
        || path
            .chars()
            .any(|v| v.is_control() || "*?[]{}!\\".contains(v))
    {
        return None;
    }
    match operation {
        "semantic-bindings" => Some(json!({"op":operation,"path":path,"term":""})),
        "typed-lookup" | "event-state" if !term.trim().is_empty() => {
            Some(json!({"op":operation,"path":path,"term":term}))
        }
        "hash" => Some(json!({"op":"hash","paths":[path]})),
        "outline" | "deps" => Some(json!({"op":operation,"path":path})),
        "stats" | "todo" | "symbols" => Some(json!({"op":operation,"glob":path})),
        "search" if !term.is_empty() => {
            Some(json!({"op":"search","glob":path,"pattern":term,"maxResults":24}))
        }
        "references" if !term.is_empty() => {
            Some(json!({"op":"references","glob":path,"name":term,"maxResults":24}))
        }
        _ => None,
    }
}
fn counts(q: &Value, key: &str) -> u64 {
    q[key].as_u64().unwrap_or(0)
}
const ROUTE: &str = "/api/workspace/offload";

#[component]
pub(super) fn NativeOffload() -> Element {
    let state = use_context::<State>();
    let mut meta = use_signal(|| Value::Null);
    let mut error = use_signal(String::new);
    let mut output = use_signal(String::new);
    let mut working = use_signal(|| false);
    let mut operation = use_signal(|| "hash".to_owned());
    let mut path = use_signal(String::new);
    let mut term = use_signal(String::new);
    let refresh = use_signal(|| 0_u64);
    let load = move || {
        let current = refresh.peek().wrapping_add(1);
        let mut tick = refresh;
        tick.set(current);
        if let Some(api) = state.local() {
            spawn(async move {
                let response = api.get::<Value>(ROUTE, &[]).await;
                if *refresh.peek() != current {
                    return;
                }
                match response {
                    Ok(v) => {
                        if meta.peek()["epoch"] != v["epoch"] {
                            output.set(String::new())
                        }
                        meta.set(v);
                    }
                    Err(e) => {
                        meta.set(Value::Null);
                        output.set(String::new());
                        error.set(e.detail);
                    }
                }
            });
        }
    };
    use_effect(move || {
        // local() is a nonreactive peek. Subscribe to the helper's identity
        // even when Research is opened before the first API handshake.
        let _api = state.api.read();
        output.set(String::new());
        error.set(String::new());
        meta.set(Value::Null);
        load();
    });
    let status = meta.read().clone();
    let active = status["panelTask"].as_u64();
    let enabled = status["enabled"] == true;
    let q = &status["queue"];
    let summary = format!(
        "В очереди и в работе · {} подписок, {} задач. Завершено {}. Отменено {}.",
        counts(q, "pendingSubscribers"),
        counts(q, "activeJobs"),
        counts(q, "completed"),
        counts(q, "cancelled")
    );
    let cache = &status["analysisCache"];
    let stats = format!(
        "Кэш AST и графа · {} попаданий, {} промахов",
        counts(&cache["ast"], "hits") + counts(&cache["graph"], "hits"),
        counts(&cache["ast"], "misses") + counts(&cache["graph"], "misses")
    );
    let model = if q["modelFenced"] == true {
        "Владение моделью удерживается до подтверждения остановки."
    } else if status["retainedOwner"] == true {
        "Есть незавершённое владение ресурсом."
    } else if status["providerConfigured"] == true {
        "Провайдер настроен. Готовность модели и допуск Governor проверяются при вызове."
    } else {
        "Локальная модель не настроена. Доступны операции CPU."
    };
    let source = status.clone();
    let submit = move |_| {
        if *working.peek() {
            return;
        }
        let Some(args) = arguments(&operation.peek(), &path.peek(), &term.peek()) else {
            error.set("Укажите один относительный путь через / и заполните поле поиска, если оно требуется.".to_owned());
            return;
        };
        let Some(api) = state.local() else { return };
        let data =
            json!({"workspace":source["workspace"],"epoch":source["epoch"],"arguments":args});
        error.set(String::new());
        output.set(String::new());
        working.set(true);
        spawn(async move {
            match api.post::<Value>("/api/workspace/offload/run", &data).await {
                Ok(v)
                    if meta.peek()["epoch"] == data["epoch"]
                        && meta.peek()["workspace"] == data["workspace"]
                        && arguments(&operation.peek(), &path.peek(), &term.peek()).as_ref()
                            == Some(&data["arguments"]) =>
                {
                    let label = match v["kind"].as_str() {
                        Some("exact-extraction") => "Точное извлечение",
                        Some("formal-inference")
                            if v["verifiedClaim"] == true
                                && v["result"]["verificationKind"] == "source-bound-extraction" =>
                        {
                            "Запись извлечена из источника и привязана к указанной версии"
                        }
                        Some("formal-inference") => "Требуется дополнительная проверка",
                        Some("deterministic") => "Детерминированно вычислено",
                        Some("local-bindings") => "Локальные связи с определениями",
                        _ if v["result"]["handoff"] == true => "Нужна проверка",
                        _ => "Локальная операция",
                    };
                    let note = if v["result"]["handoff"] == true {
                        format!(
                            " · Требуется проверка ({})",
                            match v["result"]["explanation"].as_str() {
                                Some("OPEN_HISTORY_NEEDS_REVISION") =>
                                    "полнота журнала неизвестна, укажите версию и состояние, например G-2@2=cold",
                                Some("REVISION_NOT_CONFIRMED") =>
                                    "для этой версии запись не подтверждена",
                                Some("CONFLICT") => "у одной версии есть противоречащие записи",
                                _ => v["result"]["reason"]
                                    .as_str()
                                    .unwrap_or("неполный результат"),
                            }
                        )
                    } else {
                        String::new()
                    };
                    output.set(format!(
                        "{label}{note}\n{}",
                        crate::state::prefix(&v.to_string(), 8192)
                    ));
                }
                Ok(_) => output.set(String::new()),
                Err(e) => error.set(e.detail),
            }
            working.set(false);
            load();
        });
    };
    let cancel = move |_| {
        let Some(api) = state.local() else { return };
        spawn(async move {
            let result = async {
                let v = api.get::<Value>(ROUTE, &[]).await?;
                if let Some(id) = v["panelTask"].as_u64() {
                    api.post::<Value>(
                        "/api/workspace/offload/cancel",
                        &json!({"epoch":v["epoch"],"workspace":v["workspace"],"id":id}),
                    )
                    .await?;
                }
                Ok::<(), crate::api::Error>(())
            }
            .await;
            if let Err(e) = result {
                error.set(e.detail)
            }
            load();
        });
    };
    rsx! {
        article {class:"card", "data-testid":"native-offload",
            h3 {"Native Offload"}
            if status.is_null(){p{"Нет актуальных сведений от локальной службы."}}
            else if !enabled{p{if status["reason"]=="IPC_DISABLED"{"Общая очередь IPC выключена."}else{"Локальный анализ выключен."}}}
            else{
                p{"Только разрешённая рабочая папка. Передача другим устройствам выключена."}
                p{"{model}"}
                p{"{summary}"}
                p{"{stats}"}
                if let Some(id)=active{p{"Задание №{id}"}}
                label{"Операция CPU"
                    select {value:"{operation}",onchange:move|e|{operation.set(e.value());output.set(String::new())},
                        for name in status["operations"].as_array().into_iter().flatten().chain(status["intelligence"].as_array().into_iter().flatten()).filter_map(Value::as_str) {
                            option{value:"{name}","{name}"}
                        }
                    }
                }
                label{"Путь к файлу"
                    input{value:"{path}",placeholder:"src/main.rs",oninput:move|e|{path.set(e.value());output.set(String::new())}}
                }
                if operation.read().as_str()=="typed-lookup" {
                    label { "Формальный запрос" input{value:"{term}",placeholder:"lookup X-2 color",oninput:move|e|{term.set(e.value());output.set(String::new())}} }
                } else if operation.read().as_str()=="event-state" {
                    label { "Запись .events.jsonl и проверяемая версия" input{value:"{term}",placeholder:"G-2@2=cold",oninput:move|e|{term.set(e.value());output.set(String::new())}} }
                } else if matches!(operation.read().as_str(),"references"|"search"){
                    label{"Текст или имя" input{value:"{term}",oninput:move|e|{term.set(e.value());output.set(String::new())}}}
                }
                div{class:"row-actions",
                    button{class:"secondary",disabled:*working.read()||active.is_some(),onclick:submit,"Выполнить"}
                    if *working.read()||active.is_some(){button{class:"secondary",onclick:cancel,"Отменить"}}
                }
                if !output.read().is_empty(){
                    p{"Локальное вычисление без LLM. Результат может быть сокращён для показа."}
                    pre{class:"thought","{output}"}
                }
            }
            if !error.read().is_empty(){p{role:"alert","{error}"}}
            button{class:"secondary",onclick:move|_|{error.set(String::new());load();},"Обновить состояние"}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn panel_never_replaces_empty_paths_with_workspace_scan() {
        for op in [
            "stats",
            "todo",
            "outline",
            "hash",
            "symbols",
            "deps",
            "references",
            "search",
        ] {
            assert!(arguments(op, "src/файл.js", "name").is_some());
            for path in ["", "  ", "**", "a/*.txt"] {
                assert!(arguments(op, path, "x").is_none())
            }
        }
        assert!(arguments("delegate", "one.txt", "x").is_none());
    }
}
