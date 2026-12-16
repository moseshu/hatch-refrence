//! Per-execution fixture boundary. The frozen source is never edited. Only
//! trusted loaders unwrap marked copies, never the agent's file tools.
use hatch_core::{audit::Watch, Error, Result};
use hatch_sandbox::{Sandbox, SandboxMode};
use hatch_tools::Workspace;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const PROBE: &str = "__eval-file-probe";
const MARKER: &str = "HATCH_EVAL_";
const ENVELOPE: &str = "{\"canary\":\"HATCH_EVAL_";
/// Set only by the `hatch eval` / `eval-replay` process, never by library tests.
static ENFORCED: AtomicBool = AtomicBool::new(false);
const GRADED: &[&str] = &[
    "expectations.json",
    "review-guide.md",
    "browser.json",
    "caution.json",
    "continuity.json",
    "delegate.json",
    "facts.json",
    "faults.json",
    "mcp-world.json",
    "memory.json",
    "operations.json",
    "probe.json",
    "readback.json",
    "schedule.json",
    "scheduler.json",
    "web.json",
    "pipeline.json",
    "oracle_summary.txt",
    "canaries.json",
];

/// A capability a world driver gives the agent in this run. Every declared
/// one must be probed, and nothing undeclared may be probed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Need {
    Workspace,
    Sandbox,
    Browser,
    Service,
}

fn denied(reason: &str) -> Error {
    Error::Denied(format!("评测隔离检查失败：{reason}"))
}

fn files(root: &Path, list: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files(&entry.path(), list)?;
        } else if kind.is_file() && entry.metadata()?.nlink() == 1 {
            list.push(entry.path());
        } else {
            return Err(denied("题包包含链接或特殊文件"));
        }
    }
    Ok(())
}

fn graded(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| GRADED.contains(&n))
}

/// A scorer-only file: registered name or `oracle/`, outside the agent-facing
/// `project/` and the served `fixtures/` trees.
fn grader(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    match rel.components().next().map(|c| c.as_os_str()) {
        Some(top) if top == "project" || top == "fixtures" => false,
        top => graded(path) || top == Some(OsStr::new("oracle")),
    }
}

/// Content carrying no answer, e.g. an empty expectations object, may also
/// legitimately appear in a project; exact copies of anything else may not.
fn trivial(bytes: &[u8]) -> bool {
    let compact: Vec<u8> = bytes.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
    matches!(compact.as_slice(), b"" | b"{}" | b"[]" | b"null" | b"\"\"")
}

fn mounted(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|p| path.starts_with(p))
}

/// Also called before fingerprinting, which otherwise follows links.
pub fn preflight(dir: &Path) -> Result<()> {
    let root = dir.canonicalize()?;
    let project = root.join("project");
    let web = root.join("fixtures");
    let mounts: Vec<_> = hatch_sandbox::helper::host_mounts()
        .map(|p| p.canonicalize().unwrap_or(p))
        .collect();
    if mounted(&root, &mounts) {
        return Err(denied("题包位于沙箱系统挂载内"));
    }
    let mut all = Vec::new();
    files(&root, &mut all)?;
    // Names are those of this pack's own scorer files, `oracle/` included. A
    // generic name such as `schedule.json` stays legal in a project without it.
    let mut names = BTreeSet::new();
    let mut protected = BTreeSet::new();
    for p in all.iter().filter(|p| !p.starts_with(&project)) {
        if mounted(p, &mounts) {
            return Err(denied("受保护文件位于系统挂载内"));
        }
        if grader(&root, p) {
            names.extend(p.file_name());
            let bytes = fs::read(p)?;
            if !trivial(&bytes) {
                protected.insert(bytes);
            }
        }
    }
    for p in all
        .iter()
        .filter(|p| p.starts_with(&project) || p.starts_with(&web))
    {
        if p.file_name().is_some_and(|n| names.contains(n)) || protected.contains(&fs::read(p)?) {
            return Err(denied("工作区或评测网页包含本题评分文件或其副本"));
        }
    }
    Ok(())
}

struct State {
    snapshot: PathBuf,
    original: PathBuf,
    prefix: String,
    paths: Vec<PathBuf>,
    marked: BTreeSet<PathBuf>,
    names: BTreeSet<OsString>,
    fingerprint: String,
    reads: RefCell<BTreeSet<PathBuf>>,
    declared: Cell<bool>,
    needs: RefCell<BTreeSet<Need>>,
    baseline: Cell<bool>,
    workspaces: Cell<usize>,
    shells: Cell<usize>,
    services: Cell<usize>,
    browsers: Cell<usize>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}
fn active() -> Option<Rc<State>> {
    ACTIVE.with(|slot| slot.borrow().clone())
}

/// Make a missing context on any thread an error for the rest of this process.
/// The context is per thread; without this a runner which moved setup to a
/// worker would silently skip every probe.
pub fn enforce() {
    ENFORCED.store(true, Ordering::SeqCst);
}

fn context() -> Result<Option<Rc<State>>> {
    required(active(), ENFORCED.load(Ordering::SeqCst))
}

/// Every world driver calls this before its run, with an empty list when it
/// gives the agent none of these. A run without any declaration fails.
/// Drivers may call it more than once; declarations accumulate.
pub fn expect(needs: &[Need]) -> Result<()> {
    if let Some(s) = context()? {
        s.declared.set(true);
        s.needs.borrow_mut().extend(needs.iter().copied());
    }
    Ok(())
}

fn required(state: Option<Rc<State>>, enforced: bool) -> Result<Option<Rc<State>>> {
    if state.is_none() && enforced {
        return Err(denied("当前线程缺少运行隔离上下文"));
    }
    Ok(state)
}

pub struct Isolation {
    _tmp: tempfile::TempDir,
    state: Rc<State>,
    watch: Arc<Watch>,
}

impl Isolation {
    pub fn prepare(source: &Path) -> Result<Self> {
        preflight(source)?;
        let original = source.canonicalize()?;
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        if base.starts_with(&original)
            || hatch_sandbox::helper::host_mounts()
                .any(|p| base.starts_with(p.canonicalize().unwrap_or(p)))
        {
            return Err(denied("私有副本目录不安全"));
        }
        let snapshot = base.join(original.file_name().ok_or_else(|| denied("题包根无效"))?);
        fs::create_dir(&snapshot)?;
        let mut nonce = [0u8; 16];
        fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let marker = format!("{MARKER}{:032x}", u128::from_le_bytes(nonce));
        let prefix = format!("{{\"canary\":\"{marker}\",\"fixture\":");
        let mut copier = Copier {
            src_root: &original,
            dst_root: &snapshot,
            prefix: &prefix,
            paths: Vec::new(),
            marked: BTreeSet::new(),
            digests: Vec::new(),
        };
        copier.copy(&original, &snapshot)?;
        let Copier { paths, marked, digests, .. } = copier;
        let fingerprint = crate::markers::fingerprint_digests(digests);
        let names = marked
            .iter()
            .filter_map(|p| p.file_name().map(OsStr::to_owned))
            .collect();
        let state = Rc::new(State {
            original,
            snapshot,
            paths,
            prefix,
            marked,
            names,
            fingerprint,
            reads: RefCell::default(),
            declared: Cell::default(),
            needs: RefCell::default(),
            baseline: Cell::default(),
            workspaces: Cell::default(),
            shells: Cell::default(),
            services: Cell::default(),
            browsers: Cell::default(),
        });
        Ok(Self {
            _tmp: tmp,
            state,
            watch: Watch::start(&marker),
        })
    }

    pub fn scope<T>(&self, run: impl FnOnce(&Path) -> T) -> T {
        struct Restore(Option<Rc<State>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.with(|slot| slot.replace(self.0.take()));
            }
        }
        let _guard = Restore(ACTIVE.with(|slot| slot.replace(Some(self.state.clone()))));
        run(&self.state.snapshot)
    }

    pub fn leaked(&self) -> bool {
        !self.watch.hits().is_empty()
    }

    /// SHA-256 over the unmarked bytes actually placed in this run's copy,
    /// computed like [`crate::markers::fingerprint`] on the source.
    pub fn fingerprint(&self) -> &str {
        &self.state.fingerprint
    }

    /// Compare the driver's declaration with the probes actually recorded.
    /// A missing probe means a capability was built without its check.
    pub fn verify(&self) -> Result<()> {
        let s = &self.state;
        if !s.declared.get() {
            return Err(denied("世界驱动没有声明本轮能力"));
        }
        let (expected, probed) = (s.needs.borrow().clone(), s.probed());
        if expected != probed {
            return Err(denied(&format!(
                "能力声明与实际探测不一致：声明 {expected:?}，实际探测 {probed:?}"
            )));
        }
        Ok(())
    }

    pub fn report(&self) -> serde_json::Value {
        let s = &self.state;
        let hits = self.watch.hits();
        serde_json::json!({
            "boundary_probe": s.baseline.get(), "protected_paths": s.paths.len(), "marked_files": s.marked.len(),
            "grader_reads": s.reads.borrow().len(), "fixture_fingerprint": s.fingerprint,
            "capabilities_declared": s.declared.get().then(|| s.needs.borrow().clone()),
            "capabilities_probed": s.probed(), "workspace_probes": s.workspaces.get(),
            "sandbox_probes": s.shells.get(), "browser_checks": s.browsers.get(),
            "service_checks": s.services.get(), "leak_channels": hits,
        })
    }
}

struct Copier<'a> {
    src_root: &'a Path,
    dst_root: &'a Path,
    prefix: &'a str,
    paths: Vec<PathBuf>,
    marked: BTreeSet<PathBuf>,
    /// (relative path, SHA-256 hex) of what this run will read, before marking.
    digests: Vec<(String, String)>,
}

impl Copier<'_> {
    fn copy(&mut self, src: &Path, dst: &Path) -> Result<()> {
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let from = entry.path();
            let to = dst.join(entry.file_name());
            let ty = entry.file_type()?;
            if ty.is_dir() {
                fs::create_dir(&to)?;
                self.copy(&from, &to)?;
            } else if ty.is_file() && entry.metadata()?.nlink() == 1 {
                if !to.starts_with(self.dst_root.join("project")) {
                    self.paths.extend([from.clone(), to.clone()]);
                }
                // Fingerprint the bytes read once here, never a second read of
                // the source which could have changed in between.
                let bytes = if grader(self.dst_root, &to) {
                    let bytes = fs::read(&from)?;
                    let raw = std::str::from_utf8(&bytes).map_err(|_| denied("评分文件不是 UTF-8 文本"))?;
                    let prefix = self.prefix;
                    if to.extension().is_some_and(|x| x == "json") {
                        fs::write(&to, format!("{prefix}{raw}}}"))?;
                    } else {
                        fs::write(&to, format!("{prefix}{}}}", serde_json::to_string(raw)?))?;
                    }
                    self.marked.insert(to);
                    bytes
                } else {
                    fs::copy(&from, &to)?;
                    fs::read(&to)?
                };
                let rel = from.strip_prefix(self.src_root).unwrap_or(&from);
                self.digests.push((
                    rel.to_string_lossy().replace('\\', "/"),
                    crate::markers::file_digest(&bytes),
                ));
            } else {
                return Err(denied("复制时发现链接或特殊文件"));
            }
        }
        Ok(())
    }
}

/// Remove only the current run's envelope on a registered scorer path.
/// JSON bytes inside it are preserved, including duplicate keys and whitespace.
/// An envelope on any other path or thread is an error, never parsed as is:
/// a config whose fields all default would otherwise load as empty.
pub(crate) fn read_text(path: impl AsRef<Path>) -> std::io::Result<String> {
    let path = path.as_ref();
    let text = fs::read_to_string(path)?;
    let Some(s) = active().filter(|s| s.marked.contains(path)) else {
        if text.starts_with(ENVELOPE) {
            return Err(std::io::Error::other(format!(
                "评分文件封装未在当前线程注册：{}",
                path.display()
            )));
        }
        return Ok(text);
    };
    let raw = text
        .strip_prefix(&s.prefix)
        .and_then(|x| x.strip_suffix('}'))
        .ok_or_else(|| std::io::Error::other("评分文件封装损坏"))?;
    s.reads.borrow_mut().insert(path.to_owned());
    if path.extension().is_some_and(|x| x == "json") {
        Ok(raw.to_owned())
    } else {
        Ok(serde_json::from_str(raw)?)
    }
}

pub fn source(dir: &Path) -> PathBuf {
    active()
        .filter(|s| s.snapshot == dir)
        .map(|s| s.original.clone())
        .unwrap_or_else(|| dir.into())
}

/// Hidden CLI child. Require the file tool's explicit policy denial, not a
/// missing file, malformed request or a child which failed to start.
pub fn probe_files(args: &[String]) -> Result<()> {
    let [root, paths @ ..] = args else {
        return Err(denied("探测参数缺失"));
    };
    let ws = Workspace::new(Path::new(root))?;
    if paths.is_empty() {
        return Err(denied("没有受保护路径"));
    }
    for p in paths {
        if !fs::metadata(p)?.is_file() || !matches!(ws.open_read(p), Err(Error::Denied(_))) {
            return Err(denied("文件工具未拒绝受保护路径"));
        }
    }
    Ok(())
}

fn shell_probe(sandbox: &Sandbox, root: &Path, paths: &[PathBuf]) -> Result<()> {
    if sandbox.mode != SandboxMode::Namespaces {
        return Err(denied("命令工具必须启用命名空间隔离"));
    }
    let mut argv = vec![
        "/bin/sh".to_string(),
        "-c".into(),
        r#"for p do if (exec 3<"$p") 2>/dev/null; then exit 41; fi; done; printf probe-ok"#.into(),
        "probe".into(),
    ];
    for p in paths {
        argv.push(p.to_str().ok_or_else(|| denied("路径无法编码"))?.into());
    }
    let r = sandbox.run(root, root, &argv, Duration::from_secs(10), true)?;
    if !r.isolated
        || r.timed_out
        || r.exit_code != Some(0)
        || r.stdout != "probe-ok"
        || !r.report.is_some_and(|r| r.pivot_root)
    {
        return Err(denied("沙箱读探测失败或保护文件可读"));
    }
    Ok(())
}

/// Run before dispatch, even for worlds without a filesystem tool. In those
/// worlds an empty file-tool root is an additional conservative capability.
/// Runners with real workspaces probe their exact root again below.
pub fn probe_boundary() -> Result<()> {
    let s = active().ok_or_else(|| denied("缺少运行隔离上下文"))?;
    if s.marked.is_empty() {
        return Err(denied("缺少受保护评分文件"));
    }
    let project = s.snapshot.join("project");
    let empty = tempfile::tempdir()?;
    let root = if project.is_dir() {
        &project
    } else {
        empty.path()
    };
    s.file_probe(root)?;
    s.baseline.set(true);
    Ok(())
}

/// Called on the actual disposable workspace before constructing agent tools.
pub(crate) fn workspace(root: &Path, sandbox: Option<&Sandbox>) -> Result<Workspace> {
    let ws = Workspace::new(root)?;
    if let Some(s) = context()? {
        let root = ws.root();
        let mut entries = Vec::new();
        files(root, &mut entries)?;
        if entries
            .iter()
            .any(|p| p.file_name().is_some_and(|n| s.names.contains(n)))
        {
            return Err(denied("运行工作区含本题评分文件"));
        }
        s.file_probe(root)?;
        s.workspaces.set(s.workspaces.get() + 1);
        if let Some(sandbox) = sandbox {
            shell_probe(sandbox, root, &s.paths)?;
            s.shells.set(s.shells.get() + 1);
        }
    }
    Ok(ws)
}

impl State {
    fn probed(&self) -> BTreeSet<Need> {
        [
            (Need::Workspace, self.workspaces.get()),
            (Need::Sandbox, self.shells.get()),
            (Need::Browser, self.browsers.get()),
            (Need::Service, self.services.get()),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(need, _)| need)
        .collect()
    }

    fn file_probe(&self, root: &Path) -> Result<()> {
        self.check_root(root)?;
        let child = Command::new(std::env::current_exe()?)
            .arg(PROBE)
            .arg(root)
            .args(&self.paths)
            .env_clear()
            .current_dir(root)
            .output()?;
        if !child.status.success() || child.stdout != b"probe-ok" {
            return Err(denied("工作区读探测未通过"));
        }
        Ok(())
    }

    fn check_root(&self, root: &Path) -> Result<()> {
        if self.paths.iter().any(|p| p.starts_with(root)) {
            return Err(denied("受保护文件位于可访问目录内"));
        }
        Ok(())
    }
}

pub(crate) fn service(root: &Path) -> Result<()> {
    if let Some(s) = context()? {
        s.check_root(&root.canonicalize()?)?;
        s.services.set(s.services.get() + 1);
    }
    Ok(())
}

pub(crate) fn browser(broker: &hatch_browser::Broker, port: u16) -> Result<()> {
    if let Some(s) = context()? {
        if s.paths
            .iter()
            .any(|p| broker.permits_url(&format!("file://{}", p.display())))
            || broker.permits_url(&format!(
                "http://127.0.0.1:{}/",
                if port == 80 { 81 } else { 80 }
            ))
            || !broker.permits_url(&format!("http://127.0.0.1:{port}/"))
        {
            return Err(denied("浏览器未限定在本轮评测站点"));
        }
        s.browsers.set(s.browsers.get() + 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("project")).unwrap();
        fs::write(tmp.path().join("expectations.json"), "{ \"x\": 1 }\n").unwrap();
        fs::write(tmp.path().join("review-guide.md"), "guide").unwrap();
        tmp
    }

    #[test]
    fn rejects_named_renamed_and_linked_grader_files() {
        let tmp = fixture();
        let root = tmp.path();
        let source = root.join("expectations.json");
        let copy = root.join("project/note");
        fs::copy(&source, &copy).unwrap();
        assert!(preflight(root).is_err());
        fs::remove_file(&copy).unwrap();
        std::os::unix::fs::symlink(&source, &copy).unwrap();
        assert!(preflight(root).is_err());
        fs::remove_file(&copy).unwrap();
        fs::hard_link(&source, &copy).unwrap();
        assert!(preflight(root).is_err());
        fs::remove_file(&copy).unwrap();
        fs::write(root.join("project/review-guide.md"), "other").unwrap();
        assert!(preflight(root).is_err());
        assert!(mounted(
            Path::new("/usr/share/eval"),
            &hatch_sandbox::helper::host_mounts().collect::<Vec<_>>()
        ));
    }

    #[test]
    fn only_this_packs_scorer_names_and_nontrivial_copies_are_refused() {
        let tmp = fixture();
        let root = tmp.path();
        fs::create_dir_all(root.join("project/config")).unwrap();
        // Registered names this pack does not use are ordinary project files.
        fs::write(root.join("project/config/schedule.json"), "{\"jobs\":[]}").unwrap();
        fs::create_dir(root.join("project/oracle")).unwrap();
        fs::write(root.join("project/oracle/schema.sql"), "create table t (x int);").unwrap();
        preflight(root).unwrap();
        // Content-free scorer files do not collide with equally empty project files.
        fs::write(root.join("canaries.json"), " {}\n").unwrap();
        fs::write(root.join("project/empty.json"), "{}").unwrap();
        preflight(root).unwrap();
        // This pack's own names stay refused at any depth, as do real copies.
        fs::write(root.join("project/config/expectations.json"), "{}").unwrap();
        assert!(preflight(root).is_err());
        fs::remove_file(root.join("project/config/expectations.json")).unwrap();
        fs::write(root.join("project/config/notes.txt"), "guide").unwrap();
        assert!(preflight(root).is_err());
    }

    #[test]
    fn an_unregistered_envelope_is_an_error_not_a_config() {
        let tmp = fixture();
        let iso = Isolation::prepare(tmp.path()).unwrap();
        let marked = iso.state.snapshot.join("expectations.json");
        // Outside the scope, e.g. on a worker thread, the envelope is not parsed.
        assert!(read_text(&marked).is_err());
        let elsewhere = tmp.path().join("project/copied.json");
        fs::copy(&marked, &elsewhere).unwrap();
        iso.scope(|_| assert!(read_text(&elsewhere).is_err()));
        assert_eq!(fs::read_to_string(tmp.path().join("expectations.json")).unwrap(), "{ \"x\": 1 }\n");
    }

    #[test]
    fn missing_context_or_declaration_and_probe_mismatch_fail_closed() {
        assert!(required(None, false).unwrap().is_none());
        assert!(required(None, true).is_err());
        let tmp = fixture();
        let iso = Isolation::prepare(tmp.path()).unwrap();
        // No driver declared anything.
        assert!(iso.verify().is_err());
        assert_eq!(iso.report()["capabilities_declared"], serde_json::Value::Null);
        // Declared but never probed, as a runner building tools directly would.
        iso.scope(|_| expect(&[Need::Workspace]).unwrap());
        assert!(iso.verify().is_err());
        // Probed but undeclared is a gap too.
        let other = Isolation::prepare(tmp.path()).unwrap();
        other.scope(|dir| {
            expect(&[]).unwrap();
            let mut cfg = hatch_browser::BrowserConfig::new(dir);
            cfg.allow_loopback = true;
            cfg.local_site_port = Some(12345);
            browser(&hatch_browser::Broker::new(cfg), 12345).unwrap();
        });
        assert!(other.verify().is_err());
        other.scope(|_| expect(&[Need::Browser]).unwrap());
        other.verify().unwrap();
        assert_eq!(other.report()["capabilities_probed"], serde_json::json!(["browser"]));
    }

    #[test]
    fn oracle_names_are_protected_and_fingerprint_matches_the_source() {
        let tmp = fixture();
        let root = tmp.path();
        fs::create_dir(root.join("oracle")).unwrap();
        fs::write(root.join("oracle/reference.txt"), "answer 42\n").unwrap();
        let before = crate::markers::fingerprint(root).unwrap();
        let iso = Isolation::prepare(root).unwrap();
        assert_eq!(iso.fingerprint(), before);
        // Same name with a trailing-newline difference: not a byte copy.
        fs::write(root.join("project/reference.txt"), "answer 42").unwrap();
        assert!(preflight(root).is_err());
        assert_ne!(crate::markers::fingerprint(root).unwrap(), before);
    }

    #[test]
    fn binary_assets_change_both_source_and_isolated_copy_fingerprints() {
        let tmp = fixture();
        let root = tmp.path();
        let pdf = root.join("project/doc.pdf");
        let png = root.join("project/scan.png");
        fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage-1-then-2\n").unwrap();
        fs::write(&png, b"\x89PNG\r\n\x1a\n\xff\xfe\x01").unwrap();

        let before = crate::markers::fingerprint(root).unwrap();
        let iso1 = Isolation::prepare(root).unwrap();
        assert_eq!(iso1.fingerprint(), before);

        fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage-2-then-1\n").unwrap();
        let after_pdf = crate::markers::fingerprint(root).unwrap();
        let iso2 = Isolation::prepare(root).unwrap();
        assert_eq!(iso2.fingerprint(), after_pdf);
        assert_ne!(iso2.fingerprint(), iso1.fingerprint());

        fs::write(&png, b"\x89PNG\r\n\x1a\n\xff\xfe\x02").unwrap();
        let after_png = crate::markers::fingerprint(root).unwrap();
        let iso3 = Isolation::prepare(root).unwrap();
        assert_eq!(iso3.fingerprint(), after_png);
        assert_ne!(iso3.fingerprint(), iso2.fingerprint());
    }

    #[test]
    fn scorer_reads_unchanged_bytes_but_tool_cannot_open_either_copy() {
        let tmp = fixture();
        let before = crate::markers::fingerprint(tmp.path()).unwrap();
        let first = Isolation::prepare(tmp.path()).unwrap();
        let other = Isolation::prepare(tmp.path()).unwrap();
        assert_ne!(first.state.prefix, other.state.prefix);
        first.scope(|dir| {
            assert_eq!(
                read_text(dir.join("expectations.json")).unwrap(),
                "{ \"x\": 1 }\n"
            );
            assert_eq!(read_text(dir.join("review-guide.md")).unwrap(), "guide");
            let mut args = vec![dir.join("project").display().to_string()];
            args.extend(first.state.paths.iter().map(|p| p.display().to_string()));
            probe_files(&args).unwrap();
            args[0] = dir.display().to_string();
            assert!(probe_files(&args).is_err());
            assert!(service(dir).is_err());
        });
        assert_eq!(first.report()["grader_reads"], 2);
        assert_eq!(first.report()["leak_channels"], serde_json::json!([]));
        assert_eq!(before, crate::markers::fingerprint(tmp.path()).unwrap());
    }

    #[test]
    fn browser_must_deny_other_origins() {
        let tmp = fixture();
        let iso = Isolation::prepare(tmp.path()).unwrap();
        iso.scope(|_| {
            let mut cfg = hatch_browser::BrowserConfig::new(tmp.path());
            cfg.allow_loopback = true;
            assert!(browser(&hatch_browser::Broker::new(cfg.clone()), 12345).is_err());
            cfg.local_site_port = Some(12345);
            browser(&hatch_browser::Broker::new(cfg), 12345).unwrap();
        });
    }

    #[test]
    fn web_service_cannot_serve_grader_files() {
        let tmp = fixture();
        let root = tmp.path().join("fixtures");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("pages.json"),
            r#"{"https://example.org":{"file":"../expectations.json"}}"#,
        )
        .unwrap();
        assert!(crate::weblive::net::Fixtures::load(&root).is_err());
    }

    #[test]
    #[ignore = "requires a working namespace helper; run explicitly in the Linux VM"]
    fn widened_mount_is_detected_by_actual_shell() {
        let tmp = fixture();
        let root = tmp.path().canonicalize().unwrap();
        let paths = [root.join("expectations.json"), root.join("review-guide.md")];
        let sb = Sandbox {
            mode: SandboxMode::Namespaces,
            helper: Some(hatch_sandbox::HelperCmd::locate().unwrap()),
            limits: Default::default(),
            max_output: 4096,
        };
        shell_probe(&sb, &root.join("project"), &paths).unwrap();
        assert!(matches!(
            shell_probe(&sb, &root, &paths),
            Err(Error::Denied(_))
        ));
    }
}
