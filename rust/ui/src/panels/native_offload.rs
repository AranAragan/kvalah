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
    let load = move || {
        if let Some(api) = state.local() {
            spawn(async move {
                match api.get::<Value>(ROUTE, &[]).await {
                    Ok(v) => {
                        if meta.peek()["epoch"] != v["epoch"] {
                            output.set(String::new())
                        }
                        meta.set(v);
                    }
                    Err(e) => {
                        meta.set(Value::Null);
                        error.set(e.detail);
                    }
                }
            });
        }
    };
    use_effect(move || {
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
                Ok(v) => {
                    output.set(crate::state::prefix(&v.to_string(), 8192).to_string());
                }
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
                        for name in status["operations"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                            option{value:"{name}","{name}"}
                        }
                    }
                }
                label{"Путь к файлу"
                    input{value:"{path}",placeholder:"src/main.rs",oninput:move|e|{path.set(e.value());output.set(String::new())}}
                }
                if matches!(operation.read().as_str(),"references"|"search"){
                    label{"Текст или имя" input{value:"{term}",oninput:move|e|term.set(e.value())}}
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
