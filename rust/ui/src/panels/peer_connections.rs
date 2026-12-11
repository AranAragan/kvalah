use crate::state::State;
use dioxus::prelude::*;
use serde_json::{Value, json};
use std::time::Duration;

const PEERS: &str = "/api/workspace/peers";

fn status(code: &str) -> &'static str {
    match code {
        "INVITATION_CREATED" => "Приглашение готово.",
        "INVITATION_CLOSED" => "Новое подключение закрыто.",
        "PEER_PAIRED" => "Устройство подключено.",
        "PEER_CHECKED" => "Проверка связи завершена.",
        "PEER_REBOUND" => "Подпись проверена. Адрес устройства обновлён.",
        "PEER_REMOVED" => "Подключение удалено с обеих сторон.",
        "PEER_REMOVED_LOCALLY" => {
            "Подключение удалено здесь. На втором устройстве доступ нужно отозвать."
        }
        "PEER_HOST_REVOKED" => "Доступ отозван.",
        "PEER_INVITATION_INVALID" => "Вставьте приглашение целиком.",
        "PEER_ALREADY_PAIRED" => {
            "Устройство уже добавлено. Для смены адреса используйте его карточку."
        }
        "PEER_PAIR_FAILED" => {
            "Не удалось подключиться. Проверьте адрес и запросите свежее приглашение."
        }
        "PEER_PROOF_REQUIRED" => {
            "В регистрации нет ключа проверки адреса. Нужна повторная привязка."
        }
        "PEER_PROOF_REJECTED" => "Устройство не подтвердило свою подпись по этому адресу.",
        "PEER_REGISTRATION_CHANGED" => "Регистрация изменилась во время запроса. Обновите список.",
        "PEER_REGISTRATION_NOT_FOUND" => "Подключение уже удалено или отключено.",
        "PEER_SHARED_RUNTIME_ACTIVE" => "На устройстве включён общий вычислительный сервис.",
        _ => "Подключения временно недоступны.",
    }
}

#[component]
pub(super) fn PeerConnections() -> Element {
    let state = use_context::<State>();
    let mut snapshot = use_signal(|| None::<Value>);
    let mut message = use_signal(String::new);
    let mut pending = use_signal(|| false);
    let mut input = use_signal(String::new);
    use_future(move || async move {
        loop {
            let epoch = state.session.peek().epoch.clone();
            if !*pending.peek()
                && let Some(api) = state.local()
            {
                let fresh = api.get(PEERS, &[]).await;
                if state.session.peek().epoch == epoch && !*pending.peek() {
                    match fresh {
                        Ok(value) => snapshot.set(Some(value)),
                        Err(_) if snapshot.peek().is_none() => message.set(status("").into()),
                        Err(_) => {}
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(8)).await;
        }
    });
    let send = Callback::new(move |command: Value| {
        let Some(api) = state.local() else { return };
        if *pending.peek() {
            return;
        }
        let epoch = state.session.peek().epoch.clone();
        pending.set(true);
        spawn(async move {
            let result = api
                .post::<Value>(PEERS, &json!({"epoch":epoch,"command":command}))
                .await;
            if state.session.peek().epoch == epoch {
                match result {
                    Ok(value) => {
                        if value["result"] == "PEER_PAIRED" {
                            input.set(String::new());
                        }
                        message.set(status(value["result"].as_str().unwrap_or_default()).into());
                        snapshot.set(Some(value));
                    }
                    Err(error) => {
                        message.set(status(error.code.as_deref().unwrap_or_default()).into())
                    }
                }
            }
            pending.set(false);
        });
    });
    let snapshot = snapshot.read();
    let data = snapshot.as_ref().unwrap_or(&Value::Null);
    let busy = *pending.read();
    let unavailable = busy || snapshot.is_none();
    rsx! {
        article {class:"card device-details peer-connections",
            h3 {"Подключения в локальной сети"}
            div {class:"actions",
                button {class:"secondary",disabled:unavailable,onclick:move |_|send.call(json!({"action":"invite"})),
                    if data["listening"]==true {"Обновить приглашение"} else {"Создать приглашение"}
                }
                if data["listening"]==true {
                    button {class:"secondary",disabled:unavailable,onclick:move |_|send.call(json!({"action":"close"})),
                        "Закрыть приглашение"}
                }
            }
            if data["listening"]==true && data["shares_work"]!=true && data["invites"].as_array().is_some_and(Vec::is_empty) {
                p {"Нет доступного адреса локальной сети для приглашения."}
            }
            for invite in data["invites"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                div {key:"{invite}",class:"actions",
                    code {"{invite}"}
                    button {class:"secondary",onclick:{
                        let invite=invite.to_owned();
                        move |_| {
                            let copied=arboard::Clipboard::new().and_then(|mut clipboard|clipboard.set_text(invite.clone())).is_ok();
                            message.set(if copied {"Приглашение скопировано."} else {"Скопируйте приглашение вручную."}.into());
                        }
                    },"Скопировать"}
                }
            }
            label {"Приглашение с другого устройства"
                input {value:"{input}",autocomplete:"off",spellcheck:"false",maxlength:"200",
                    oninput:move|event|input.set(event.value())}
            }
            button {class:"secondary",disabled:unavailable || input.read().trim().is_empty(),
                onclick:move |_|send.call(json!({"action":"pair","invitation":input.peek().trim()})),"Подключить устройство"}
            p {role:"status", if busy {"Проверяем подключение…"} else {"{message}"}}
            for peer in data["nodes"].as_array().into_iter().flatten() {
                PeerRow {key:"{peer[\"id\"]}",peer:peer.clone(),busy,send}
            }
            if let Some(hosts)=data["hosts"].as_array() && !hosts.is_empty() {
                details {summary {"Кто может подключаться к этому устройству"}
                    for host in hosts {
                        div {key:"{host[\"id\"]}",class:"actions",
                            span {"{super::device_name(host)}"}
                            button {class:"secondary",disabled:busy,onclick:{
                                let id=host["id"].clone();
                                move |_|confirm(send,"Отозвать доступ","Отозвать доступ этого устройства?",json!({"action":"revoke","id":id}))
                            },"Отозвать доступ"}
                        }
                    }
                }
            }
        }
    }
}

fn confirm(send: Callback<Value>, title: &'static str, description: &'static str, command: Value) {
    spawn(async move {
        if rfd::AsyncMessageDialog::new()
            .set_title(title)
            .set_description(description)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            .await
            == rfd::MessageDialogResult::Yes
        {
            send.call(command);
        }
    });
}

#[component]
fn PeerRow(peer: Value, busy: bool, send: Callback<Value>) -> Element {
    let id = peer["id"].as_str().unwrap_or_default();
    let action_id = id.to_owned();
    let current = peer["address"].as_str().unwrap_or_default();
    let pinned = peer["proof_pinned"] == true;
    let connection = if peer["connected"] == true {
        "На связи"
    } else if peer["stale"] == true {
        "Последние данные устарели"
    } else if peer["checked_at"].is_number() {
        "Связь не подтверждена"
    } else {
        "Ожидает проверки"
    };
    let mut address = use_signal(String::new);
    rsx! {
        section {class:"card compact",
            h4 {"{super::device_name(&peer)}"}
            p {"{connection} · {current}"}
            div {class:"actions",
                button {class:"secondary",disabled:busy,onclick:{
                    let id=id.to_owned();
                    move |_|send.call(json!({"action":"check","id":id}))
                },"Проверить связь"}
                button {class:"secondary",disabled:busy,onclick:{
                    let id=id.to_owned();
                    move |_|confirm(send,"Удалить подключение","Удалить подключение к этому устройству?",json!({"action":"remove","id":id}))
                },"Удалить подключение"}
            }
            if pinned {
                details {summary {"Сменить адрес"}
                    label {"Новый адрес и порт"
                        input {value:"{address}",placeholder:"192.168.1.12:47317",maxlength:"120",
                            autocomplete:"off",spellcheck:"false",oninput:move|event|address.set(event.value())}
                    }
                    button {class:"secondary",disabled:busy || address.read().trim().is_empty(),
                        onclick:move |_|send.call(json!({"action":"rebind","id":action_id,"address":address.peek().trim()})),
                        "Проверить подпись и сохранить"}
                }
            }
        }
    }
}
