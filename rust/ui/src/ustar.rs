use crate::{
    state::{Page, State},
    view::{Glyph, uri},
};
use dioxus::prelude::*;
use dioxus_document::Eval;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::LazyLock,
    time::Duration,
};

const TOTAL: u8 = 29;
const MAX_ACTIVE: usize = 16;
const MAX_TERMINALS: usize = 64;

static SPRITES: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        &include_bytes!("../assets/ustar-00.png")[..],
        include_bytes!("../assets/ustar-01.png"),
        include_bytes!("../assets/ustar-02.png"),
        include_bytes!("../assets/ustar-03.png"),
        include_bytes!("../assets/ustar-04.png"),
        include_bytes!("../assets/ustar-05.png"),
        include_bytes!("../assets/ustar-06.png"),
        include_bytes!("../assets/ustar-07.png"),
        include_bytes!("../assets/ustar-08.png"),
        include_bytes!("../assets/ustar-09.png"),
        include_bytes!("../assets/ustar-10.png"),
        include_bytes!("../assets/ustar-11.png"),
    ]
    .into_iter()
    .map(|png| uri("image/png", png))
    .collect()
});

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
struct Snapshot {
    epoch: String,
    observed_at: u64,
    available: bool,
    connected: bool,
    on_ac: bool,
    tasks: Vec<TaskView>,
    terminals: Vec<Terminal>,
    language: String,
    labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
struct TaskView {
    id: String,
    progress: Option<f64>,
    paused: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
struct Terminal {
    assignment: String,
    status: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Display {
    id: Option<String>,
    target: u8,
    status: &'static str,
    unknown: bool,
}

#[derive(Default)]
struct Research {
    source: Snapshot,
    order: VecDeque<String>,
    terminal_order: VecDeque<Terminal>,
    seen: VecDeque<String>,
    lost: bool,
    houses: usize,
    blocks: u8,
}

impl Research {
    fn apply(&mut self, snapshot: Snapshot) {
        let fresh_epoch = self.source.epoch != snapshot.epoch;
        if !fresh_epoch && snapshot.observed_at < self.source.observed_at {
            return;
        }
        self.lost = false;
        for task in snapshot.tasks.iter().take(MAX_ACTIVE) {
            if !self.order.contains(&task.id)
                && self.order.len() < MAX_ACTIVE
                && !self.seen.contains(&task.id)
            {
                self.order.push_back(task.id.clone());
            }
        }
        for terminal in snapshot.terminals.iter().take(MAX_TERMINALS / 2) {
            if self.seen.contains(&terminal.assignment) {
                continue;
            }
            if self.seen.len() == MAX_TERMINALS {
                self.seen.pop_front();
            }
            self.seen.push_back(terminal.assignment.clone());
            if fresh_epoch && !self.order.contains(&terminal.assignment) {
                continue;
            }
            if self.terminal_order.len() < MAX_ACTIVE {
                self.terminal_order.push_back(terminal.clone());
            }
        }
        if snapshot.connected && !snapshot.tasks.is_empty() {
            self.order.retain(|id| {
                snapshot.tasks.iter().any(|task| task.id == *id)
                    || self
                        .terminal_order
                        .iter()
                        .any(|item| item.assignment == *id)
            });
        }
        self.source = snapshot;
    }

    fn display(&self) -> Display {
        let terminal = if let Some(active) = self.order.front() {
            self.terminal_order
                .iter()
                .find(|item| item.assignment == *active)
        } else {
            self.terminal_order.front()
        };
        if let Some(terminal) = terminal {
            let status = match terminal.status.as_str() {
                "succeeded" => "succeeded",
                "cancelled" => "cancelled",
                _ => "failed",
            };
            return Display {
                id: Some(terminal.assignment.clone()),
                target: if status == "succeeded" { TOTAL } else { 0 },
                status,
                unknown: false,
            };
        }
        let Some(id) = self.order.front() else {
            return Display {
                status: "idle",
                ..Display::default()
            };
        };
        let active = self.source.tasks.iter().find(|task| task.id == *id);
        let progress = active
            .and_then(|task| task.progress)
            .filter(|value| value.is_finite());
        Display {
            id: Some(id.clone()),
            target: progress.map_or(0, |value| {
                ((value.clamp(0.0, 1.0) * f64::from(TOTAL)).floor() as u8).min(TOTAL - 1)
            }),
            status: if self.lost || !self.source.connected || active.is_none() {
                "offline"
            } else if active.is_some_and(|task| task.paused) {
                "paused"
            } else {
                "working"
            },
            unknown: progress.is_none(),
        }
    }

    fn place(&mut self, id: &str, blocks: u8, completed: bool) -> bool {
        let view = self.display();
        if view.id.as_deref() != Some(id)
            || blocks > view.target
            || (completed && (blocks != TOTAL || view.status != "succeeded"))
        {
            return false;
        }
        self.blocks = blocks;
        if completed
            && self
                .terminal_order
                .iter()
                .any(|terminal| terminal.assignment == id && terminal.status == "succeeded")
        {
            // Confirm once in the Rust projection. The render loop never owns research status.
            self.houses = self.houses.saturating_add(1);
            self.remove_terminal(id);
            return true;
        }
        false
    }

    fn remove_terminal(&mut self, id: &str) {
        self.order.retain(|active| active != id);
        self.terminal_order
            .retain(|terminal| terminal.assignment != id);
    }
}

#[derive(Serialize)]
struct Scene<'a> {
    id: Option<String>,
    target: u8,
    status: &'static str,
    night: bool,
    paused: bool,
    on_ac: bool,
    complete_label: &'a str,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SceneEvent {
    Position {
        id: Option<String>,
        blocks: u8,
        completed: bool,
    },
    Visibility {
        visible: bool,
    },
    Error,
}

fn label<'a>(source: &'a Snapshot, key: &str, fallback: &'a str) -> &'a str {
    source.labels.get(key).map_or(fallback, String::as_str)
}

fn numbers(template: &str, n: usize) -> String {
    template
        .replace("{n}", &n.to_string())
        .replace("{total}", &TOTAL.to_string())
}

#[component]
pub fn Mascot() -> Element {
    let mut state = use_context::<State>();
    let mut research = use_signal(Research::default);
    let mut bridge = use_signal(|| None::<Eval>);
    let mut visible = use_signal(|| false);
    let mut night = use_signal(|| None::<bool>);
    let mut paused = use_signal(|| false);
    let mut sprite_error = use_signal(|| false);
    let mut last_display = use_signal(Display::default);
    use_drop(move || {
        if let Some(scene) = *bridge.peek() {
            let _ = scene.send(json!({"command":"dispose"}));
        }
    });
    use_resource(move || {
        let api = state.api.read().clone();
        let enabled = *visible.read();
        let _language = state.settings.read()["language"]
            .as_str()
            .map(str::to_owned);
        async move {
            let Some(api) = api.filter(|_| enabled) else {
                return;
            };
            loop {
                let period = match api.get::<Snapshot>("/api/workspace/research", &[]).await {
                    Ok(snapshot) => {
                        let period = if snapshot.available { 2000 } else { 12000 };
                        research.write().apply(snapshot);
                        period
                    }
                    Err(_) => {
                        research.write().lost = true;
                        4000
                    }
                };
                tokio::time::sleep(Duration::from_millis(period)).await;
            }
        }
    });
    use_effect(move || {
        let Some(scene) = *bridge.read() else { return };
        let view = research.read();
        let display = view.display();
        let theme = state.theme.read();
        let night = night.read().unwrap_or(theme.as_str() == "dark");
        let paused = *paused.read();
        let on_ac = !view.lost && view.source.on_ac;
        let complete_label = label(&view.source, "complete", "ГОТОВО!");
        let _ = scene.send(json!({"command":"update","view":Scene{
            id:display.id.clone(), target:display.target, status:display.status,night,paused,on_ac,complete_label,
        }}));
        drop(view);
        if display != *last_display.peek() {
            if last_display.peek().id != display.id && display.id.is_some() {
                research.write().blocks = 0;
            }
            if matches!(display.status, "failed" | "cancelled") {
                research.write().blocks = 0;
                let owner = display.id.clone();
                spawn(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if let Some(id) = owner {
                        research.write().remove_terminal(&id);
                    }
                });
            }
            last_display.set(display);
        }
    });
    let current = research.read();
    let source = &current.source;
    let display = current.display();
    let paused_now = *paused.read();
    let status = if *sprite_error.read() {
        label(source, "error", "Спрайты Устара не загрузились")
    } else if paused_now {
        label(source, "paused", "Анимация на паузе")
    } else {
        match display.status {
            "working" if display.unknown => {
                label(source, "unknown", "Исследование идёт, прогресс неизвестен")
            }
            "working" => label(source, "busy", "Устар строит…"),
            "succeeded" => label(source, "celebrate", "Дом готов!"),
            "offline" => label(source, "disconnected", "Связь прервана"),
            "paused" => label(source, "paused", "Анимация на паузе"),
            "failed" => label(source, "failed", "Исследование завершилось с ошибкой"),
            "cancelled" => label(source, "cancelled", "Исследование отменено"),
            _ => label(source, "idle", "Устар отдыхает"),
        }
    };
    let count = numbers(
        label(source, "count", "{n} / {total} блоков"),
        current.blocks.into(),
    );
    let houses = numbers(label(source, "houses", "Построено: {n}"), current.houses);
    let percent = u32::from(current.blocks) * 100 / u32::from(TOTAL);
    let stage_hint = label(
        source,
        "stage",
        "Устар на цифровой стройке. Нажмите, чтобы поздороваться",
    );
    let pause_hint = if paused_now {
        label(source, "resume", "Продолжить анимацию")
    } else {
        label(source, "pause", "Приостановить анимацию")
    };
    let pause_glyph = if paused_now { "play" } else { "pause" };
    let meter_value = (!display.unknown).then(|| percent.to_string());
    rsx! {
        section {class:"mascot",aria_label:label(source,"widget","Устар — маскот Kvalah"),
            div {class:"mascot-head",
                span {class:if display.status=="working" {"mascot-light busy"} else {"mascot-light"}}
                span {class:"mascot-status",aria_live:"polite","{status}"}
                button {class:"icon",aria_label:label(source,"time","Сменить время суток"),
                    onclick:move |_|{
                        let value=night.peek().unwrap_or(state.theme.peek().as_str()=="dark");
                        night.set(Some(!value));
                    },Glyph{name:"theme"} }
                button {class:"icon",aria_label:pause_hint,aria_pressed:"{paused_now}",
                    onclick:move |_|paused.toggle(),Glyph{name:pause_glyph} }
            }
            button {class:"ustar-stage",aria_label:stage_hint,
                onclick:move |_|if let Some(scene)=*bridge.peek(){let _=scene.send(json!({"command":"greet"}));},
                canvas {id:"ustar-canvas",width:"640",height:"268",aria_hidden:"true",
                    onmounted:move |_|{
                        let mut scene=dioxus_document::eval(concat!(include_str!("ustar-scene.js"), r#"
                            const canvas = document.getElementById("ustar-canvas");
                            if (!canvas) return;
                            const sprites = await dioxus.recv();
                            const scene = mountUstar(canvas, sprites, data => dioxus.send(data));
                            try {
                                for (;;) {
                                    const next = await dioxus.recv();
                                    if (!next || next.command === "dispose") break;
                                    if (next.command === "update") scene.update(next.view);
                                    if (next.command === "greet") scene.greet();
                                }
                            } finally {
                                scene.dispose();
                            }
                        "#));
                        let _ = scene.send(SPRITES.as_slice());
                        bridge.set(Some(scene));
                        spawn(async move {
                            while let Ok(event)=scene.recv::<SceneEvent>().await {
                                match event {
                                    SceneEvent::Visibility{visible:observed}=>visible.set(observed),
                                    SceneEvent::Position{id:Some(id),blocks,completed}=>{
                                        research.write().place(&id,blocks,completed);
                                    }
                                    SceneEvent::Position{id:None,..}=>{},
                                    SceneEvent::Error=>sprite_error.set(true),
                                }
                            }
                        });
                    }
                }
            }
            div {class:"mascot-meter",role:"progressbar",aria_label:label(source,"progress","Прогресс строительства"),
                aria_valuemin:"0",aria_valuemax:"100",aria_valuenow:meter_value,
                span {style:"width:{percent}%"}
            }
            div {class:"mascot-counts",span {"{count}"} span {aria_live:"polite","{houses}"} }
        }
        button {class:"mascot-research",onclick:move |_|state.page.set(Page::Research),
            Glyph{name:"research"} "Исследования"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, progress: Option<f64>) -> TaskView {
        TaskView {
            id: id.to_owned(),
            progress,
            paused: false,
        }
    }

    fn terminal(id: &str, status: &str) -> Terminal {
        Terminal {
            assignment: id.to_owned(),
            status: status.to_owned(),
        }
    }

    #[test]
    fn houses_follow_exact_terminal_and_ignore_initial_history_duplicates_and_late_poll() {
        let mut adapter = Research::default();
        let old = terminal("old", "succeeded");
        let mut snapshot = Snapshot {
            epoch: "epoch".into(),
            observed_at: 1,
            connected: true,
            available: true,
            on_ac: true,
            tasks: vec![task("A", Some(0.0)), task("B", None)],
            terminals: vec![old],
            ..Snapshot::default()
        };
        adapter.apply(snapshot.clone());
        assert_eq!(adapter.display().target, 0);
        assert_eq!(adapter.houses, 0);
        snapshot.observed_at = 2;
        snapshot.tasks.reverse();
        snapshot.tasks[1].progress = Some(0.5);
        adapter.apply(snapshot.clone());
        assert_eq!(adapter.display().id.as_deref(), Some("A"));
        assert_eq!(adapter.display().target, 14);
        let delayed = snapshot.clone();
        snapshot.observed_at = 3;
        snapshot.tasks[1].progress = Some(1.0);
        snapshot.terminals.push(terminal("B", "succeeded"));
        adapter.apply(snapshot.clone());
        assert_eq!(adapter.display().target, 28);
        assert!(!adapter.place("A", 29, true));
        snapshot.observed_at = 4;
        snapshot.connected = false;
        adapter.apply(snapshot.clone());
        assert_eq!(adapter.display().status, "offline");
        adapter.apply(delayed);
        assert_eq!(adapter.display().status, "offline");
        snapshot.observed_at = 5;
        snapshot.connected = true;
        snapshot.terminals.push(terminal("A", "succeeded"));
        adapter.apply(snapshot.clone());
        assert_eq!(adapter.display().target, 29);
        assert!(adapter.place("A", 29, true));
        assert!(!adapter.place("A", 29, true));
        assert_eq!(adapter.display().id.as_deref(), Some("B"));
        assert!(adapter.place("B", 29, true));
        assert_eq!(adapter.houses, 2);
        adapter.apply(snapshot);
        assert_eq!(adapter.display().status, "idle");
    }

    #[test]
    fn unknown_and_cancelled_jobs_never_award_a_house() {
        let mut adapter = Research::default();
        let mut snapshot = Snapshot {
            epoch: "epoch".into(),
            observed_at: 1,
            connected: true,
            tasks: vec![task("A", None)],
            ..Snapshot::default()
        };
        adapter.apply(snapshot.clone());
        assert!(adapter.display().unknown);
        snapshot.observed_at = 2;
        snapshot.tasks[0].paused = true;
        adapter.apply(snapshot.clone());
        assert_eq!(adapter.display().status, "paused");
        snapshot.observed_at = 3;
        snapshot.terminals = vec![terminal("A", "cancelled")];
        adapter.apply(snapshot);
        assert_eq!(adapter.display().status, "cancelled");
        assert!(!adapter.place("A", 29, true));
        adapter.remove_terminal("A");
        assert_eq!(adapter.houses, 0);
    }
}
