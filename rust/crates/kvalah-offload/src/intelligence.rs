use crate::analysis_cache::{self, CacheKey};
use crate::dependency_graph::DependencyGraph;
use crate::operations::CODE_GLOB;
use crate::scope::{Budget, Text};
use crate::syntax::{AST_FILE_BYTES, Analyzer, JS_GLOB, Outline};
use crate::{Control, Error, Request, Result, Workspace};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;

pub const MAX_INDEXED_FILES: usize = 5_000;
const MAX_CONFIG_FILES: usize = 64;
const CONFIG_BYTES: u64 = 128_000;
pub(crate) const MAX_RESULT_BYTES: usize = 2_000_000;

#[derive(Default)]
pub(crate) struct Coverage {
    pub(crate) files: usize,
    pub(crate) parsed_files: usize,
    pub(crate) approximate_files: usize,
    pub(crate) skipped_files: usize,
    pub(crate) parse_problems: usize,
    pub(crate) withheld: usize,
    pub(crate) bytes: u64,
    pub(crate) alias_configs: usize,
    pub(crate) config_problems: usize,
    pub(crate) truncated: bool,
}

impl Coverage {
    fn add(&mut self, outline: &Outline, bytes: u64) {
        self.files += 1;
        self.parsed_files += usize::from(outline.complete);
        self.approximate_files += usize::from(outline.precision == "approximate");
        self.parse_problems += usize::from(outline.parse_errors != 0 || outline.approximate);
        self.withheld += outline.withheld;
        self.bytes += bytes;
        self.truncated |= outline.truncated;
    }

    pub(crate) fn precision(&self) -> &'static str {
        if self.approximate_files > 0 {
            "approximate"
        } else {
            "syntactic"
        }
    }
}

impl Workspace {
    pub(crate) fn outline(
        &self,
        request: &Request,
        control: &Control,
    ) -> Result<Map<String, Value>> {
        let path = request.path.as_deref().ok_or(Error::InvalidArguments)?;
        let path = self.scope.normalize(path, &self.filter)?;
        let item = self.scope.read_text(
            &path,
            AST_FILE_BYTES,
            &self.filter,
            control,
            &mut Budget::default(),
        )?;
        let key = self
            .analysis_cache
            .as_ref()
            .map(|_| analysis_cache::file_key(b"outline", &path, &item));
        let outline = self.analyzed(&mut Analyzer::default(), &path, &item, key, control)?;
        let mut value = object(outline.as_ref())?;
        value.insert("path".into(), path.into());
        value.insert(
            "lines".into(),
            (item.text.bytes().filter(|&ch| ch == b'\n').count() + 1).into(),
        );
        value.insert("bytes".into(), item.bytes.into());
        Ok(value)
    }

    pub(crate) fn symbols(
        &self,
        request: &Request,
        control: &Control,
    ) -> Result<Map<String, Value>> {
        let glob = nonempty_glob(request, CODE_GLOB);
        let query = request
            .name
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(str::to_lowercase);
        let suffix = query.as_ref().map(|query| format!(".{query}"));
        let fuzzy = request.fuzzy.unwrap_or(false);
        let limit = request.max_results.unwrap_or(500);
        let mut total = 0;
        let mut payload_bytes = 0;
        let mut results = Vec::new();
        let mut capped = false;

        let coverage = self.scan_outlines(glob, false, control, None, |path, outline| {
            for symbol in &outline.symbols {
                let matched = query.as_ref().is_none_or(|query| {
                    let name = symbol.name.to_lowercase();
                    name == *query
                        || suffix.as_ref().is_some_and(|value| name.ends_with(value))
                        || (fuzzy && name.contains(query))
                });
                if !matched {
                    continue;
                }
                total += 1;
                let bytes = 2 * (path.len() + symbol.size_hint());
                if !capped && results.len() < limit && payload_bytes + bytes <= MAX_RESULT_BYTES {
                    let mut row = object(symbol)?;
                    row.insert("path".into(), Value::from(path));
                    row.insert("precision".into(), outline.precision.into());
                    results.push(row);
                    payload_bytes += bytes;
                } else {
                    capped = true;
                }
            }
            Ok(())
        })?;
        let truncated = capped || coverage.truncated;
        let complete = !truncated
            && coverage.skipped_files == 0
            && coverage.parse_problems == 0
            && coverage.approximate_files == 0
            && coverage.withheld == 0;
        object(json!({
            "symbols":results,"total":total,
            "filesIndexed":coverage.files,"filesParsed":coverage.parsed_files,
            "approximateFiles":coverage.approximate_files,"skippedFiles":coverage.skipped_files,
            "parseProblems":coverage.parse_problems,"withheld":coverage.withheld,
            "scannedBytes":coverage.bytes,"truncated":truncated,"complete":complete,
            "precision":coverage.precision(),
            "note":"Declarations from the syntax tree (JS/TS) or line patterns (other languages, approximate); not type-resolved."
        }))
    }

    pub(crate) fn deps(&self, request: &Request, control: &Control) -> Result<Map<String, Value>> {
        let path = request
            .path
            .as_deref()
            .map(|path| self.scope.normalize(path, &self.filter))
            .transpose()?;
        let mut graph = DependencyGraph::default();
        let glob = nonempty_glob(request, JS_GLOB);
        let full = request.full.unwrap_or(false);
        let mut snapshot = self.analysis_cache.as_ref().map(|_| {
            let mut hash = analysis_cache::digest(b"graph");
            analysis_cache::field(&mut hash, glob.as_bytes());
            analysis_cache::field(&mut hash, path.as_deref().unwrap_or("").as_bytes());
            hash.update([u8::from(full)]);
            hash
        });
        let coverage =
            self.scan_outlines(glob, true, control, snapshot.as_mut(), |path, outline| {
                graph.add(path, outline);
                Ok(())
            })?;
        control.check()?;
        if let (Some(cache), Some(hash)) = (&self.analysis_cache, snapshot)
            && !coverage.truncated
        {
            let key = hash.finalize().into();
            let (cached, generation) = cache.graph(&key);
            if let Some(result) = cached {
                return Ok(result);
            }
            let graph = graph.report(path.as_deref(), full, coverage, control)?;
            control.check()?;
            cache.remember_graph(key, &graph, generation);
            return Ok(graph);
        }
        graph.report(path.as_deref(), full, coverage, control)
    }

    fn analyzed(
        &self,
        analyzer: &mut Analyzer,
        path: &str,
        item: &Text,
        key: Option<CacheKey>,
        control: &Control,
    ) -> Result<Arc<Outline>> {
        control.check()?;
        if let (Some(cache), Some(key)) = (&self.analysis_cache, key) {
            let (cached, generation) = cache.outline(&key);
            if let Some(outline) = cached {
                return Ok(outline);
            }
            let outline = Arc::new(analyzer.analyze(&item.text, path, &self.filter, control)?);
            control.check()?;
            cache.remember_outline(key, outline.clone(), generation);
            return Ok(outline);
        }
        analyzer
            .analyze(&item.text, path, &self.filter, control)
            .map(Arc::new)
    }

    fn scan_outlines(
        &self,
        glob: &str,
        configs: bool,
        control: &Control,
        mut snapshot: Option<&mut Sha256>,
        mut visit: impl FnMut(&str, &Outline) -> Result<()>,
    ) -> Result<Coverage> {
        let walk = self.selected_with(Some(glob), control, |name| {
            configs && is_analysis_config(name)
        })?;
        let mut coverage = Coverage {
            truncated: walk.truncated,
            ..Coverage::default()
        };
        let mut budget = Budget::default();
        let mut analyzer = Analyzer::default();
        let mut code_files = 0;
        let mut config_files = 0;
        for path in &walk.paths {
            control.check()?;
            let base = path.rsplit('/').next().unwrap_or(path);
            if configs && is_analysis_config(base) {
                config_files += 1;
                if config_files > MAX_CONFIG_FILES {
                    coverage.truncated = true;
                    coverage.config_problems += 1;
                    continue;
                }
                match self
                    .scope
                    .read_text(path, CONFIG_BYTES, &self.filter, control, &mut budget)
                {
                    Ok(config) => {
                        if let Some(hash) = snapshot.as_deref_mut() {
                            analysis_cache::field(
                                hash,
                                &analysis_cache::file_key(b"config", path, &config),
                            );
                        }
                        let (may_alias, unknown) = config_resolution(&config.text);
                        coverage.alias_configs += usize::from(may_alias);
                        coverage.config_problems += usize::from(unknown);
                    }
                    Err(e @ (Error::Cancelled | Error::Deadline)) => return Err(e),
                    Err(e) => {
                        if let Some(hash) = snapshot.as_deref_mut() {
                            failed_read(hash, b"config", path, e);
                        }
                        coverage.config_problems += 1;
                        if e == Error::Budget {
                            coverage.truncated = true;
                            break;
                        }
                    }
                }
                continue;
            }
            code_files += 1;
            if code_files > MAX_INDEXED_FILES {
                coverage.truncated = true;
                continue;
            }
            let item =
                match self
                    .scope
                    .read_text(path, AST_FILE_BYTES, &self.filter, control, &mut budget)
                {
                    Ok(item) => item,
                    Err(e @ (Error::Cancelled | Error::Deadline)) => return Err(e),
                    Err(Error::Budget) => {
                        coverage.truncated = true;
                        break;
                    }
                    Err(e) => {
                        if let Some(hash) = snapshot.as_deref_mut() {
                            failed_read(hash, b"outline", path, e);
                        }
                        coverage.skipped_files += 1;
                        continue;
                    }
                };
            let key = self
                .analysis_cache
                .as_ref()
                .map(|_| analysis_cache::file_key(b"outline", path, &item));
            if let (Some(hash), Some(key)) = (snapshot.as_deref_mut(), &key) {
                analysis_cache::field(hash, key);
            }
            let outline = self.analyzed(&mut analyzer, path, &item, key, control)?;
            coverage.add(&outline, item.bytes);
            visit(path, &outline)?;
        }
        Ok(coverage)
    }
}

fn failed_read(hash: &mut Sha256, kind: &[u8], path: &str, reason: Error) {
    analysis_cache::field(hash, b"skipped");
    analysis_cache::field(hash, kind);
    analysis_cache::field(hash, path.as_bytes());
    analysis_cache::field(hash, reason.code().as_bytes());
}

fn nonempty_glob<'a>(request: &'a Request, default: &'a str) -> &'a str {
    request
        .glob
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
}

fn config_resolution(text: &str) -> (bool, bool) {
    const OPTIONS: [&str; 3] = ["paths", "baseUrl", "rootDirs"];
    if let Ok(config) = serde_json::from_str::<Value>(text)
        && let Some(config) = config.as_object()
    {
        let options = config.get("compilerOptions");
        let has_resolution = config.contains_key("extends")
            || config.contains_key("references")
            || options.is_some_and(|options| OPTIONS.iter().any(|key| options.get(key).is_some()));
        return (
            has_resolution,
            options.is_some_and(|options| !options.is_object()),
        );
    }

    // A configuration that cannot be inspected as JSON may be JSONC. Keep
    // visible hints, but never certify graph completeness for unknown settings.
    let has_resolution = [
        r#""paths""#,
        r#""baseUrl""#,
        r#""extends""#,
        r#""rootDirs""#,
        r#""references""#,
    ]
    .iter()
    .any(|key| text.contains(key));
    (has_resolution, true)
}

fn is_analysis_config(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let stem = Path::new(&name)
        .file_stem()
        .and_then(std::ffi::OsStr::to_str);
    name.ends_with(".json")
        && stem.is_some_and(|stem| {
            stem == "tsconfig"
                || stem == "jsconfig"
                || stem.starts_with("tsconfig.")
                || stem.starts_with("jsconfig.")
        })
}

pub(crate) fn object(data: impl serde::Serialize) -> Result<Map<String, Value>> {
    let value = serde_json::to_value(data).map_err(|_| Error::ReadFailed)?;
    match value {
        Value::Object(value) => Ok(value),
        _ => Err(Error::ReadFailed),
    }
}
