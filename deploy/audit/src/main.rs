//! `boundsdb-audit`: fails, with a path, when the release artifact holds or
//! runs another engine. Every check that could not look at anything fails.

mod elf;
mod graph;
mod source;
mod trace;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

use graph::{Graph, Json};

const USAGE: &str =
    "usage: boundsdb-audit --artifact FILE [--no-trace] [--manifest FILE] [--allowed FILE]";

/// A feature that no release artifact may have.
const FORBIDDEN_FEATURE: &str = "fault-injection";

const LOAD: &str = "CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL);
BEGIN;
INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180);
COMMIT;
";
const QUERY: &str = "SELECT class, units FROM usage ORDER BY class;
SELECT SUM(2 * units) AS baseline FROM usage;
";
const CANDIDATE: &str = "CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units";
const ANSWER: &str = r#""baseline":"2000","candidate":"2500","difference":"500""#;
const SCOPE: &str = "scope: the traced run covers the executed paths of the first journey only; \
                     it is no proof over all inputs";

struct Options {
    artifact: PathBuf,
    manifest: PathBuf,
    allowed: PathBuf,
    no_trace: bool,
}

#[derive(Default)]
struct Allowed {
    /// Shipped root, then each `(name, location)` it may contain.
    roots: BTreeMap<String, BTreeSet<(String, String)>>,
    foreign: source::Allowed,
    paths: BTreeSet<PathBuf>,
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let options = match options(&args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("boundsdb-audit: {error}");
            return ExitCode::from(2);
        }
    };
    let mut findings = BTreeSet::new();
    let artifact =
        match fs::canonicalize(&options.artifact).and_then(|path| Ok((fs::read(&path)?, path))) {
            Ok((bytes, path)) => Some((path, bytes)),
            Err(error) => {
                let shown = options.artifact.display();
                findings.insert(format!("artifact not readable: {shown}: {error}"));
                None
            }
        };
    let elf = artifact.as_ref().and_then(|(path, bytes)| {
        elf::inspect(bytes)
            .map_err(|error| findings.insert(format!("linkage: {}: {error}", path.display())))
            .ok()
    });
    if options.no_trace && elf.as_ref().is_some_and(|e| e.machine == elf::HOST) {
        eprintln!(
            "boundsdb-audit: --no-trace is refused for an artifact of this processor type: \
             run the traced journey"
        );
        return ExitCode::from(2);
    }

    print(&format!("manifest {}", options.manifest.display()));
    print(&format!("allowlist {}", options.allowed.display()));
    let allowed = read_allowed(&options.allowed).unwrap_or_else(|error| {
        findings.insert(format!("allowlist: {error}"));
        Allowed::default()
    });
    let graph = Graph::load(&options.manifest)
        .map_err(|error| findings.insert(format!("graph: {error}")))
        .ok();
    let (mut components, mut walked, mut files) = (0, 0, 0);
    if let Some(graph) = &graph {
        let found = dependencies(graph, &allowed, &mut findings);
        components = found.all.len();
        let mut compiled = BTreeSet::new();
        if let Some((path, _)) = &artifact {
            record(graph, &found, path, &mut compiled, &mut findings);
        }
        (walked, files) = source::scan(
            graph,
            &found.shipped,
            &compiled,
            &allowed.foreign,
            &mut findings,
        );
        cargo_configs(graph, &graph.root, &mut findings);
    }
    if components == 0 {
        findings.insert("graph: no component was listed".into());
    }
    if walked == 0 {
        findings.insert("source: no file was scanned".into());
    }
    print(&format!("source files={files}"));
    if let Some(elf) = &elf {
        if let Some(interpreter) = &elf.interpreter {
            findings.insert(format!("linkage: interpreter {interpreter}"));
        }
        for library in &elf.needed {
            findings.insert(format!("linkage: needed library {library}"));
        }
        print(&format!("linkage needed={}", elf.needed.len()));
    }

    let traced = if options.no_trace {
        "skipped".to_owned()
    } else {
        let mut trace = trace::Trace::default();
        let isolated = artifact.as_ref().map_or(0, |(path, _)| {
            journeys(path, &allowed.paths, &mut trace, &mut findings)
        });
        print(&format!("isolated={isolated}"));
        print(SCOPE);
        for program in &trace.programs {
            print(&format!("program {program}"));
        }
        for socket in &trace.sockets {
            print(&format!("socket {socket}"));
        }
        if trace.sockets.is_empty() {
            print("socket none");
        }
        for file in &trace.files {
            print(&format!("file {file}"));
        }
        if trace.calls == 0 {
            findings.insert("traced: no call was traced".into());
        }
        findings.append(&mut trace.findings);
        trace.calls.to_string()
    };
    if options.no_trace {
        print("isolated=skipped");
    }
    print(&format!("components={components} traced={traced}"));
    for finding in &findings {
        print(&format!("FAIL {finding}"));
    }
    if findings.is_empty() {
        print("audit: pass");
        ExitCode::SUCCESS
    } else {
        print(&format!("audit: fail findings={}", findings.len()));
        ExitCode::FAILURE
    }
}

/// One line, whatever a path or a traced string holds.
fn print(line: &str) {
    let mut shown = String::new();
    for c in line.chars() {
        if c.is_control() {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    println!("{shown}");
}

fn options(args: &[OsString]) -> Result<Options, String> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let repository = fs::canonicalize(&repository).unwrap_or(repository);
    let mut artifact = None;
    let mut options = Options {
        artifact: PathBuf::new(),
        manifest: repository.join("Cargo.toml"),
        allowed: repository.join("deploy/audit/allowed.txt"),
        no_trace: false,
    };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let mut value = || args.next().map(PathBuf::from).ok_or(USAGE);
        match flag.to_str() {
            Some("--artifact") => artifact = Some(value()?),
            Some("--manifest") => options.manifest = value()?,
            Some("--allowed") => options.allowed = value()?,
            Some("--no-trace") => options.no_trace = true,
            _ => return Err(USAGE.into()),
        }
    }
    options.artifact = artifact.ok_or(USAGE)?;
    Ok(options)
}

fn read_allowed(path: &Path) -> Result<Allowed, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut allowed = Allowed::default();
    let mut root: Option<String> = None;
    for line in text.lines().map(str::trim) {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            [] => {}
            [first, ..] if first.starts_with('#') => {}
            [section] if section.starts_with('[') && section.ends_with(']') => {
                let name = section[1..section.len() - 1].to_owned();
                allowed.roots.entry(name.clone()).or_default();
                root = Some(name);
            }
            ["foreign", file, name] => {
                allowed.foreign.insert(((*file).into(), (*name).into()));
            }
            ["path", file] => {
                allowed.paths.insert(file.into());
            }
            [name, location] => {
                let section = root
                    .as_ref()
                    .and_then(|root| allowed.roots.get_mut(root))
                    .ok_or_else(|| format!("a package before the first root: {line}"))?;
                section.insert(((*name).into(), (*location).into()));
            }
            _ => return Err(format!("line not understood: {line}")),
        }
    }
    Ok(allowed)
}

struct Components<'a> {
    /// Every package of a shipped root, development dependencies included.
    all: BTreeSet<&'a str>,
    /// The packages whose code can be in the artifact or run to build it.
    shipped: BTreeSet<&'a str>,
    roots: BTreeSet<&'a str>,
}

fn dependencies<'a>(
    graph: &'a Graph,
    allowed: &Allowed,
    findings: &mut BTreeSet<String>,
) -> Components<'a> {
    let mut found = Components {
        all: BTreeSet::new(),
        shipped: BTreeSet::new(),
        roots: BTreeSet::new(),
    };
    for (root, packages) in &allowed.roots {
        let member = graph
            .members
            .iter()
            .find(|id| graph.packages.get(*id).is_some_and(|p| &p.name == root));
        let Some(member) = member else {
            findings.insert(format!("graph: shipped root not in the workspace: {root}"));
            continue;
        };
        found.roots.insert(member);
        let mut unused = packages.clone();
        for (id, chain) in graph.closure(member, true) {
            let package = &graph.packages[id];
            let entry = (package.name.clone(), package.location.clone());
            unused.remove(&entry);
            if !packages.contains(&entry) {
                findings.insert(format!(
                    "dependency not allowed: {chain} ({})",
                    package.location
                ));
            }
            for script in &package.build_scripts {
                findings.insert(format!(
                    "build script not allowed: {chain} ({})",
                    graph.relative(script)
                ));
            }
            found.all.insert(id);
        }
        for (name, location) in unused {
            findings.insert(format!(
                "graph: allowed package not in the graph of {root}: {name} {location}"
            ));
        }
        let shipped = graph.closure(member, false);
        found.shipped.extend(shipped.into_iter().map(|(id, _)| id));
    }
    for id in &found.all {
        let package = &graph.packages[*id];
        print(&format!(
            "component {} {} {}",
            package.name, package.version, package.location
        ));
    }
    found
}

/// What cargo said when `deploy/build.sh` built these exact bytes.
fn record(
    graph: &Graph,
    found: &Components,
    artifact: &Path,
    compiled: &mut BTreeSet<PathBuf>,
    findings: &mut BTreeSet<String>,
) {
    let mut path = artifact.as_os_str().to_owned();
    path.push(".build.json");
    let path = PathBuf::from(path);
    if let Err(error) = read_record(graph, found, artifact, &path, compiled, findings) {
        findings.insert(format!("build record: {}: {error}", path.display()));
    }
}

fn read_record(
    graph: &Graph,
    found: &Components,
    artifact: &Path,
    record: &Path,
    compiled: &mut BTreeSet<PathBuf>,
    findings: &mut BTreeSet<String>,
) -> Result<(), String> {
    let text = fs::read_to_string(record)
        .map_err(|e| format!("{e}; build the artifact with deploy/build.sh"))?;
    let recorded = text.lines().last().and_then(|l| l.strip_prefix("sha256 "));
    if recorded != Some(sha256(artifact)?.as_str()) {
        return Err("it does not describe this artifact".into());
    }
    sources(graph, &text, compiled, findings)?;
    let mut named = false;
    for line in text.lines().filter(|l| l.starts_with('{')) {
        let message = Json::parse(line)?;
        if message.field("reason")?.text()? != "compiler-artifact" {
            continue;
        }
        let id = message.field("package_id")?.text()?;
        if !found.all.contains(id) {
            findings.insert(format!(
                "compiled into the artifact but not a listed component: {id}"
            ));
        }
        for feature in message.field("features")?.list()? {
            if feature.text()? == FORBIDDEN_FEATURE {
                findings.insert(format!(
                    "artifact feature {FORBIDDEN_FEATURE}: {}",
                    graph.packages.get(id).map_or(id, |p| &p.name)
                ));
            }
        }
        if let Json::Text(executable) = message.field("executable")? {
            let same = Path::new(executable).file_name() == artifact.file_name();
            named |= same && found.roots.contains(id);
        }
    }
    match named {
        true => Ok(()),
        false => Err("no shipped root built an executable of this name".into()),
    }
}

/// The digest of a file's content.
fn sha256(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let out = Command::new("sha256sum")
        .stdin(file)
        .output()
        .map_err(|e| format!("sha256sum did not start: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.split_whitespace().next() {
        Some(digest) if out.status.success() => Ok(digest.into()),
        _ => Err(format!("sha256sum failed: {}", path.display())),
    }
}

/// Each recorded source must still be what was compiled, and lie in the
/// repository. Those that do go to the scan.
fn sources(
    graph: &Graph,
    record: &str,
    compiled: &mut BTreeSet<PathBuf>,
    findings: &mut BTreeSet<String>,
) -> Result<(), String> {
    let mut lines = record
        .lines()
        .filter_map(|l| l.strip_prefix("source "))
        .peekable();
    if lines.peek().is_none() {
        return Err("it names no source; build the artifact with deploy/build.sh".into());
    }
    let library = standard_library();
    for line in lines {
        let (digest, name) = line.split_once(' ').ok_or("a source line is cut off")?;
        let path = fs::canonicalize(name).unwrap_or_else(|_| name.into());
        // The toolchain's own sources are not ours to scan. It compiles the program, so a
        // name inside its library counts wherever its links lead; `..` could leave it.
        let standard = library.iter().flatten().any(|library| {
            path.starts_with(library)
                || Path::new(name).strip_prefix(library).is_ok_and(|rest| {
                    rest.components()
                        .all(|part| matches!(part, Component::Normal(_)))
                })
        });
        let shown = graph.relative(&path);
        match sha256(&path) {
            Err(error) => {
                findings.insert(format!("source: missing since the build: {shown}: {error}"));
                continue;
            }
            Ok(now) if now != digest => {
                findings.insert(format!("source: changed since the build: {shown}"));
            }
            Ok(_) => {}
        }
        if standard {
            continue;
        }
        if !path.starts_with(&graph.root) {
            findings.insert(format!(
                "source: compiled from outside the repository: {shown}"
            ));
        }
        compiled.insert(path);
    }
    Ok(())
}

/// The toolchain's library sources, as `rustc` names them and with links resolved.
fn standard_library() -> Option<[PathBuf; 2]> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = Command::new(rustc)
        .args(["--print", "sysroot"])
        .output()
        .ok()?;
    let sysroot = String::from_utf8(out.stdout).ok()?;
    let named = Path::new(sysroot.trim_end()).join("lib/rustlib/src");
    let resolved = fs::canonicalize(&named).ok()?;
    Some([named, resolved])
}

/// A cargo configuration can change what a build compiles and runs.
fn cargo_configs(graph: &Graph, dir: &Path, findings: &mut BTreeSet<String>) {
    let entries = fs::read_dir(dir).and_then(|entries| entries.collect::<Result<Vec<_>, _>>());
    let Ok(entries) = entries else {
        findings.insert(format!(
            "cargo configuration: not readable: {}",
            graph.relative(dir)
        ));
        return;
    };
    for entry in entries {
        let (name, path) = (entry.file_name(), entry.path());
        if name == ".cargo" {
            for config in ["config", "config.toml"].map(|file| path.join(file)) {
                if config.symlink_metadata().is_ok() {
                    findings.insert(format!(
                        "cargo configuration in the repository: {}",
                        graph.relative(&config)
                    ));
                }
            }
        } else if name != "target" && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            cargo_configs(graph, &path, findings);
        }
    }
}

/// A directory of its own, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Scratch> {
        let base = fs::canonicalize(std::env::temp_dir())?;
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let time = time.map_or(0, |t| t.subsec_nanos());
        let path = base.join(format!("boundsdb-audit-{}-{time}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The first journey, once isolated and once traced. Returns how many commands
/// gave their answer while isolated.
fn journeys(
    artifact: &Path,
    paths: &BTreeSet<PathBuf>,
    trace: &mut trace::Trace,
    findings: &mut BTreeSet<String>,
) -> usize {
    let mut answered = 0;
    for traced in [false, true] {
        let kind = if traced { "traced" } else { "isolated" };
        let scratch = Scratch::new().and_then(|scratch| {
            fs::create_dir(scratch.0.join("data"))?;
            Ok(scratch)
        });
        let scratch = match scratch {
            Ok(scratch) => scratch,
            Err(error) => {
                findings.insert(format!("{kind} journey: no scratch directory: {error}"));
                continue;
            }
        };
        let data = scratch.0.join("data");
        let db = if traced {
            data.join("db").display().to_string()
        } else {
            "/data/db".into()
        };
        let script = format!("{LOAD}{QUERY}");
        let compare = [
            "compare",
            &db,
            "--table",
            "usage",
            "--baseline",
            "2 * units",
            "--candidate",
            CANDIDATE,
        ];
        let steps: [(&[&str], &str); 5] = [
            (&["init", &db], r#""schema":"boundsdb.init/1""#),
            (&["sql", &db, "-c", &script], r#""schema":"boundsdb.sql/1""#),
            (&compare, ANSWER),
            (&["sql", &db, "-c", QUERY], r#""schema":"boundsdb.sql/1""#),
            (&compare, ANSWER),
        ];
        for (args, expected) in steps {
            let step = args[0];
            let before = trace.database;
            let output = if traced {
                trace::traced(artifact, &data, &scratch.0, args, paths, trace)
            } else {
                trace::isolated(artifact, &data, &scratch.0, args)
            };
            let failure = match output {
                Err(error) => error,
                Ok(out) if !out.success => {
                    format!("failed: {}", out.stderr.lines().last().unwrap_or_default())
                }
                Ok(out) if !out.stdout.contains(expected) => {
                    format!("did not answer {expected}")
                }
                // Each command opens the database, so a tracer that saw it
                // opens nothing did not look.
                Ok(_) if traced && trace.database == before => {
                    "made no traced call on the database".into()
                }
                Ok(_) => {
                    answered += usize::from(!traced);
                    continue;
                }
            };
            findings.insert(format!("{kind} journey: `{step}` {failure}"));
            break;
        }
    }
    answered
}
