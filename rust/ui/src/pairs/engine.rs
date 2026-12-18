//! Redacted local preview only. The service revalidates the enrollment,
//! origin, runtime and Governor. No status file grants authority.
use super::{Path, Value, json, read};
use dioxus::prelude::*;

pub(super) fn profile(root: &Path) -> Value {
    if !cfg!(feature = "lab-engine") || !root.join(".kvalah-desktop-lab").is_file() {
        return Value::Null;
    }
    let cfg = read(root, "pair.json");
    let job = &cfg["job"];
    let task = job["task"].as_str().unwrap_or_default();
    let queue = task.starts_with("queue01-");
    if !(queue || task.starts_with("engine01-")) || cfg["holdout"] == true {
        return Value::Null;
    }
    let prompt = job["prompt"].as_str().unwrap_or_default();
    let n = cfg["members"].as_array().map_or(0, Vec::len);
    let pins = cfg["members"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .map(super::short)
        .collect::<Vec<_>>();
    let forecast = read(root, "forecast.json");
    let calibration = read(root, "calibration.json");
    let bytes = calibration["nodes"].as_array().and_then(|nodes| {
        cfg["members"]
            .as_array()?
            .iter()
            .try_fold(0u64, |sum, pin| {
                sum.checked_add(nodes.iter().find(|v| v["pin"] == *pin)?["missing_bytes"].as_u64()?)
            })
    });
    let excluded = forecast["excluded"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .map(|item| (super::short(&item[0]), super::short(&item[1])))
        .collect::<Vec<_>>();
    json!({"job":{"task":task,"experiment":job["experiment"]},"worker":queue && cfg["coordinator"]==false,
        "pins":pins,"excluded":excluded,"bytes":bytes,"forecast":forecast["finish_us"],
        "partial":prompt.starts_with("engine01-tail-") && (n==1 || cfg["coordinator"]==false),
        "offline":if matches!(prompt,"queue01-t3f"|"queue01-recovery"){30}else{0},
        "pending":root.join("pending.json").exists() && !root.join("reconciled.json").exists()})
}

pub(super) fn status(value: &Value, running: bool, ru: bool) -> &'static str {
    let r = &value["report"];
    if value["engine"]["guarded"] == true {
        return if value["revoked"] == true {
            [
                "Stop requested, verify release",
                "Запрошена остановка. Проверьте освобождение",
            ]
        } else {
            [
                "Lab permission unavailable",
                "Лабораторный допуск недоступен",
            ]
        }[usize::from(ru)];
    }
    if value["engine"]["delivery"] == true {
        return if r["state"] == "recorded" {
            ["Local record saved", "Результат записан"]
        } else if running {
            ["In progress", "Выполняется"]
        } else if r["state"] == "inspect" {
            ["Check session", "Требуется сверка"]
        } else {
            ["Ready", "Готово"]
        }[usize::from(ru)];
    }
    let complete = r["state"] == "completed" && !running;
    let msg = if complete
        && r["result"]["passes"].as_array().is_some_and(|passes| {
            passes.len() != 2
                || passes.iter().any(|pass| {
                    !pass["events"].as_array().is_some_and(|events| {
                        events.len() == 21
                            && events
                                .iter()
                                .all(|e| e["timely"] == true && e["matching"] == true)
                    })
                })
        }) {
        ["Finished with discrepancies", "Есть расхождения"]
    } else if complete {
        ["Accepted", "Принято"]
    } else if value["revoked"] == true && running {
        ["Confirming stop", "Остановка подтверждается"]
    } else if value["engine"]["pending"] == true || r["state"] == "pending_reconciliation" {
        [
            "Saved locally · waiting for receipt",
            "Сохранено локально · ожидается квитанция",
        ]
    } else if value["revoked"] == true || (!running && r["state"] == "interrupted") {
        ["Reconciliation required", "Требуется сверка"]
    } else if value["admission"]["waiting"] == true || !running {
        ["Awaiting permission", "Ожидает разрешения"]
    } else if value["live"]["op"] == "stop" {
        ["Verifying", "Проверяется"]
    } else if value["live"]["op"].is_string() {
        ["Computing", "Считает"]
    } else if value["admitted"] == true && value["engine"]["worker"] == true {
        [
            "Disconnected or awaiting work",
            "Нет связи или ожидается задание",
        ]
    } else {
        ["Loading", "Загружает"]
    };
    msg[usize::from(ru)]
}
#[component]
pub(super) fn Panel(data: Value, ru: bool) -> Element {
    let plan = &data["engine"];
    let tr = |en, rus| if ru { rus } else { en };
    let pins = plan["pins"]
        .as_array()
        .into_iter()
        .flatten()
        .map(super::text)
        .collect::<Vec<_>>()
        .join(" · ");
    let excluded = plan["excluded"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| format!("{} ({})", super::text(&v[0]), super::text(&v[1])))
        .collect::<Vec<_>>()
        .join(" · ");
    let backend = super::text(&data["live"]["backend"]);
    let verified = data["report"]["result"]["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .map(|node| super::short(&node["backend"]))
        .collect::<Vec<_>>()
        .join(" · ");
    let weights = if plan["partial"] == true {
        tr("Layers 20–23 + output", "Слои 20–23 и выход")
    } else {
        tr("Full model", "Полная модель")
    };
    let bytes = super::mib(&plan["bytes"]);
    let forecast = super::seconds(&plan["forecast"]);
    let limit = super::text(&plan["offline"]);
    let confirmed = data["report"]["result"]["passes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pass| pass["events"].as_array())
        .flatten()
        .filter(|event| event["matching"] == true && event["timely"] == true)
        .count();
    rsx! {
        article { role:"status",
            h2 { "Native Engine 01" }
            p { {tr("Enrolled devices","Участники профиля")} " · {pins}" }
            if !verified.is_empty(){p{{tr("Confirmed backends","Подтверждённые исполнители")} " · {verified}"}}
            if !excluded.is_empty(){p{{tr("Excluded by forecast","Исключены по прогнозу")} " · {excluded}"}}
            p { {tr("Forecast · missing weights","Прогноз · недостающие веса")} " · {forecast} · {bytes}" }
            p { {tr("Local runtime","Местный исполнитель")} " · {backend} · {weights}" }
            p { {tr("Maximum offline window per grant","Предел автономности на задание")} " · {limit} s" }
            if data["report"]["state"]=="completed" && data["report"]["result"]["passes"].is_array(){
                p { {tr("Verified on time across both passes","Проверено вовремя за два прохода")} " · {confirmed} / 42" }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_passes_are_not_accepted() {
        let data = json!({"report":{"state":"completed","result":{"passes":[{"events":[]}]}}});
        assert_eq!(status(&data, false, true), "Есть расхождения");
    }
    #[test]
    fn never_convert_a_local_outbox_or_stop_request_to_acceptance() {
        let mut value =
            json!({"report":{"state":"pending_reconciliation"},"engine":{"pending":true}});
        assert!(status(&value, false, false).starts_with("Saved"));
        value["revoked"] = true.into();
        assert_eq!(status(&value, true, true), "Остановка подтверждается");
        value["engine"]["pending"] = false.into();
        value["report"]["state"] = "interrupted".into();
        assert_eq!(status(&value, false, true), "Требуется сверка");
    }
}
