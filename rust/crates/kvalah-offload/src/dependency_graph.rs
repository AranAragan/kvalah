use crate::intelligence::{Coverage, MAX_RESULT_BYTES, object};
use crate::syntax::Outline;
use crate::{Control, Error, Result};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const MAX_GRAPH_IMPORTS: usize = 50_000;
const UNRESOLVED_SAMPLES: usize = 100;
const ORPHAN_SAMPLES: usize = 200;
const EXTENSIONS: &[&str] = &[
    "",
    ".js",
    ".mjs",
    ".cjs",
    ".jsx",
    ".ts",
    ".tsx",
    ".mts",
    ".cts",
    "/index.js",
    "/index.ts",
    "/index.mjs",
    "/index.tsx",
    "/index.jsx",
];

struct Specifier {
    source: String,
    line: usize,
}

struct Source {
    path: String,
    imports: Vec<Specifier>,
}

#[derive(Default)]
pub(crate) struct DependencyGraph {
    sources: Vec<Source>,
    imports: usize,
    dynamic: usize,
    capped: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Incomplete {
    dynamic_imports: usize,
    alias_imports: usize,
    unresolved: usize,
    parse_problems: usize,
    skipped_files: usize,
    approximate_files: usize,
    withheld: usize,
    alias_configs: usize,
    config_problems: usize,
    truncated: bool,
}

impl Incomplete {
    fn complete(&self) -> bool {
        self.dynamic_imports == 0
            && self.alias_imports == 0
            && self.unresolved == 0
            && self.parse_problems == 0
            && self.skipped_files == 0
            && self.approximate_files == 0
            && self.withheld == 0
            && self.alias_configs == 0
            && self.config_problems == 0
            && !self.truncated
    }
}

impl DependencyGraph {
    pub(crate) fn add(&mut self, path: &str, outline: &Outline) {
        self.dynamic += outline.dynamic_non_literal
            + outline
                .imports
                .iter()
                .filter(|item| item.kind == "dynamic")
                .count();
        let remaining = MAX_GRAPH_IMPORTS - self.imports;
        self.capped |= outline.imports.len() > remaining;
        let imports: Vec<_> = outline
            .imports
            .iter()
            .take(remaining)
            .map(|import| Specifier {
                source: import.source.clone(),
                line: import.line,
            })
            .collect();
        self.imports += imports.len();
        self.sources.push(Source {
            path: path.into(),
            imports,
        });
    }

    pub(crate) fn report(
        self,
        path: Option<&str>,
        full: bool,
        coverage: Coverage,
        control: &Control,
    ) -> Result<Map<String, Value>> {
        let index: HashMap<_, _> = self
            .sources
            .iter()
            .enumerate()
            .map(|(i, item)| (item.path.as_str(), i))
            .collect();
        let mut incomplete = Incomplete {
            dynamic_imports: self.dynamic,
            alias_imports: 0,
            unresolved: 0,
            parse_problems: coverage.parse_problems,
            skipped_files: coverage.skipped_files,
            approximate_files: coverage.approximate_files,
            withheld: coverage.withheld,
            alias_configs: coverage.alias_configs,
            config_problems: coverage.config_problems,
            truncated: coverage.truncated || self.capped,
        };
        let mut edges = vec![Vec::new(); self.sources.len()];
        let mut reverse = vec![Vec::new(); self.sources.len()];
        let mut externals = BTreeMap::<&str, usize>::new();
        let mut unresolved = Vec::<Value>::new();
        let mut output = OutputBudget::default();

        for (i, file) in self.sources.iter().enumerate() {
            control.check()?;
            for import in &file.imports {
                control.check()?;
                let source = import.source.as_str();
                if is_alias(source) {
                    incomplete.alias_imports += 1;
                } else if is_relative(source) {
                    if let Some(target) = resolve(&index, &file.path, source) {
                        edges[i].push(target);
                    } else {
                        incomplete.unresolved += 1;
                        if unresolved.len() < UNRESOLVED_SAMPLES
                            && output.take(weight(&file.path) + weight(source) + 64)
                        {
                            unresolved
                                .push(json!({"from":file.path,"source":source,"line":import.line}));
                        }
                    }
                } else {
                    let package = package_name(source);
                    if !package.starts_with("node:") {
                        *externals.entry(package).or_default() += 1;
                    }
                }
            }
            edges[i].sort_unstable();
            edges[i].dedup();
            for &target in &edges[i] {
                reverse[target].push(i);
            }
        }

        let cycles = components(&edges, control)?;
        let names = |items: &[usize], output: &mut OutputBudget| {
            items
                .iter()
                .map(|&idx| self.sources[idx].path.as_str())
                .take_while(|name| output.take(weight(name)))
                .collect::<Vec<_>>()
        };
        let mut value = if let Some(path) = path {
            let i = *index.get(path).ok_or(Error::NotFound)?;
            let transitive = importers(&reverse, i, control)?;
            let mut unique = HashSet::new();
            let external: Vec<_> = self.sources[i]
                .imports
                .iter()
                .map(|specifier| specifier.source.as_str())
                .filter(|source| {
                    !is_relative(source) && !is_alias(source) && unique.insert(*source)
                })
                .take_while(|source| output.take(weight(source)))
                .collect();
            let cycle = cycles
                .iter()
                .find(|members| members.contains(&i))
                .map(|members| names(members, &mut output));
            json!({
                "path":path,"imports":names(&edges[i], &mut output),"importedBy":names(&reverse[i], &mut output),
                "transitiveImporters":names(&transitive, &mut output),"externals":external,"inCycle":cycle
            })
        } else {
            let mut displayed_cycles = Vec::new();
            for cycle in &cycles {
                let bytes = cycle
                    .iter()
                    .map(|&i| weight(&self.sources[i].path))
                    .sum::<usize>()
                    + 8;
                if !output.take(bytes) {
                    break;
                }
                displayed_cycles.push(
                    cycle
                        .iter()
                        .map(|&i| self.sources[i].path.as_str())
                        .collect::<Vec<_>>(),
                );
            }
            let orphans: Vec<_> = reverse
                .iter()
                .enumerate()
                .filter(|(_, list)| list.is_empty())
                .map(|(i, _)| self.sources[i].path.as_str())
                .take(ORPHAN_SAMPLES)
                .take_while(|name| output.take(weight(name)))
                .collect();
            let external_output: BTreeMap<_, _> = externals
                .into_iter()
                .take_while(|(name, _)| output.take(weight(name) + 32))
                .collect();
            let mut value = json!({
                "files":self.sources.len(),"edges":edges.iter().map(Vec::len).sum::<usize>(),
                "cycles":displayed_cycles,"externals":external_output,"unresolved":unresolved,
                "entryPointsOrOrphans":orphans
            });
            if full {
                let mut full_graph = Map::new();
                for (i, file) in self.sources.iter().enumerate() {
                    control.check()?;
                    let bytes = weight(&file.path)
                        + edges[i]
                            .iter()
                            .map(|&target| weight(&self.sources[target].path))
                            .sum::<usize>();
                    if !output.take(bytes) {
                        break;
                    }
                    full_graph.insert(
                        file.path.clone(),
                        json!(
                            edges[i]
                                .iter()
                                .map(|&target| &self.sources[target].path)
                                .collect::<Vec<_>>()
                        ),
                    );
                }
                value["graph"] = Value::from(full_graph);
            }
            value
        };
        incomplete.truncated |= output.truncated;
        value["truncated"] = incomplete.truncated.into();
        value["complete"] = incomplete.complete().into();
        value["incomplete"] = json!(incomplete);
        value["precision"] = coverage.precision().into();
        value["filesIndexed"] = coverage.files.into();
        value["filesParsed"] = coverage.parsed_files.into();
        value["scannedBytes"] = coverage.bytes.into();
        value["importSpecifiers"] = self.imports.into();
        control.check()?;
        object(value)
    }
}

fn package_name(source: &str) -> &str {
    let separators = if source.starts_with('@') { 1 } else { 0 };
    source
        .match_indices('/')
        .nth(separators)
        .map_or(source, |(end, _)| &source[..end])
}

fn is_relative(source: &str) -> bool {
    source.starts_with('.') || is_absolute(source)
}

fn is_absolute(source: &str) -> bool {
    source.starts_with(['/', '\\'])
        || source.starts_with("file:")
        || matches!(source.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic())
}

fn is_alias(source: &str) -> bool {
    source.starts_with("@/") || source.starts_with("~/") || source.starts_with('#')
}

fn resolve(index: &HashMap<&str, usize>, file: &str, source: &str) -> Option<usize> {
    if is_absolute(source)
        || source.contains(['\\', '?', '#'])
        || source.chars().any(char::is_control)
    {
        return None;
    }
    let mut parts: Vec<&str> = file
        .rsplit_once('/')
        .map_or_else(Vec::new, |(parent, _)| parent.split('/').collect());
    for part in source.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    let base = parts.join("/");
    for suffix in EXTENSIONS {
        let suffix = if base.is_empty() {
            suffix.trim_start_matches('/')
        } else {
            suffix
        };
        if let Some(&i) = index.get(format!("{base}{suffix}").as_str()) {
            return Some(i);
        }
    }
    let base = [".js", ".mjs", ".cjs", ".jsx"]
        .iter()
        .find_map(|suffix| base.strip_suffix(suffix))
        .unwrap_or(&base);
    [".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .find_map(|suffix| index.get(format!("{base}{suffix}").as_str()).copied())
}

fn importers(reverse: &[Vec<usize>], start: usize, control: &Control) -> Result<Vec<usize>> {
    let mut pending = Vec::from_iter(reverse[start].iter().copied());
    let mut visited = vec![false; reverse.len()];
    while let Some(next) = pending.pop() {
        control.check()?;
        if !std::mem::replace(&mut visited[next], true) {
            pending.extend(reverse[next].iter().copied());
        }
    }
    Ok(visited
        .into_iter()
        .enumerate()
        .filter_map(|(i, seen)| seen.then_some(i))
        .collect())
}

// Iterative Tarjan traversal preserves file and edge order without using
// the host stack for each link in a long import chain.
fn components(edges: &[Vec<usize>], control: &Control) -> Result<Vec<Vec<usize>>> {
    let mut time = 0;
    let mut index = vec![0; edges.len()];
    let mut low = vec![0; edges.len()];
    let mut on_stack = vec![false; edges.len()];
    let mut open = Vec::new();
    let mut call = Vec::new();
    let mut cycles = Vec::new();

    for root in 0..edges.len() {
        if index[root] != 0 {
            continue;
        }
        call.push((root, 0));
        while let Some((node, next)) = call.last_mut() {
            control.check()?;
            let u = *node;
            if index[u] == 0 {
                time += 1;
                index[u] = time;
                low[u] = time;
                on_stack[u] = true;
                open.push(u);
            }
            if let Some(&v) = edges[u].get(*next) {
                *next += 1;
                if index[v] == 0 {
                    call.push((v, 0));
                } else if on_stack[v] {
                    low[u] = low[u].min(index[v]);
                }
                continue;
            }
            if index[u] == low[u] {
                let mut component = Vec::new();
                while let Some(v) = open.pop() {
                    on_stack[v] = false;
                    component.push(v);
                    if v == u {
                        break;
                    }
                }
                if component.len() > 1 || edges[u].contains(&u) {
                    component.sort_unstable();
                    cycles.push(component);
                }
            }
            call.pop();
            if let Some(&(parent, _)) = call.last() {
                low[parent] = low[parent].min(low[u]);
            }
        }
    }
    Ok(cycles)
}

fn weight(text: &str) -> usize {
    text.len() * 2 + 12
}

#[derive(Default)]
struct OutputBudget {
    bytes: usize,
    truncated: bool,
}
impl OutputBudget {
    fn take(&mut self, bytes: usize) -> bool {
        if self.bytes + bytes > MAX_RESULT_BYTES {
            self.truncated = true;
            false
        } else {
            self.bytes += bytes;
            true
        }
    }
}
