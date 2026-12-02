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
