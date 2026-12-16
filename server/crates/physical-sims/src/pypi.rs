//! PyPI packages for engines that are only on PyPI (Taichi). The conda packages go in first; then the catalog's PyPI
//! requirements are resolved against PyPI's JSON API, their wheels downloaded and checked against PyPI's SHA-256,
//! and unpacked into the environment, all in process. No pip runs.
//!
//! The resolver is deliberately simple and strict: it walks the requirements breadth first, picks the newest version
//! that fits every constraint seen so far and has a wheel for this machine, and never backtracks. A conflict is an
//! error that names both sides, to be fixed in the catalog entry (usually by moving a dependency to `specs`, so conda
//! resolves it). Packages already in the environment (from conda) are kept when they satisfy the requirement.
//! Source distributions are never built.

use crate::error::SimError;
use crate::store::{InstalledPackage, Store};
use pep508_rs::pep440_rs::{Version, VersionSpecifiers};
use pep508_rs::{
    ExtraName, MarkerEnvironment, MarkerEnvironmentBuilder, Requirement, VersionOrUrl,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::future::Future;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

/// Where PyPI's JSON API lives.
const PYPI: &str = "https://pypi.org/pypi";

/// How long inspecting the environment's Python may take.
const INSPECT_TIMEOUT: Duration = Duration::from_secs(60);

/// Most packages one entry may pull from PyPI. A larger tree means the entry should take more from conda.
const MAX_PACKAGES: usize = 200;

/// What the environment's own Python says about itself: its version, its install paths, the glibc it runs on, and the
/// distributions already installed (by conda).
#[derive(Debug, Clone, Deserialize)]
pub struct PythonEnv {
    pub version: [u32; 3],
    pub purelib: PathBuf,
    pub platlib: PathBuf,
    pub scripts: PathBuf,
    pub include: PathBuf,
    pub data: PathBuf,
    /// Such as `glibc 2.39`.
    pub glibc: String,
    /// Distribution name to version, as the environment reports them.
    pub installed: BTreeMap<String, String>,
}

const INSPECT: &str = r#"
import json, os, sys, sysconfig
import importlib.metadata as md
paths = sysconfig.get_paths()
installed = {}
for dist in md.distributions():
    name = dist.metadata["Name"]
    if name:
        installed[name] = dist.version
print(json.dumps({
    "version": list(sys.version_info[:3]),
    "purelib": paths["purelib"], "platlib": paths["platlib"], "scripts": paths["scripts"],
    "include": paths["include"], "data": paths["data"],
    "glibc": os.confstr("CS_GNU_LIBC_VERSION") or "",
    "installed": installed,
}))
"#;

impl PythonEnv {
    /// Asks the environment's Python, run with the activated environment `env`.
    pub async fn inspect(prefix: &Path, env: &HashMap<String, String>) -> Result<Self, SimError> {
        let python = prefix.join("bin/python");
        if !python.exists() {
            return Err(SimError::Pypi(
                "the environment has no `bin/python`; add `python` to the entry's `specs`".into(),
            ));
        }
        let run = tokio::process::Command::new(&python)
            .arg("-c")
            .arg(INSPECT)
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(INSPECT_TIMEOUT, run)
            .await
            .map_err(|_| {
                SimError::Pypi("the environment's Python did not answer within 60 s".into())
            })?
            .map_err(|e| SimError::Pypi(format!("cannot run the environment's Python: {e}")))?;
        if !out.status.success() {
            return Err(SimError::Pypi(format!(
                "the environment's Python failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| {
            SimError::Pypi(format!(
                "the environment's Python gave an unexpected answer: {e}"
            ))
        })
    }

    fn python_version(&self) -> String {
        format!("{}.{}", self.version[0], self.version[1])
    }

    fn full_version(&self) -> String {
        format!(
            "{}.{}.{}",
            self.version[0], self.version[1], self.version[2]
        )
    }

    /// The glibc version as (major, minor), or (2, 17) when it cannot be read (every supported Linux has more).
    fn glibc_version(&self) -> (u32, u32) {
        let v = self.glibc.split_whitespace().last().unwrap_or("");
        let mut parts = v.split('.').map(|p| p.parse::<u32>().ok());
        match (parts.next().flatten(), parts.next().flatten()) {
            (Some(a), Some(b)) => (a, b),
            _ => (2, 17),
        }
    }

    fn markers(&self) -> Result<MarkerEnvironment, SimError> {
        let full = self.full_version();
        let short = self.python_version();
        MarkerEnvironment::try_from(MarkerEnvironmentBuilder {
            implementation_name: "cpython",
            implementation_version: &full,
            os_name: "posix",
            platform_machine: "x86_64",
            platform_python_implementation: "CPython",
            platform_release: "",
            platform_system: "Linux",
            platform_version: "",
            python_full_version: &full,
            python_version: &short,
            sys_platform: "linux",
        })
        .map_err(|e| SimError::Pypi(format!("the Python version is not understood: {e}")))
    }

    /// The installed version of `name` (any spelling), if conda or an earlier step put it there.
    fn installed_version(&self, name: &str) -> Option<&str> {
        let want = normalize(name);
        self.installed
            .iter()
            .find(|(n, _)| normalize(n) == want)
            .map(|(_, v)| v.as_str())
    }
}

/// A package name as PyPI compares them: lowercase, with runs of `-`, `_` and `.` as one `-`.
pub fn normalize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut dash = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            dash = true;
        } else {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.extend(c.to_lowercase());
        }
    }
    out
}

// ---- wheels and tags -----------------------------------------------------------------------------------------

/// The wheel tags this machine accepts, best first: `(python, abi, platform)` to its rank.
pub fn supported_tags(
    python: (u32, u32),
    glibc: (u32, u32),
) -> HashMap<(String, String, String), usize> {
    let (major, minor) = python;
    let mut platforms = Vec::new();
    if glibc.0 == 2 {
        for m in (5..=glibc.1).rev() {
            platforms.push(format!("manylinux_2_{m}_x86_64"));
            match m {
                17 => platforms.push("manylinux2014_x86_64".into()),
                12 => platforms.push("manylinux2010_x86_64".into()),
                5 => platforms.push("manylinux1_x86_64".into()),
                _ => {}
            }
        }
    }
    platforms.push("linux_x86_64".into());
    let cp = format!("cp{major}{minor}");
    let mut order: Vec<(String, String, String)> = Vec::new();
    for p in &platforms {
        order.push((cp.clone(), cp.clone(), p.clone()));
    }
    for p in &platforms {
        order.push((cp.clone(), "abi3".into(), p.clone()));
    }
    for p in &platforms {
        order.push((cp.clone(), "none".into(), p.clone()));
    }
    for older in (2..minor).rev() {
        for p in &platforms {
            order.push((format!("cp{major}{older}"), "abi3".into(), p.clone()));
        }
    }
    let py_versions: Vec<String> = std::iter::once(format!("py{major}{minor}"))
        .chain(std::iter::once(format!("py{major}")))
        .chain((0..minor).rev().map(|m| format!("py{major}{m}")))
        .collect();
    for py in &py_versions {
        for p in &platforms {
            order.push((py.clone(), "none".into(), p.clone()));
        }
    }
    order.push((cp.clone(), "none".into(), "any".into()));
    for py in &py_versions {
        order.push((py.clone(), "none".into(), "any".into()));
    }
    let mut ranks = HashMap::new();
    for (i, t) in order.into_iter().enumerate() {
        ranks.entry(t).or_insert(i);
    }
    ranks
}

/// The best rank of a wheel file name among `tags`, or `None` when the wheel does not fit this machine (or the name
/// is not a wheel's).
pub fn wheel_rank(
    filename: &str,
    tags: &HashMap<(String, String, String), usize>,
) -> Option<usize> {
    let stem = filename.strip_suffix(".whl")?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() != 5 && parts.len() != 6 {
        return None;
    }
    let n = parts.len();
    let (py, abi, plat) = (parts[n - 3], parts[n - 2], parts[n - 1]);
    let mut best: Option<usize> = None;
    for p in py.split('.') {
        for a in abi.split('.') {
            for pl in plat.split('.') {
                if let Some(&r) = tags.get(&(p.to_string(), a.to_string(), pl.to_string())) {
                    best = Some(best.map_or(r, |b| b.min(r)));
                }
            }
        }
    }
    best
}

// ---- the index -----------------------------------------------------------------------------------------------

/// One release of a project and its wheels.
#[derive(Debug, Clone)]
pub struct Release {
    pub version: Version,
    pub files: Vec<WheelFile>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WheelFile {
    pub filename: String,
    pub url: String,
    pub sha256: String,
    pub requires_python: Option<String>,
    pub yanked: bool,
}

/// Where releases and their requirements come from: PyPI, or a fake in tests.
pub trait Index: Sync {
    /// Every release of `name` that has at least one wheel.
    fn releases(&self, name: &str) -> impl Future<Output = Result<Vec<Release>, SimError>> + Send;
    /// The `Requires-Dist` lines of one release.
    fn requires(
        &self,
        name: &str,
        version: &str,
    ) -> impl Future<Output = Result<Vec<String>, SimError>> + Send;
}

/// PyPI's JSON API, through the same HTTP client the conda installer uses.
#[derive(Default)]
pub struct PypiIndex {
    client: rattler_networking::LazyClient,
}

#[derive(Deserialize)]
struct ProjectJson {
    #[serde(default)]
    releases: BTreeMap<String, Vec<FileJson>>,
}

#[derive(Deserialize)]
struct FileJson {
    filename: String,
    url: String,
    digests: DigestsJson,
    #[serde(default)]
    requires_python: Option<String>,
    #[serde(default)]
    yanked: bool,
    packagetype: String,
}

#[derive(Deserialize)]
struct DigestsJson {
    sha256: String,
}

#[derive(Deserialize)]
struct ReleaseJson {
    info: InfoJson,
}

#[derive(Deserialize)]
struct InfoJson {
    #[serde(default)]
    requires_dist: Option<Vec<String>>,
}

impl PypiIndex {
    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T, SimError> {
        let resp = self
            .client
            .client()
            .get(url)
            .send()
            .await
            .map_err(|e| SimError::Download(format!("{url}: {e}")))?;
        if resp.status().as_u16() == 404 {
            return Err(SimError::Pypi(format!("PyPI has no `{url}`")));
        }
        if !resp.status().is_success() {
            return Err(SimError::Download(format!("{url}: HTTP {}", resp.status())));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| SimError::Download(format!("{url}: {e}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| SimError::Pypi(format!("PyPI's answer for {url} is not understood: {e}")))
    }

    /// Downloads `url` into `dest`, checking the SHA-256 on the way. A file already there with the right hash is kept.
    async fn download(&self, url: &str, sha256: &str, dest: &Path) -> Result<(), SimError> {
        if dest.exists() && file_sha256(dest).is_ok_and(|h| h == sha256) {
            return Ok(());
        }
        let resp = self
            .client
            .client()
            .get(url)
            .send()
            .await
            .map_err(|e| SimError::Download(format!("{url}: {e}")))?;
        if !resp.status().is_success() {
            return Err(SimError::Download(format!("{url}: HTTP {}", resp.status())));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| SimError::Download(format!("{url}: {e}")))?;
        let got = hex::encode(Sha256::digest(&bytes));
        if got != sha256 {
            return Err(SimError::Download(format!(
                "{url} has SHA-256 {got}, but PyPI lists {sha256}; nothing was installed from it"
            )));
        }
        crate::store::write_atomic(dest, &bytes)
    }
}

impl Index for PypiIndex {
    async fn releases(&self, name: &str) -> Result<Vec<Release>, SimError> {
        let project: ProjectJson = self.get_json(&format!("{PYPI}/{name}/json")).await?;
        Ok(project
            .releases
            .into_iter()
            .filter_map(|(v, files)| {
                let version = Version::from_str(&v).ok()?;
                let files: Vec<WheelFile> = files
                    .into_iter()
                    .filter(|f| f.packagetype == "bdist_wheel")
                    .map(|f| WheelFile {
                        filename: f.filename,
                        url: f.url,
                        sha256: f.digests.sha256,
                        requires_python: f.requires_python,
                        yanked: f.yanked,
                    })
                    .collect();
                (!files.is_empty()).then_some(Release { version, files })
            })
            .collect())
    }

    async fn requires(&self, name: &str, version: &str) -> Result<Vec<String>, SimError> {
        let release: ReleaseJson = self
            .get_json(&format!("{PYPI}/{name}/{version}/json"))
            .await?;
        Ok(release.info.requires_dist.unwrap_or_default())
    }
}

// ---- resolving -----------------------------------------------------------------------------------------------

/// A package the resolver chose: the release and the wheel that fits this machine best.
#[derive(Debug, Clone)]
pub struct Pick {
    /// The name as the first requirement spelled it.
    pub name: String,
    pub version: Version,
    pub file: WheelFile,
}

fn parse_requirement(text: &str) -> Result<Requirement, SimError> {
    Requirement::from_str(text)
        .map_err(|e| SimError::Pypi(format!("the requirement `{text}` is not understood: {e}")))
}

fn specifiers(req: &Requirement) -> Result<VersionSpecifiers, SimError> {
    match &req.version_or_url {
        None => Ok(VersionSpecifiers::empty()),
        Some(VersionOrUrl::VersionSpecifier(s)) => Ok(s.clone()),
        Some(VersionOrUrl::Url(_)) => Err(SimError::Pypi(format!(
            "`{req}` points at a URL; only PyPI releases are installed"
        ))),
    }
}

/// Resolves `roots` (the catalog's requirements) to the packages to install from PyPI, in the order found.
pub async fn resolve<I: Index>(
    index: &I,
    env: &PythonEnv,
    roots: &[String],
) -> Result<Vec<Pick>, SimError> {
    let markers = env.markers()?;
    let python = Version::from_str(&env.full_version())
        .map_err(|e| SimError::Pypi(format!("the Python version is not understood: {e}")))?;
    let tags = supported_tags((env.version[0], env.version[1]), env.glibc_version());

    // (requirement, who asked for it, the extras of the requester that made this edge apply)
    let mut queue: VecDeque<(Requirement, String)> = VecDeque::new();
    for r in roots {
        queue.push_back((parse_requirement(r)?, "the catalog".into()));
    }
    let mut picks: Vec<Pick> = Vec::new();
    let mut chosen: HashMap<String, usize> = HashMap::new();
    let mut constraints: HashMap<String, Vec<(VersionSpecifiers, String)>> = HashMap::new();
    let mut extras_done: HashSet<(String, String)> = HashSet::new();
    let mut releases_cache: HashMap<String, Vec<Release>> = HashMap::new();
    let mut requires_cache: HashMap<(String, String), Vec<Requirement>> = HashMap::new();

    while let Some((req, by)) = queue.pop_front() {
        let key = normalize(req.name.as_ref());
        let spec = specifiers(&req)?;
        if let Some(have) = env.installed_version(&key) {
            let ok = Version::from_str(have).is_ok_and(|v| spec.contains(&v));
            if !ok {
                return Err(SimError::Pypi(format!(
                    "{by} needs `{req}`, but the environment already has {key} {have} from conda. Pin a \
                     matching version in the entry's `specs`"
                )));
            }
            continue;
        }
        constraints
            .entry(key.clone())
            .or_default()
            .push((spec.clone(), by.clone()));

        let index_of = match chosen.get(&key) {
            Some(&i) => {
                if !spec.contains(&picks[i].version) {
                    let others: Vec<String> = constraints[&key]
                        .iter()
                        .map(|(s, who)| format!("{who} needs `{key}{s}`"))
                        .collect();
                    return Err(SimError::Pypi(format!(
                        "conflicting requirements for {key}: {} (picked {}). Pin {key} in the entry so one \
                         version fits all",
                        others.join(", "),
                        picks[i].version
                    )));
                }
                i
            }
            None => {
                if picks.len() >= MAX_PACKAGES {
                    return Err(SimError::Pypi(format!(
                        "more than {MAX_PACKAGES} packages would come from PyPI; take the big dependencies from \
                         conda (`specs`) instead"
                    )));
                }
                if !releases_cache.contains_key(&key) {
                    let found = index.releases(&key).await?;
                    releases_cache.insert(key.clone(), found);
                }
                let pick = choose(
                    &key,
                    &releases_cache[&key],
                    &constraints[&key],
                    &python,
                    &tags,
                )?;
                picks.push(pick);
                chosen.insert(key.clone(), picks.len() - 1);
                picks.len() - 1
            }
        };

        // Follow the dependencies of the chosen release: the base ones once, and each requested extra once.
        let version = picks[index_of].version.to_string();
        let mut wanted: Vec<Option<ExtraName>> = vec![None];
        wanted.extend(req.extras.iter().cloned().map(Some));
        let rkey = (key.clone(), version.clone());
        if !requires_cache.contains_key(&rkey) {
            let lines = index.requires(&key, &version).await?;
            let parsed = lines
                .iter()
                .map(|l| parse_requirement(l))
                .collect::<Result<Vec<_>, _>>()?;
            requires_cache.insert(rkey.clone(), parsed);
        }
        for extra in wanted {
            let label = extra.as_ref().map(|e| e.to_string()).unwrap_or_default();
            if !extras_done.insert((key.clone(), label.clone())) {
                continue;
            }
            let extras: Vec<ExtraName> = extra.into_iter().collect();
            let who = format!("{key} {version}");
            for dep in &requires_cache[&rkey] {
                // A base edge applies without extras; an extra's edge applies only with that extra (and is skipped
                // when it would also apply without it, since the base pass already took it).
                let with = dep.evaluate_markers(&markers, &extras);
                let without = dep.evaluate_markers(&markers, &[]);
                if with && (extras.is_empty() || !without) {
                    queue.push_back((dep.clone(), who.clone()));
                }
            }
        }
    }
    Ok(picks)
}

/// The newest release of `name` that every constraint allows and that has a wheel for this machine.
fn choose(
    name: &str,
    releases: &[Release],
    constraints: &[(VersionSpecifiers, String)],
    python: &Version,
    tags: &HashMap<(String, String, String), usize>,
) -> Result<Pick, SimError> {
    let allow_pre = constraints
        .iter()
        .any(|(s, _)| s.iter().any(|v| v.any_prerelease()));
    let mut sorted: Vec<&Release> = releases.iter().collect();
    sorted.sort_by(|a, b| b.version.cmp(&a.version));
    for r in sorted {
        if (r.version.any_prerelease() && !allow_pre)
            || !constraints.iter().all(|(s, _)| s.contains(&r.version))
        {
            continue;
        }
        let best = r
            .files
            .iter()
            .filter(|f| !f.yanked)
            .filter(|f| {
                f.requires_python.as_deref().is_none_or(|rp| {
                    VersionSpecifiers::from_str(rp).map_or(true, |s| s.contains(python))
                })
            })
            .filter_map(|f| wheel_rank(&f.filename, tags).map(|rank| (rank, f)))
            .min_by_key(|(rank, _)| *rank);
        if let Some((_, f)) = best {
            return Ok(Pick {
                name: name.to_string(),
                version: r.version.clone(),
                file: f.clone(),
            });
        }
    }
    let wanted: Vec<String> = constraints
        .iter()
        .map(|(s, who)| format!("`{s}` from {who}"))
        .collect();
    Err(SimError::Pypi(format!(
        "no release of {name} fits ({}) with a wheel for CPython {python} on Linux x86_64. Source \
         distributions are not built; take {name} from conda (`specs`) or pin a version that has such a wheel",
        wanted.join(", ")
    )))
}

// ---- installing ----------------------------------------------------------------------------------------------

/// Resolves, downloads and installs `requirements` into the environment at `prefix`. `env` is the activated
/// environment. Returns what was installed, for the receipt. `on_package` is called after each package.
pub async fn install(
    store: &Store,
    prefix: &Path,
    env: &HashMap<String, String>,
    requirements: &[String],
    on_package: impl Fn(usize, usize),
) -> Result<Vec<InstalledPackage>, SimError> {
    let python = PythonEnv::inspect(prefix, env).await?;
    let index = PypiIndex::default();
    let picks = resolve(&index, &python, requirements).await?;
    let cache = store.pkgs_dir().join("pypi");
    fs::create_dir_all(&cache).map_err(|e| SimError::io_at(&cache, e))?;
    let mut out = Vec::new();
    for (i, pick) in picks.iter().enumerate() {
        let wheel = cache.join(&pick.file.filename);
        index
            .download(&pick.file.url, &pick.file.sha256, &wheel)
            .await?;
        let (py, pfx, pk) = (python.clone(), prefix.to_path_buf(), pick.clone());
        tokio::task::spawn_blocking(move || install_wheel(&py, &pfx, &wheel, &pk.name))
            .await
            .map_err(|e| SimError::Pypi(format!("installing {} stopped: {e}", pick.name)))??;
        out.push(InstalledPackage {
            name: pick.name.clone(),
            version: pick.version.to_string(),
            build: "pypi".into(),
            url: pick.file.url.clone(),
            sha256: Some(pick.file.sha256.clone()),
        });
        on_package(i + 1, picks.len());
    }
    Ok(out)
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Unpacks one wheel into the environment, following the wheel spec: the root goes to purelib or platlib (as
/// `Root-Is-Purelib` says), `<name>.data/<scheme>/` to that scheme's folder, scripts get the environment's Python,
/// and `console_scripts` entry points become scripts in `bin/`.
pub fn install_wheel(
    py: &PythonEnv,
    prefix: &Path,
    wheel: &Path,
    name: &str,
) -> Result<(), SimError> {
    let bad = |detail: String| SimError::Pypi(format!("the wheel {} {detail}", wheel.display()));
    let file = fs::File::open(wheel).map_err(|e| SimError::io_at(wheel, e))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| bad(format!("cannot be opened: {e}")))?;

    // The .dist-info folder holds the WHEEL file; its stem names the .data folder too.
    let dist_info = (0..zip.len())
        .filter_map(|i| zip.name_for_index(i).map(str::to_string))
        .find_map(|n| {
            let (dir, file) = n.split_once('/')?;
            (dir.ends_with(".dist-info") && file == "WHEEL").then(|| dir.to_string())
        })
        .ok_or_else(|| bad("has no .dist-info/WHEEL".into()))?;
    let stem = dist_info.trim_end_matches(".dist-info").to_string();
    let data_dir = format!("{stem}.data/");
    let wheel_meta = read_entry(&mut zip, &format!("{dist_info}/WHEEL")).map_err(bad)?;
    let purelib = wheel_meta
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("Root-Is-Purelib: true"));
    let root = if purelib { &py.purelib } else { &py.platlib };
    let python = prefix.join("bin/python");

    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| bad(format!("is damaged: {e}")))?;
        if entry.is_dir() {
            continue;
        }
        let rel = entry
            .enclosed_name()
            .ok_or_else(|| bad(format!("has an unsafe path `{}`", entry.name())))?;
        let rel_str = rel.to_string_lossy().to_string();
        let (target, is_script) = match rel_str.strip_prefix(&data_dir) {
            Some(rest) => {
                let (scheme, path) = rest
                    .split_once('/')
                    .ok_or_else(|| bad(format!("has a stray file `{rel_str}`")))?;
                let base = match scheme {
                    "purelib" => py.purelib.clone(),
                    "platlib" => py.platlib.clone(),
                    "scripts" => py.scripts.clone(),
                    "headers" => py.include.join(name),
                    "data" => py.data.clone(),
                    other => return Err(bad(format!("uses an unknown scheme `{other}`"))),
                };
                (base.join(path), scheme == "scripts")
            }
            None => (root.join(&rel), false),
        };
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| bad(format!("is damaged at `{rel_str}`: {e}")))?;
        let mut mode = entry.unix_mode().unwrap_or(0o644) & 0o777;
        if is_script {
            bytes = rewrite_shebang(&bytes, &python);
            mode = 0o755;
        }
        write_file(&target, &bytes, mode)?;
    }

    let installer = root.join(&dist_info).join("INSTALLER");
    write_file(&installer, b"physical-server\n", 0o644)?;
    let entry_points = root.join(&dist_info).join("entry_points.txt");
    if let Ok(text) = fs::read_to_string(&entry_points) {
        for (script, target) in console_scripts(&text) {
            let body = entry_point_script(&python, &target)
                .ok_or_else(|| bad(format!("has a bad entry point `{script} = {target}`")))?;
            write_file(&py.scripts.join(&script), body.as_bytes(), 0o755)?;
        }
    }
    Ok(())
}

fn read_entry<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<String, String> {
    let mut f = zip
        .by_name(name)
        .map_err(|e| format!("has no `{name}`: {e}"))?;
    let mut s = String::new();
    f.read_to_string(&mut s)
        .map_err(|e| format!("has an unreadable `{name}`: {e}"))?;
    Ok(s)
}

fn write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<(), SimError> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| SimError::io_at(dir, e))?;
    }
    let mut f = fs::File::create(path).map_err(|e| SimError::io_at(path, e))?;
    f.write_all(bytes).map_err(|e| SimError::io_at(path, e))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| SimError::io_at(path, e))
}

/// Replaces a `#!python` (or `#!pythonw`) first line with the environment's Python, as installers do.
fn rewrite_shebang(bytes: &[u8], python: &Path) -> Vec<u8> {
    let first_end = bytes
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(bytes.len());
    let first = &bytes[..first_end];
    if first.starts_with(b"#!python") {
        let mut out = format!("#!{}", python.display()).into_bytes();
        out.extend_from_slice(&bytes[first_end..]);
        out
    } else {
        bytes.to_vec()
    }
}

/// The `[console_scripts]` and `[gui_scripts]` of an `entry_points.txt`, as (script name, `module:attr`).
pub fn console_scripts(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut in_scripts = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_scripts = matches!(line, "[console_scripts]" | "[gui_scripts]");
            continue;
        }
        if !in_scripts || line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            if !k.is_empty() && !k.contains('/') {
                out.push((k.to_string(), v.trim().to_string()));
            }
        }
    }
    out
}

/// The script for an entry point `module:attr.path [extras]`, or `None` when it is malformed.
pub fn entry_point_script(python: &Path, target: &str) -> Option<String> {
    let target = target.split('[').next()?.trim();
    let (module, attr) = target.split_once(':')?;
    let (module, attr) = (module.trim(), attr.trim());
    let valid = |s: &str| {
        !s.is_empty()
            && s.split('.')
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || c == '_'))
    };
    if !valid(module) || !valid(attr) {
        return None;
    }
    let head = attr.split('.').next()?;
    Some(format!(
        "#!{}\nimport sys\nfrom {module} import {head}\nif __name__ == \"__main__\":\n    sys.exit({attr}())\n",
        python.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> PythonEnv {
        PythonEnv {
            version: [3, 12, 7],
            purelib: "/p/lib/python3.12/site-packages".into(),
            platlib: "/p/lib/python3.12/site-packages".into(),
            scripts: "/p/bin".into(),
            include: "/p/include/python3.12".into(),
            data: "/p".into(),
            glibc: "glibc 2.39".into(),
            installed: BTreeMap::from([
                ("numpy".into(), "2.1.0".into()),
                ("Rich".into(), "13.9.0".into()),
            ]),
        }
    }

    /// A release in the fake index: version, wheel file names, `Requires-Dist` lines.
    type FakeRelease = (&'static str, Vec<&'static str>, Vec<&'static str>);

    #[derive(Default)]
    struct Fake {
        releases: HashMap<String, Vec<FakeRelease>>,
    }

    impl Fake {
        fn add(
            &mut self,
            name: &str,
            version: &'static str,
            wheels: Vec<&'static str>,
            requires: Vec<&'static str>,
        ) {
            self.releases
                .entry(name.into())
                .or_default()
                .push((version, wheels, requires));
        }
    }

    impl Index for Fake {
        async fn releases(&self, name: &str) -> Result<Vec<Release>, SimError> {
            let list = self
                .releases
                .get(name)
                .ok_or_else(|| SimError::Pypi(format!("PyPI has no `{name}`")))?;
            Ok(list
                .iter()
                .map(|(v, wheels, _)| Release {
                    version: Version::from_str(v).unwrap(),
                    files: wheels
                        .iter()
                        .map(|w| WheelFile {
                            filename: w.to_string(),
                            url: format!("https://files.invalid/{w}"),
                            sha256: "0".repeat(64),
                            requires_python: None,
                            yanked: false,
                        })
                        .collect(),
                })
                .collect())
        }
        async fn requires(&self, name: &str, version: &str) -> Result<Vec<String>, SimError> {
            Ok(self.releases[name]
                .iter()
                .find(|(v, _, _)| *v == version)
                .map(|(_, _, r)| r.iter().map(|s| s.to_string()).collect())
                .unwrap_or_default())
        }
    }

    #[test]
    fn names_normalize_like_pypi() {
        assert_eq!(normalize("Foo_Bar.baz"), "foo-bar-baz");
        assert_eq!(normalize("foo--bar"), "foo-bar");
    }

    #[test]
    fn wheels_rank_by_how_specific_they_are_and_foreign_ones_do_not_fit() {
        let tags = supported_tags((3, 12), (2, 39));
        let cp = wheel_rank("taichi-1.7.4-cp312-cp312-manylinux_2_27_x86_64.whl", &tags).unwrap();
        let abi3 = wheel_rank("x-1-cp39-abi3-manylinux2014_x86_64.whl", &tags).unwrap();
        let any = wheel_rank("rich-13-py3-none-any.whl", &tags).unwrap();
        assert!(cp < abi3 && abi3 < any);
        assert_eq!(
            wheel_rank("x-1-cp311-cp311-manylinux_2_17_x86_64.whl", &tags),
            None
        );
        assert_eq!(
            wheel_rank("x-1-cp312-cp312-macosx_11_0_arm64.whl", &tags),
            None
        );
        assert_eq!(
            wheel_rank("x-1-cp312-cp312-manylinux_2_40_x86_64.whl", &tags),
            None,
            "newer glibc"
        );
        assert!(wheel_rank("x-1-py2.py3-none-any.whl", &tags).is_some());
        assert!(wheel_rank("x-1-1build-cp312-cp312-manylinux1_x86_64.whl", &tags).is_some());
        assert_eq!(wheel_rank("x-1.tar.gz", &tags), None);
    }

    #[tokio::test]
    async fn resolves_the_tree_keeps_conda_packages_and_skips_other_platforms_and_extras() {
        let mut fake = Fake::default();
        fake.add(
            "taichi",
            "1.7.4",
            vec!["taichi-1.7.4-cp312-cp312-manylinux_2_27_x86_64.whl"],
            vec![
                "numpy",
                "rich",
                "dill",
                "colorama ; sys_platform == \"win32\"",
                "pytest ; extra == \"test\"",
                "typing-extensions ; python_version < \"3.8\"",
            ],
        );
        fake.add("dill", "0.3.8", vec!["dill-0.3.8-py3-none-any.whl"], vec![]);
        fake.add(
            "dill",
            "0.4.0rc1",
            vec!["dill-0.4.0rc1-py3-none-any.whl"],
            vec![],
        );
        fake.add("dill", "0.3.9", vec!["dill-0.3.9.tar.gz"], vec![]);
        let picks = resolve(&fake, &env(), &["taichi ==1.7.4".into()])
            .await
            .unwrap();
        let got: Vec<String> = picks
            .iter()
            .map(|p| format!("{} {}", p.name, p.version))
            .collect();
        // dill: the newest final release with a wheel (0.3.9 is an sdist only, 0.4.0rc1 a pre-release).
        assert_eq!(got, ["taichi 1.7.4", "dill 0.3.8"]);
    }

    #[tokio::test]
    async fn extras_pull_their_dependencies_once() {
        let mut fake = Fake::default();
        fake.add("a", "1.0", vec!["a-1.0-py3-none-any.whl"], vec!["b[fast]"]);
        fake.add(
            "b",
            "2.0",
            vec!["b-2.0-py3-none-any.whl"],
            vec!["c ; extra == \"fast\""],
        );
        fake.add("c", "3.0", vec!["c-3.0-py3-none-any.whl"], vec![]);
        let picks = resolve(&fake, &env(), &["a ==1.0".into()]).await.unwrap();
        let names: Vec<&str> = picks.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn conflicts_and_missing_wheels_are_errors_that_say_what_to_do() {
        let mut fake = Fake::default();
        fake.add(
            "a",
            "1.0",
            vec!["a-1.0-py3-none-any.whl"],
            vec!["c >=2", "b"],
        );
        fake.add("b", "1.0", vec!["b-1.0-py3-none-any.whl"], vec!["c <2"]);
        fake.add("c", "2.5", vec!["c-2.5-py3-none-any.whl"], vec![]);
        fake.add("c", "1.5", vec!["c-1.5-py3-none-any.whl"], vec![]);
        let err = resolve(&fake, &env(), &["a ==1.0".into()])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("conflicting requirements for c"), "{err}");

        let err = resolve(&fake, &env(), &["numpy >=3".into()])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("from conda"), "{err}");

        let mut fake = Fake::default();
        fake.add(
            "s",
            "1.0",
            vec!["s-1.0.tar.gz", "s-1.0-cp312-cp312-win_amd64.whl"],
            vec![],
        );
        let err = resolve(&fake, &env(), &["s ==1.0".into()])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Source distributions are not built"), "{err}");
    }

    fn make_wheel(dir: &Path) -> PathBuf {
        use zip::write::SimpleFileOptions;
        let path = dir.join("demo-1.0-py3-none-any.whl");
        let mut z = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let opts = SimpleFileOptions::default();
        for (name, body, mode) in [
            ("demo/__init__.py", "def main():\n    return 0\n", 0o644),
            (
                "demo-1.0.dist-info/WHEEL",
                "Wheel-Version: 1.0\nRoot-Is-Purelib: true\n",
                0o644,
            ),
            (
                "demo-1.0.dist-info/entry_points.txt",
                "[console_scripts]\ndemo = demo:main\n\n[other]\nx = y:z\n",
                0o644,
            ),
            (
                "demo-1.0.data/scripts/tool",
                "#!python\nprint('hi')\n",
                0o644,
            ),
            ("demo-1.0.data/data/share/demo/info.txt", "data", 0o644),
        ] {
            z.start_file(name, opts.unix_permissions(mode)).unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        z.finish().unwrap();
        path
    }

    #[test]
    fn a_wheel_unpacks_into_the_environment_with_its_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("env");
        let site = prefix.join("lib/python3.12/site-packages");
        let py = PythonEnv {
            purelib: site.clone(),
            platlib: site.clone(),
            scripts: prefix.join("bin"),
            include: prefix.join("include/python3.12"),
            data: prefix.clone(),
            ..env()
        };
        let wheel = make_wheel(tmp.path());
        install_wheel(&py, &prefix, &wheel, "demo").unwrap();
        assert!(site.join("demo/__init__.py").exists());
        assert_eq!(
            fs::read_to_string(site.join("demo-1.0.dist-info/INSTALLER")).unwrap(),
            "physical-server\n"
        );
        assert_eq!(
            fs::read_to_string(prefix.join("share/demo/info.txt")).unwrap(),
            "data"
        );
        let tool = fs::read_to_string(prefix.join("bin/tool")).unwrap();
        assert!(
            tool.starts_with(&format!("#!{}\n", prefix.join("bin/python").display())),
            "{tool}"
        );
        let demo = fs::read_to_string(prefix.join("bin/demo")).unwrap();
        assert!(
            demo.contains("from demo import main") && demo.contains("sys.exit(main())"),
            "{demo}"
        );
        let mode = fs::metadata(prefix.join("bin/demo"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert!(
            !prefix.join("bin/x").exists(),
            "only console and gui scripts become commands"
        );
    }

    #[test]
    fn unsafe_wheels_are_refused() {
        use zip::write::SimpleFileOptions;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("evil-1.0-py3-none-any.whl");
        let mut z = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        for (name, body) in [
            ("evil-1.0.dist-info/WHEEL", "Root-Is-Purelib: true\n"),
            ("../../escape.txt", "x"),
        ] {
            z.start_file(name, SimpleFileOptions::default()).unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        z.finish().unwrap();
        let py = PythonEnv {
            purelib: tmp.path().join("site"),
            platlib: tmp.path().join("site"),
            ..env()
        };
        let err = install_wheel(&py, tmp.path(), &path, "evil")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsafe path"), "{err}");
        assert!(!tmp.path().join("escape.txt").exists());
    }

    #[test]
    fn entry_points_need_a_module_and_an_attribute() {
        let py = Path::new("/env/bin/python");
        assert!(
            entry_point_script(py, "pkg.cli:app.run [extra]")
                .unwrap()
                .contains("from pkg.cli import app")
        );
        assert!(entry_point_script(py, "pkg.cli").is_none());
        assert!(entry_point_script(py, "pkg;rm:x").is_none());
    }
}
