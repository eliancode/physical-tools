//! The catalog: one TOML file per simulator in `server/sims/`, compiled into the binary so the server and the CLI
//! always agree on what can be installed. Each entry pins the engine version and the conda match specs, names the
//! programs a run may execute, and carries a smoke check that decides whether an install counts.

use crate::error::SimError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The catalog files, embedded at build time. A new simulator is a new file here and a line in this list.
const BUILTIN: &[(&str, &str)] = &[
    ("calculix.toml", include_str!("../../../sims/calculix.toml")),
    ("fenicsx.toml", include_str!("../../../sims/fenicsx.toml")),
    (
        "code-aster.toml",
        include_str!("../../../sims/code-aster.toml"),
    ),
    (
        "scikit-fem.toml",
        include_str!("../../../sims/scikit-fem.toml"),
    ),
    ("sfepy.toml", include_str!("../../../sims/sfepy.toml")),
    ("gmsh.toml", include_str!("../../../sims/gmsh.toml")),
    ("openfoam.toml", include_str!("../../../sims/openfoam.toml")),
    ("su2.toml", include_str!("../../../sims/su2.toml")),
    ("mujoco.toml", include_str!("../../../sims/mujoco.toml")),
    ("chrono.toml", include_str!("../../../sims/chrono.toml")),
    ("pybullet.toml", include_str!("../../../sims/pybullet.toml")),
    ("genesis.toml", include_str!("../../../sims/genesis.toml")),
    ("warp.toml", include_str!("../../../sims/warp.toml")),
    ("taichi.toml", include_str!("../../../sims/taichi.toml")),
    ("meshio.toml", include_str!("../../../sims/meshio.toml")),
    ("pyvista.toml", include_str!("../../../sims/pyvista.toml")),
    ("elmer.toml", include_str!("../../../sims/elmer.toml")),
];

/// Longest usage note an agent gets. Longer notes waste the agent's context; the catalog test enforces this.
pub const MAX_NOTES_CHARS: usize = 1500;

/// Whether a simulator can use a GPU. Shown to agents so they pick a machine-appropriate engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gpu {
    None,
    Optional,
    Required,
}

/// One simulation engine, as written in its catalog file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Simulator {
    pub id: String,
    pub name: String,
    /// The engine version this entry pins. The first spec must pin exactly this version.
    pub version: String,
    /// One line, shown in listings.
    pub summary: String,
    pub domains: Vec<String>,
    pub homepage: String,
    pub license: String,
    pub gpu: Gpu,
    /// Rough installed size, shown before an install and used by the disk check (twice this must be free).
    pub approx_size_mb: u64,
    pub platforms: Vec<String>,
    pub channels: Vec<String>,
    /// Conda match specs. The main package comes first and is pinned with `==`.
    pub specs: Vec<String>,
    /// Programs a run may execute. A single `"*"` means any executable in the environment's `bin/`.
    pub programs: Vec<String>,
    /// Names looked up on PATH only to report a copy that is not ours. Never used or changed by the manager.
    #[serde(default)]
    pub system_programs: Vec<String>,
    /// PyPI requirements installed into the environment after the conda packages, for engines that are only on
    /// PyPI. Each pins an exact version (`name ==1.2.3`). Their dependencies that conda already installed are kept;
    /// the rest come from PyPI.
    #[serde(default)]
    pub pypi: Vec<String>,
    /// A build from source, for engines on neither conda-forge nor PyPI. `specs` then lists the build tools and
    /// libraries, which the build uses from the environment.
    #[serde(default)]
    pub source: Option<Source>,
    /// How the engine's output becomes the simulation card's result.
    pub results: Results,
    pub check: Check,
    pub usage: Usage,
}

/// A source archive and the commands that build and install it into the environment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// A `.tar.gz`, `.tgz` or `.zip` over https. Its name must contain the entry's version.
    pub url: String,
    /// The archive's SHA-256, lowercase hex. A download with another hash is refused.
    pub sha256: String,
    /// Commands run in order, without a shell, in the activated environment. `{src}` is the unpacked source,
    /// `{build}` an empty build folder, `{prefix}` the environment and `{jobs}` the number of CPUs. The first word
    /// is looked up in the environment's `bin/` first.
    pub build: Vec<Vec<String>>,
    /// Shown before an install, so the person knows it is slow.
    pub approx_build_minutes: u32,
}

/// The result formats an engine writes that the card reads, and how to get there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Results {
    /// File formats, from [`RESULT_FORMATS`].
    pub formats: Vec<String>,
    /// One or two sentences for the agent: which file to give `show_simulation`, and any conversion step first.
    pub how: String,
}

/// Domains an entry may list.
pub const DOMAINS: &[&str] = &[
    "fea", "thermal", "cfd", "motion", "softbody", "meshing", "results",
];

/// Result formats the card reads (see `physical-sim-results`).
pub const RESULT_FORMATS: &[&str] = &["frd", "vtu", "vtp", "vtk", "pvd", "series", "json", "csv"];

/// The smoke check. An install counts only once it passes: the program runs in the activated environment and
/// `expect` must appear in its stdout or stderr.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub program: String,
    pub args: Vec<String>,
    pub expect: String,
}

/// Notes for agents, shown by `simulator_info`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub notes: String,
}

impl Simulator {
    /// Whether this entry can be installed on `platform`, such as `linux-64`.
    pub fn supports_platform(&self, platform: &str) -> bool {
        self.platforms.iter().any(|p| p == platform)
    }

    /// Whether `program` may be run from this simulator's environment.
    pub fn allows_program(&self, program: &str) -> bool {
        self.programs.iter().any(|p| p == "*" || p == program)
    }
}

/// All simulators in the catalog, by id.
#[derive(Debug, Clone)]
pub struct Catalog {
    entries: BTreeMap<String, Simulator>,
}

impl Catalog {
    /// Parses and checks the catalog compiled into this binary. Fails if any file is invalid, which the test suite
    /// also catches, so a release never ships a broken catalog.
    pub fn builtin() -> Result<Self, SimError> {
        Self::from_sources(BUILTIN)
    }

    /// Builds a catalog from `(file name, contents)` pairs. Each file is parsed and validated; ids must be unique.
    pub fn from_sources(sources: &[(&str, &str)]) -> Result<Self, SimError> {
        let mut entries = BTreeMap::new();
        for (file, text) in sources {
            let sim: Simulator = toml::from_str(text)
                .map_err(|e| SimError::Catalog(format!("`{file}` does not parse: {e}")))?;
            if let Err(problems) = validate(file, &sim) {
                return Err(SimError::Catalog(format!(
                    "`{file}` is not valid: {}",
                    problems.join("; ")
                )));
            }
            if entries.insert(sim.id.clone(), sim).is_some() {
                return Err(SimError::Catalog(format!(
                    "the id in `{file}` is used twice"
                )));
            }
        }
        Ok(Catalog { entries })
    }

    /// The entry with this id, if any.
    pub fn get(&self, id: &str) -> Option<&Simulator> {
        self.entries.get(id)
    }

    /// The entry with this id, or the `UnknownSimulator` error that lists the known ids for the agent.
    pub fn require(&self, id: &str) -> Result<&Simulator, SimError> {
        self.get(id).ok_or_else(|| SimError::UnknownSimulator {
            id: id.to_string(),
            known: self.ids().iter().map(|s| s.to_string()).collect(),
        })
    }

    /// Every entry, sorted by id.
    pub fn all(&self) -> Vec<&Simulator> {
        self.entries.values().collect()
    }

    /// Every id, sorted.
    pub fn ids(&self) -> Vec<&str> {
        self.entries.keys().map(String::as_str).collect()
    }
}

/// The platform string the catalog uses for this machine, or `None` when the simulator manager does not run here.
pub fn host_platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-64"),
        _ => None,
    }
}

/// Checks one catalog entry against the rules in docs/simulation.md. Returns every problem found, not just the
/// first, so one edit fixes them all. `file` is the catalog file name, which must match the id.
pub fn validate(file: &str, sim: &Simulator) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    if file != format!("{}.toml", sim.id) {
        problems.push(format!(
            "the id `{}` must match the file name `{file}`",
            sim.id
        ));
    }
    if !valid_id(&sim.id) {
        problems.push(format!("the id `{}` must match ^[a-z0-9-]+$", sim.id));
    }
    let pins =
        |req: &str| req.split_once("==").map(|(_, v)| v.trim()) == Some(sim.version.as_str());
    if sim.specs.is_empty() {
        problems.push("`specs` must not be empty".to_string());
    }
    // The engine itself is the first PyPI requirement, the source archive, or the first conda spec.
    if let Some(source) = &sim.source {
        if !sim.pypi.is_empty() {
            problems.push(
                "an entry builds from `source` or installs from `pypi`, not both".to_string(),
            );
        }
        let kind_ok = [".tar.gz", ".tgz", ".zip"]
            .iter()
            .any(|k| source.url.ends_with(k));
        if !source.url.starts_with("https://") || !source.url.contains(&sim.version) || !kind_ok {
            problems.push(format!(
                "the source url must be https, end in .tar.gz, .tgz or .zip, and contain the version `{}`",
                sim.version
            ));
        }
        if source.sha256.len() != 64
            || !source
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            problems.push("the source `sha256` must be 64 lowercase hex characters".to_string());
        }
        if source.build.is_empty() || source.build.iter().any(|c| c.is_empty()) {
            problems.push("the source `build` needs at least one non-empty command".to_string());
        }
    } else if let Some(first) = sim.pypi.first() {
        if !pins(first) {
            problems.push(format!(
                "the first PyPI requirement `{first}` must pin the version with `== {}`",
                sim.version
            ));
        }
    } else if let Some(first) = sim.specs.first()
        && !pins(first)
    {
        problems.push(format!(
            "the first spec `{first}` must pin the version with `== {}`",
            sim.version
        ));
    }
    for req in &sim.pypi {
        if !req.contains("==") {
            problems.push(format!(
                "the PyPI requirement `{req}` must pin a version with `==`"
            ));
        }
    }
    for d in &sim.domains {
        if !DOMAINS.contains(&d.as_str()) {
            problems.push(format!(
                "the domain `{d}` is not one of {}",
                DOMAINS.join(", ")
            ));
        }
    }
    if sim.domains.is_empty() {
        problems.push("`domains` must not be empty".to_string());
    }
    for f in &sim.results.formats {
        if !RESULT_FORMATS.contains(&f.as_str()) {
            problems.push(format!(
                "the result format `{f}` is not one of {}",
                RESULT_FORMATS.join(", ")
            ));
        }
    }
    let how = sim.results.how.trim();
    if how.is_empty() || how.chars().count() > 400 {
        problems.push("`results.how` must be 1 to 400 characters".to_string());
    }
    if !(sim.programs.len() == 1 && sim.programs[0] == "*") {
        if sim.programs.is_empty() {
            problems.push("`programs` must not be empty".to_string());
        }
        if !sim.programs.contains(&sim.check.program) {
            problems.push(format!(
                "the check program `{}` must be one of `programs`",
                sim.check.program
            ));
        }
    }
    if !sim.platforms.iter().any(|p| p == "linux-64") {
        problems.push("`platforms` must contain \"linux-64\"".to_string());
    }
    if sim.channels.is_empty() {
        problems.push("`channels` must not be empty".to_string());
    }
    let notes = sim.usage.notes.trim();
    if notes.is_empty() {
        problems.push("`usage.notes` must not be empty".to_string());
    } else if notes.chars().count() >= MAX_NOTES_CHARS {
        problems.push(format!(
            "`usage.notes` must be under {MAX_NOTES_CHARS} characters"
        ));
    }
    if sim.summary.contains('\n') || sim.summary.chars().count() >= 120 {
        problems.push("`summary` must be one line under 120 characters".to_string());
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_file_parses_and_validates() {
        let catalog = Catalog::builtin().expect("builtin catalog must be valid");
        assert_eq!(catalog.all().len(), BUILTIN.len());
    }

    #[test]
    fn the_catalog_has_the_decided_simulators() {
        let catalog = Catalog::builtin().unwrap();
        assert_eq!(
            catalog.ids(),
            vec![
                "calculix",
                "chrono",
                "code-aster",
                "elmer",
                "fenicsx",
                "genesis",
                "gmsh",
                "meshio",
                "mujoco",
                "openfoam",
                "pybullet",
                "pyvista",
                "scikit-fem",
                "sfepy",
                "su2",
                "taichi",
                "warp"
            ]
        );
    }

    #[test]
    fn ids_are_unique_and_match_their_file_names() {
        let mut seen = std::collections::HashSet::new();
        for (file, text) in BUILTIN {
            let sim: Simulator = toml::from_str(text).unwrap();
            assert!(seen.insert(sim.id.clone()), "duplicate id {}", sim.id);
            assert_eq!(*file, format!("{}.toml", sim.id));
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let text = BUILTIN[0]
            .1
            .replace("gpu = \"none\"", "gpu = \"none\"\nsurprise = 1");
        assert!(toml::from_str::<Simulator>(&text).is_err());
    }

    #[test]
    fn validation_reports_every_problem_at_once() {
        let mut sim: Simulator = toml::from_str(BUILTIN[0].1).unwrap();
        sim.specs = vec!["calculix >=2.24".into()];
        sim.platforms = vec!["osx-arm64".into()];
        sim.summary = "two\nlines".into();
        let problems = validate("wrong.toml", &sim).unwrap_err();
        assert!(problems.len() >= 4, "{problems:?}");
    }

    #[test]
    fn wildcard_programs_skip_the_check_program_rule() {
        let mut sim: Simulator = toml::from_str(BUILTIN[0].1).unwrap();
        sim.programs = vec!["*".into()];
        sim.check.program = "anything".into();
        assert!(validate("calculix.toml", &sim).is_ok());
    }

    #[test]
    fn unknown_ids_are_refused_with_the_known_list() {
        let catalog = Catalog::builtin().unwrap();
        assert!(catalog.require("calculix").is_ok());
        match catalog.require("nastran") {
            Err(SimError::UnknownSimulator { id, known }) => {
                assert_eq!(id, "nastran");
                assert!(known.contains(&"calculix".to_string()));
            }
            other => panic!("expected UnknownSimulator, got {other:?}"),
        }
    }

    #[test]
    fn allows_program_respects_the_wildcard() {
        let mut sim: Simulator = toml::from_str(BUILTIN[0].1).unwrap();
        assert!(sim.allows_program("ccx"));
        assert!(!sim.allows_program("rm"));
        sim.programs = vec!["*".into()];
        assert!(sim.allows_program("rm"));
    }
}
