//! A draft stays local until Apply. A change of profile or server revision
//! remounts the editor so stale input cannot overwrite another device.
use dioxus::prelude::*;
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Limits {
    pub revision: u64,
    hours: f64,
    cpu: u8,
    gpu: u8,
}

impl Limits {
    pub fn read(value: &Value) -> Option<Self> {
        let limits = Self {
            revision: value["revision"].as_u64()?,
            hours: value["daily_hours"].as_f64()?,
            cpu: value["cpu_target_pct"].as_u64()?.try_into().ok()?,
            gpu: value["gpu_target_pct"].as_u64()?.try_into().ok()?,
        };
        limits.valid().then_some(limits)
    }

    fn valid(self) -> bool {
        (1.0..=24.0).contains(&self.hours)
            && [self.cpu, self.gpu]
                .into_iter()
                .all(|n| n <= 100 && n.is_multiple_of(5))
    }

    fn full(self) -> bool {
        self.hours > 12.0 || self.cpu > 50 || self.gpu > 50
    }

    fn patch(self, confirmed: bool) -> Option<Value> {
        if !self.valid() || (self.full() && !confirmed) {
            return None;
        }
        Some(json!({"revision":self.revision,"policy":{
            "daily_hours":self.hours,"extended_hours":self.hours>12.0,
            "cpu_target_pct":self.cpu,"gpu_target_pct":self.gpu,
            "profile":if self.full() {"full"} else {"custom"}
        }}))
    }
}

#[component]
fn Target(
    label: &'static str,
    mut target: Signal<u8>,
    mut confirmed: Signal<bool>,
    disabled: bool,
) -> Element {
    rsx! {
        label {
            "{label}"
            select { class:"select",disabled,value:"{target}",
                onchange:move|event|if let Ok(n)=event.value().parse() {
                    target.set(n);
                    confirmed.set(false);
                },
                for pct in (0..=100).step_by(5) {
                    option {key:"{pct}",value:"{pct}",selected: pct == i32::from(*target.read()),"{pct} %"}
                }
            }
        }
    }
}

#[component]
pub(super) fn Editor(limits: Limits, disabled: bool, on_save: EventHandler<Value>) -> Element {
    let mut hours = use_signal(|| limits.hours.to_string());
    let cpu = use_signal(|| limits.cpu);
    let gpu = use_signal(|| limits.gpu);
    let mut confirmed = use_signal(|| false);
    let next = Limits {
        revision: limits.revision,
        hours: hours
            .read()
            .trim()
            .replace(',', ".")
            .parse()
            .unwrap_or_default(),
        cpu: *cpu.read(),
        gpu: *gpu.read(),
    };
    let patch = next.patch(*confirmed.read());
    rsx! {
        article { class:"card",
            h3 {"Лимиты вычислений"}
            p {role:"status","Сохранено · {limits.hours} ч в сутки · CPU {limits.cpu}% · GPU {limits.gpu}%"}
            label {"Часов в сутки от 1 до 24"
                input { class:"field", disabled, r#type:"number", min:"1", max:"24", step:"any",
                    value:"{hours}", oninput:move|event|{
                        hours.set(event.value());
                        confirmed.set(false);
                    }
                }
            }
            div {class:"row-actions",
                Target {label:"Доля CPU",target:cpu,confirmed,disabled}
                Target {label:"Доля GPU",target:gpu,confirmed,disabled}
            }
            p {"В суточный бюджет входят паузы во время задания. Доли задают число потоков CPU и интервалы работы GPU. Мгновенная загрузка может быть выше."}
            if !next.valid() {
                p {role:"alert","Укажите от 1 до 24 часов. Можно ввести часть часа."}
            } else {
                if next.cpu==0 || next.gpu==0 {
                    p {"При доле 0% задания, требующие этого ресурса, приостанавливаются."}
                }
                if next.full() {
                    label {
                        input {r#type:"checkbox",disabled,checked:*confirmed.read(),
                            onchange:move|event|confirmed.set(event.checked())}
                        "Разрешаю расширенные лимиты свыше 12 часов в сутки или 50% ресурсов."
                    }
                }
            }
            button {class:"primary",disabled:disabled || next==limits || patch.is_none(),
                onclick:move |_|if let Some(value)=patch.clone(){on_save.call(value)},
                "Сохранить лимиты"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_hours_and_targets_require_explicit_extended_opt_in() {
        let mut d = Limits::read(
            &json!({"revision":7,"daily_hours":4,"cpu_target_pct":10,"gpu_target_pct":10}),
        )
        .unwrap();
        d.hours = 24.;
        d.gpu = 25;
        assert!(d.patch(false).is_none());
        assert_eq!(
            d.patch(true).unwrap(),
            json!({"revision":7,"policy":{"daily_hours":24.0,"extended_hours":true,"cpu_target_pct":10,"gpu_target_pct":25,"profile":"full"}})
        );
        d.hours = 2.5;
        d.cpu = 55;
        assert!(d.patch(false).is_none());
        assert_eq!(d.patch(true).unwrap()["policy"]["extended_hours"], false);
        d.cpu = 0;
        assert_eq!(d.patch(false).unwrap()["policy"]["profile"], "custom");
        d.hours = 25.;
        assert!(d.patch(true).is_none());
    }
}
