use serde_json::{Value, json};
use std::{fs, io, path::Path};

pub const LANGUAGES: [&str; 10] = [
    "ru", "en", "uk", "de", "fr", "es", "pt-BR", "zh-CN", "tr", "ja",
];

pub fn reply_instruction(language: &str, auto: bool) -> String {
    if auto {
        return "You are a local assistant. Reply in the language of the user's latest message; be concise and to the point.".into();
    }
    let names = [
        "Russian",
        "English",
        "Ukrainian",
        "German",
        "French",
        "Spanish",
        "Brazilian Portuguese",
        "Simplified Chinese",
        "Turkish",
        "Japanese",
    ];
    let index = LANGUAGES
        .iter()
        .position(|lang| *lang == language)
        .unwrap_or_default();
    format!(
        "You are a local assistant. Always reply in {} unless the user explicitly asks for another language; be concise and to the point. Code, identifiers, file names and commands stay as they are.",
        names[index]
    )
}

pub struct Translations(Value);

impl Translations {
    pub fn load(public: &Path) -> io::Result<Self> {
        let mut dictionaries = json!({});
        for lang in LANGUAGES {
            let file = public.join("i18n").join(format!("{lang}.json"));
            dictionaries[lang] = serde_json::from_slice(&fs::read(file)?)?;
        }
        Ok(Self(dictionaries))
    }

    pub fn get<'a>(&'a self, lang: &str, key: &'a str) -> &'a str {
        self.0[lang][key]
            .as_str()
            .or_else(|| self.0["en"][key].as_str())
            .unwrap_or(key)
    }

    pub fn format(
        &self,
        lang: &str,
        key: &str,
        n: Option<usize>,
        params: &[(&str, &str)],
    ) -> String {
        let resolve = |language: &str| {
            let entry = &self.0[language][key];
            entry.as_str().or_else(|| {
                let form = plural(language, n?);
                entry[form].as_str().or_else(|| entry["other"].as_str())
            })
        };
        let template = resolve(lang).or_else(|| resolve("en")).unwrap_or(key);
        let count = n.map(|value| value.to_string());
        let mut output = String::new();
        let mut remaining = template;
        while let Some((before, rest)) = remaining.split_once('{') {
            output.push_str(before);
            let Some((name, tail)) = rest.split_once('}') else {
                output.push('{');
                output.push_str(rest);
                return output;
            };
            if let Some(value) = count.as_deref().filter(|_| name == "n").or_else(|| {
                params
                    .iter()
                    .find_map(|(key, value)| (*key == name).then_some(*value))
            }) {
                output.push_str(value);
            } else {
                output.push('{');
                output.push_str(name);
                output.push('}');
            }
            remaining = tail;
        }
        output.push_str(remaining);
        output
    }

    pub fn script(&self) -> String {
        format!(
            "window.KV_LOCALES={};\n",
            self.0.to_string().replace('<', "\\u003c")
        )
    }

    pub fn default_title(&self, title: &str) -> bool {
        LANGUAGES
            .iter()
            .any(|lang| self.0[*lang]["chat.new"].as_str() == Some(title))
    }
}

fn plural(lang: &str, n: usize) -> &'static str {
    match lang {
        "ru" | "uk" => match (n % 10, n % 100) {
            (1, tail) if tail != 11 => "one",
            (2..=4, tail) if !(12..=14).contains(&tail) => "few",
            _ => "many",
        },
        "zh-CN" | "ja" => "other",
        "fr" | "pt-BR" if n <= 1 => "one",
        "es" | "fr" | "pt-BR" if n != 0 && n.is_multiple_of(1_000_000) => "many",
        _ if n == 1 => "one",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_limit_uses_each_dictionary_and_actual_count() {
        let public = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../public");
        let translations = Translations::load(&public).unwrap();
        let key = "srv.stepLimit";
        for lang in LANGUAGES {
            for n in [0, 1, 2, 4, 5, 11, 14, 21, 22, 60] {
                let entry = &translations.0[lang][key];
                let form = plural(lang, n);
                let expected = entry[form]
                    .as_str()
                    .or_else(|| entry["other"].as_str())
                    .unwrap();
                let message = translations.format(lang, key, Some(n), &[]);
                assert_eq!(
                    message,
                    expected.replace("{n}", &n.to_string()),
                    "{lang} {n}"
                );
                assert!(message.contains(&n.to_string()) && !message.contains("{n}"));
            }
        }
        assert_eq!(
            [0, 1, 2, 4, 5, 11, 14, 21, 22, 60].map(|n| plural("ru", n)),
            [
                "many", "one", "few", "few", "many", "many", "many", "one", "few", "many"
            ]
        );
        assert_eq!(plural("pt-BR", 0), "one");
        assert_eq!(plural("ja", 1), "other");
        assert_eq!(
            translations.format("missing", key, Some(2), &[]),
            translations.format("en", key, Some(2), &[])
        );
    }

    #[test]
    fn named_parameters_are_substituted_once_and_fallback_uses_english_rules() {
        let translations =
            Translations(json!({"en":{"test":{"one":"{n} {file}","other":"{n}: {file}"}}}));
        assert_eq!(
            translations.format("ru", "test", Some(21), &[("file", "{n}")]),
            "21: {n}"
        );
        assert_eq!(
            translations.format("ru", "unknown", Some(5), &[]),
            "unknown"
        );
    }
}
