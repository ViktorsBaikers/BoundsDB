//! The resolved package graph, as `cargo metadata` reports it: every feature,
//! every target platform, and normal, build and development dependencies.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub enum Json {
    Null,
    Bool,
    Number,
    Text(String),
    List(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    pub fn parse(text: &str) -> Result<Json, String> {
        let mut rest = text.trim_start();
        let value = value(&mut rest, 0)?;
        match rest.trim_start() {
            "" => Ok(value),
            _ => Err("text after the JSON value".into()),
        }
    }

    /// A missing field is an error, so that a changed format cannot hide a check.
    pub fn field(&self, key: &str) -> Result<&Json, String> {
        match self {
            Json::Object(map) => map.get(key),
            _ => None,
        }
        .ok_or_else(|| format!("no JSON field `{key}`"))
    }

    pub fn text(&self) -> Result<&str, String> {
        match self {
            Json::Text(text) => Ok(text),
            _ => Err("a JSON string was expected".into()),
        }
    }

    pub fn list(&self) -> Result<&[Json], String> {
        match self {
            Json::List(list) => Ok(list),
            _ => Err("a JSON array was expected".into()),
        }
    }
}

fn eat(rest: &mut &str, token: &str) -> bool {
    match rest.trim_start().strip_prefix(token) {
        Some(after) => {
            *rest = after.trim_start();
            true
        }
        None => false,
    }
}

fn value(rest: &mut &str, depth: u8) -> Result<Json, String> {
    if depth > 64 {
        return Err("JSON is nested too deeply".into());
    }
    if eat(rest, "null") {
        Ok(Json::Null)
    } else if eat(rest, "true") || eat(rest, "false") {
        Ok(Json::Bool)
    } else if rest.starts_with('"') {
        string(rest).map(Json::Text)
    } else if eat(rest, "[") {
        let mut list = Vec::new();
        while !eat(rest, "]") {
            list.push(value(rest, depth + 1)?);
            if !eat(rest, ",") && !rest.starts_with(']') {
                return Err("a JSON array is not closed".into());
            }
        }
        Ok(Json::List(list))
    } else if eat(rest, "{") {
        let mut map = BTreeMap::new();
        while !eat(rest, "}") {
            let key = string(rest)?;
            if !eat(rest, ":") {
                return Err("a JSON object has no `:`".into());
            }
            map.insert(key, value(rest, depth + 1)?);
            if !eat(rest, ",") && !rest.starts_with('}') {
                return Err("a JSON object is not closed".into());
            }
        }
        Ok(Json::Object(map))
    } else {
        let end = rest
            .find(|c: char| !matches!(c, '0'..='9' | '-' | '+' | '.' | 'e' | 'E'))
            .unwrap_or(rest.len());
        if end == 0 {
            return Err("not a JSON value".into());
        }
        *rest = rest[end..].trim_start();
        Ok(Json::Number)
    }
}

fn string(rest: &mut &str) -> Result<String, String> {
    let body = rest.strip_prefix('"').ok_or("a JSON string was expected")?;
    let mut units: Vec<u16> = Vec::new();
    let mut out = String::new();
    let mut chars = body.char_indices();
    while let Some((at, c)) = chars.next() {
        let escaped = if c == '\\' {
            let (_, escape) = chars.next().ok_or("a JSON escape is cut off")?;
            if escape == 'u' {
                let hex: String = chars.by_ref().take(4).map(|(_, c)| c).collect();
                units.push(u16::from_str_radix(&hex, 16).map_err(|_| "a bad JSON escape")?);
                continue;
            }
            Some(match escape {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                'b' => '\u{8}',
                'f' => '\u{c}',
                other => other,
            })
        } else {
            None
        };
        out.extend(char::decode_utf16(units.drain(..)).map(|c| c.unwrap_or('\u{fffd}')));
        match escaped {
            Some(c) => out.push(c),
            None if c == '"' => {
                *rest = body[at + 1..].trim_start();
                return Ok(out);
            }
            None => out.push(c),
        }
    }
    Err("a JSON string is not closed".into())
}

pub struct Package {
    pub name: String,
    pub version: String,
    /// The directory below the workspace root, or the registry or git source.
    pub location: String,
    pub dir: PathBuf,
    pub local: bool,
    pub build_scripts: Vec<PathBuf>,
    /// The source roots of every target but tests, benches and examples.
    pub sources: Vec<PathBuf>,
    /// Each dependency, and whether only development builds use it.
    deps: Vec<(String, bool)>,
}

pub struct Graph {
    pub root: PathBuf,
    pub packages: BTreeMap<String, Package>,
    pub members: Vec<String>,
}

impl Graph {
    pub fn load(manifest: &Path) -> Result<Graph, String> {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let out = Command::new(cargo)
            .args(["metadata", "--locked", "--offline", "--all-features"])
            .args(["--format-version", "1", "--manifest-path"])
            .arg(manifest)
            .output()
            .map_err(|e| format!("cargo metadata did not start: {e}"))?;
        if !out.status.success() {
            let error = String::from_utf8_lossy(&out.stderr);
            return Err(format!("cargo metadata failed: {}", error.trim()));
        }
        let json = String::from_utf8(out.stdout).map_err(|_| "cargo metadata is not UTF-8")?;
        Graph::read(&Json::parse(&json)?)
    }

    fn read(json: &Json) -> Result<Graph, String> {
        // Resolved, so that a file has one name however it was reached.
        let resolved = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
        let root = resolved(json.field("workspace_root")?.text()?.into());
        let mut packages = BTreeMap::new();
        for package in json.field("packages")?.list()? {
            let manifest = Path::new(package.field("manifest_path")?.text()?);
            let dir = resolved(
                manifest
                    .parent()
                    .ok_or("a manifest has no directory")?
                    .into(),
            );
            let (local, location) = match package.field("source")? {
                Json::Null => (true, relative(&root, &dir)),
                source => (false, source.text()?.to_owned()),
            };
            let (mut build_scripts, mut sources) = (Vec::new(), Vec::new());
            for target in package.field("targets")?.list()? {
                let kinds = target.field("kind")?.list()?;
                let kinds: Vec<&str> = kinds.iter().map(Json::text).collect::<Result<_, _>>()?;
                let source = resolved(target.field("src_path")?.text()?.into());
                if kinds.contains(&"custom-build") {
                    build_scripts.push(source.clone());
                }
                if !kinds
                    .iter()
                    .any(|k| matches!(*k, "test" | "bench" | "example"))
                {
                    sources.push(source);
                }
            }
            packages.insert(
                package.field("id")?.text()?.to_owned(),
                Package {
                    name: package.field("name")?.text()?.to_owned(),
                    version: package.field("version")?.text()?.to_owned(),
                    location,
                    dir,
                    local,
                    build_scripts,
                    sources,
                    deps: Vec::new(),
                },
            );
        }
        for node in json.field("resolve")?.field("nodes")?.list()? {
            let mut deps = Vec::new();
            for dep in node.field("deps")?.list()? {
                let mut dev = true;
                for kind in dep.field("dep_kinds")?.list()? {
                    dev &= matches!(kind.field("kind")?, Json::Text(k) if k == "dev");
                }
                deps.push((dep.field("pkg")?.text()?.to_owned(), dev));
            }
            let id = node.field("id")?.text()?;
            packages.get_mut(id).ok_or("an unknown package")?.deps = deps;
        }
        let members = json.field("workspace_members")?.list()?;
        let members = members
            .iter()
            .map(|id| id.text().map(str::to_owned))
            .collect::<Result<_, _>>()?;
        Ok(Graph {
            root,
            packages,
            members,
        })
    }

    pub fn relative(&self, path: &Path) -> String {
        relative(&self.root, path)
    }

    /// Every package that `start` reaches, itself included, with the shortest
    /// chain of package names that leads to it.
    pub fn closure(&self, start: &str, with_dev: bool) -> Vec<(&str, String)> {
        let Some((start, package)) = self.packages.get_key_value(start) else {
            return Vec::new();
        };
        let mut seen = BTreeSet::from([start.as_str()]);
        let mut queue = VecDeque::from([(start.as_str(), package.name.clone())]);
        let mut found = Vec::new();
        while let Some((id, chain)) = queue.pop_front() {
            for (dep, dev) in &self.packages[id].deps {
                let Some((dep, package)) = self.packages.get_key_value(dep) else {
                    continue;
                };
                if (with_dev || !dev) && seen.insert(dep) {
                    queue.push_back((dep, format!("{chain} > {}", package.name)));
                }
            }
            found.push((id, chain));
        }
        found
    }
}

fn relative(root: &Path, path: &Path) -> String {
    let path = path.strip_prefix(root).unwrap_or(path);
    match path.to_string_lossy() {
        text if text.is_empty() => ".".into(),
        text => text.into_owned(),
    }
}
