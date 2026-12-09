use super::{ApiError, ApiResult, chats};
use base64::{Engine, engine::general_purpose::STANDARD};
use hyper::body::Bytes;
use quick_xml::{Reader, events::Event};
use serde_json::Value;
use std::{
    io::{Cursor, Read},
    path::Path,
};

pub(super) const INPUT_LIMIT: usize = 20 << 20;
const EXTRACT_LIMIT: usize = 100000;

pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub bytes: Bytes,
    pub image: bool,
    pub text: Option<String>,
}

pub fn prepare(request: &Value) -> ApiResult<Attachment> {
    let encoded = request["base64"].as_str().unwrap_or_default();
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| ApiError::bad("srv.badJson"))?;
    prepare_raw(
        request["name"].as_str().unwrap_or("file"),
        request["mime"]
            .as_str()
            .unwrap_or("application/octet-stream"),
        bytes.into(),
    )
}

pub(super) fn prepare_raw(name: &str, mime: &str, bytes: Bytes) -> ApiResult<Attachment> {
    if bytes.len() > INPUT_LIMIT || mime.len() > 128 {
        return Err(ApiError::bad("srv.fileTooBig"));
    }
    let name = Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let image = matches!(mime, "image/png" | "image/jpeg" | "image/webp");
    let extension = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let text = if image {
        None
    } else if extension == "pdf" || mime == "application/pdf" {
        Some(pdf(&bytes)?)
    } else if extension == "docx" {
        Some(docx(&bytes)?)
    } else if plain(&extension, mime) {
        let visible = bytes.len().min(EXTRACT_LIMIT);
        Some(String::from_utf8_lossy(&bytes[..visible]).into_owned())
    } else {
        None
    };
    Ok(Attachment {
        name: chats::limit(name, 180).into(),
        mime: mime.into(),
        bytes,
        image,
        text,
    })
}

fn plain(extension: &str, mime: &str) -> bool {
    mime.starts_with("text/")
        || [
            "application/json",
            "application/xml",
            "application/javascript",
            "application/x-yaml",
        ]
        .iter()
        .any(|p| mime.starts_with(p))
        || matches!(
            extension,
            "txt"
                | "md"
                | "csv"
                | "tsv"
                | "json"
                | "jsonl"
                | "js"
                | "mjs"
                | "cjs"
                | "jsx"
                | "ts"
                | "tsx"
                | "py"
                | "go"
                | "rs"
                | "java"
                | "cs"
                | "html"
                | "css"
                | "xml"
                | "yaml"
                | "yml"
                | "log"
                | "sql"
                | "ps1"
                | "sh"
                | "toml"
                | "ini"
                | "srt"
        )
}

fn malformed() -> ApiError {
    ApiError {
        detail: Some("Unable to extract text from this document.".into()),
        ..ApiError::bad("srv.badJson")
    }
}

fn pdf(bytes: &[u8]) -> ApiResult<String> {
    let document = lopdf::Document::load_mem(bytes).map_err(|_| malformed())?;
    let mut output = String::new();
    let mut extracted = false;
    for (page, _) in document.get_pages().into_iter().take(100) {
        let text = document
            .extract_text_with_limit(&[page], 4 << 20)
            .map_err(|_| malformed())?;
        extracted |= !text.trim().is_empty();
        output.push_str(&format!("\nСтраница {page}\n"));
        output.push_str(chats::limit(
            &text,
            EXTRACT_LIMIT.saturating_sub(output.len()),
        ));
        if output.len() >= EXTRACT_LIMIT {
            output.push_str("\n[Документ обрезан]");
            break;
        }
    }
    if !extracted {
        return Err(malformed());
    }
    Ok(output)
}

fn docx(bytes: &[u8]) -> ApiResult<String> {
    const XML_LIMIT: u64 = 8 << 20;
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| malformed())?;
    let document = zip.by_name("word/document.xml").map_err(|_| malformed())?;
    if document.size() > XML_LIMIT {
        return Err(malformed());
    }
    let mut xml = String::new();
    document
        .take(XML_LIMIT + 1)
        .read_to_string(&mut xml)
        .map_err(|_| malformed())?;
    if xml.len() as u64 > XML_LIMIT {
        return Err(malformed());
    }
    let mut reader = Reader::from_str(&xml);
    let mut output = String::new();
    let mut in_text = false;
    loop {
        match reader.read_event().map_err(|_| malformed())? {
            Event::Start(tag) if tag.name().as_ref() == "w:t" => in_text = true,
            Event::End(tag) if tag.name().as_ref() == "w:t" => in_text = false,
            Event::End(tag) if tag.name().as_ref() == "w:p" => output.push('\n'),
            Event::Empty(tag) if tag.name().as_ref() == "w:tab" => output.push('\t'),
            Event::Empty(tag) if tag.name().as_ref() == "w:br" => output.push('\n'),
            Event::Text(text) if in_text => output.push_str(&text),
            Event::GeneralRef(refer) if in_text => {
                let name = refer.as_ref();
                let escaped = format!("&{name};");
                output.push_str(&quick_xml::escape::unescape(&escaped).map_err(|_| malformed())?);
            }
            Event::DocType(_) => return Err(malformed()),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(output.trim().to_owned())
}
