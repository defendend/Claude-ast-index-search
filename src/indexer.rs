use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::Connection;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::LazyLock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::db;
use crate::minified;
use crate::parsers::{self, ParsedRef, ParsedSymbol};

/// File-size cap for parsing. Larger files are recorded in the `files`
/// table (so `update` still tracks their mtime) but never parsed — their
/// symbol contribution is 0. This prevents pathological RAM peaks on
/// minified bundles / generated proto bundles / vendor blobs.
///
/// Configurable via `AST_INDEX_MAX_FILE_SIZE` (bytes). Default: 1 MB.
mod swift_manifest;

fn max_file_size_bytes() -> u64 {
    std::env::var("AST_INDEX_MAX_FILE_SIZE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1_000_000)
}

/// Soft cap on the number of candidate files the walker accepts before
/// aborting. Protects against accidental `rebuild` on a VCS / monorepo
/// root that would index hundreds of millions of files.
///
/// Configurable via `AST_INDEX_MAX_FILES`. Default: 2_000_000. Set to 0
/// to disable entirely.
fn max_files_cap() -> usize {
    std::env::var("AST_INDEX_MAX_FILES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(2_000_000)
}

/// Soft threshold at which the walker prints a one-shot warning to stderr
/// but keeps going. Lets the user notice "I'm rebuilding something huge"
/// without aborting projects that legitimately have ~1M files.
///
/// Configurable via `AST_INDEX_WARN_FILES`. Default: 500_000. Set to 0 to
/// silence entirely.
fn warn_files_threshold() -> usize {
    std::env::var("AST_INDEX_WARN_FILES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(500_000)
}

/// Read the per-project `bypass_size_check` opt-in flag.
///
/// Set by `ast-index rebuild --force --remember` for projects where the
/// user has explicitly accepted the cost of indexing a very large root.
/// Future `rebuild`/`update` runs on that project skip the cap silently.
fn cap_disabled_for_root(conn: &Connection) -> bool {
    let row: rusqlite::Result<String> = conn.query_row(
        "SELECT value FROM metadata WHERE key = 'bypass_size_check'",
        [],
        |row| row.get(0),
    );
    matches!(row.as_deref(), Ok("1") | Ok("true") | Ok("yes"))
}

/// Per-worker stack size for the rayon parsing pool.
///
/// Tree-sitter parsers recurse on each node of the AST; pathological inputs
/// (Dart SDK test corpus, deeply nested generics, long expression chains) can
/// overflow the Rust default (≈ 2 MB on most platforms). 32 MB gives plenty
/// of headroom without committing the pages eagerly.
const RAYON_WORKER_STACK_SIZE: usize = 32 * 1024 * 1024;
const DEFAULT_PARALLELISM_CAP: usize = 8;

fn effective_num_threads() -> usize {
    std::env::var("AST_INDEX_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().min(DEFAULT_PARALLELISM_CAP))
                .unwrap_or(4)
        })
}

fn effective_chunk_size(total_files: usize) -> usize {
    if total_files >= 20_000 {
        1_000
    } else {
        500
    }
}

/// Sorted module lookup for efficient longest-prefix matching.
/// Entries sorted by path length descending so the longest (most specific) match is found first.
#[derive(Clone)]
struct ModuleLookup {
    sorted: Vec<(String, i64)>, // (path, module_id) sorted by path length desc
}

impl ModuleLookup {
    fn from_db(conn: &Connection) -> Result<Self> {
        let mut stmt = conn.prepare("SELECT id, path FROM modules")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(0)?))
        })?;
        let mut sorted: Vec<(String, i64)> = Vec::new();
        for row in rows {
            let (path, id) = row?;
            sorted.push((path, id));
        }
        sorted.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        Ok(ModuleLookup { sorted })
    }

    fn find(&self, file_path: &str) -> Option<i64> {
        self.sorted
            .iter()
            .find(|(path, _)| file_path.starts_with(path.as_str()))
            .map(|(_, id)| *id)
    }
}

/// Project type detected by markers
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProjectType {
    Android,  // Kotlin/Java - build.gradle.kts, settings.gradle.kts
    IOS,      // Swift/ObjC - Package.swift, *.xcodeproj
    Perl,     // Perl - .pm files, Makefile.PL, Build.PL
    Frontend, // JS/TS - package.json
    Python,   // Python - pyproject.toml, setup.py, setup.cfg, Pipfile, poetry.lock
    Go,       // Go - go.mod
    Rust,     // Rust - Cargo.toml
    Bazel,    // Bazel - BUILD, WORKSPACE
    Bsl,      // 1C:Enterprise - Configuration.mdo, Configuration.xml, .bsl files
    CSharp,   // C# - *.csproj, *.sln
    Cpp,      // C++ - CMakeLists.txt with .cpp/.h files
    Dart,     // Dart/Flutter - pubspec.yaml
    PHP,      // PHP - composer.json
    Ruby,     // Ruby - Gemfile, *.gemspec
    Scala,    // Scala - build.sbt
    Matlab,   // Matlab - .m files with classdef/function
    Zig,      // Zig - build.zig, build.zig.zon
    Sql,      // SQL - .sql files (no build-system marker, extension-only)
    Mixed,    // Multiple platforms present
    Unknown,
}

impl ProjectType {
    pub fn as_str(&self) -> &str {
        match self {
            ProjectType::Android => "Android (Kotlin/Java)",
            ProjectType::IOS => "iOS (Swift/ObjC)",
            ProjectType::Perl => "Perl",
            ProjectType::Frontend => "Frontend (JS/TS)",
            ProjectType::Python => "Python",
            ProjectType::Go => "Go",
            ProjectType::Rust => "Rust",
            ProjectType::Bazel => "Bazel",
            ProjectType::Bsl => "1C:Enterprise (BSL)",
            ProjectType::CSharp => "C# (.NET)",
            ProjectType::Cpp => "C/C++",
            ProjectType::Dart => "Dart/Flutter",
            ProjectType::PHP => "PHP",
            ProjectType::Ruby => "Ruby",
            ProjectType::Scala => "Scala",
            ProjectType::Matlab => "Matlab",
            ProjectType::Zig => "Zig",
            ProjectType::Sql => "SQL",
            ProjectType::Mixed => "Mixed",
            ProjectType::Unknown => "Unknown",
        }
    }
}

impl ProjectType {
    pub fn from_str(s: &str) -> Option<ProjectType> {
        match s.to_lowercase().as_str() {
            "android" | "kotlin" | "java" => Some(ProjectType::Android),
            "ios" | "swift" | "objc" => Some(ProjectType::IOS),
            "perl" => Some(ProjectType::Perl),
            "frontend" | "js" | "ts" | "typescript" | "javascript" => Some(ProjectType::Frontend),
            "python" | "py" => Some(ProjectType::Python),
            "go" | "golang" => Some(ProjectType::Go),
            "rust" | "rs" => Some(ProjectType::Rust),
            "bazel" => Some(ProjectType::Bazel),
            "bsl" | "1c" | "onescript" => Some(ProjectType::Bsl),
            "csharp" | "c#" | "cs" | "dotnet" | ".net" => Some(ProjectType::CSharp),
            "cpp" | "c++" | "c" => Some(ProjectType::Cpp),
            "dart" | "flutter" => Some(ProjectType::Dart),
            "php" | "laravel" => Some(ProjectType::PHP),
            "ruby" | "rb" | "rails" => Some(ProjectType::Ruby),
            "scala" | "sbt" => Some(ProjectType::Scala),
            "matlab" | "m" => Some(ProjectType::Matlab),
            "zig" => Some(ProjectType::Zig),
            "sql" => Some(ProjectType::Sql),
            _ => None,
        }
    }
}

/// Project configuration loaded from `.ast-index.yaml`
#[derive(serde::Deserialize, Default, Debug)]
pub struct ProjectConfig {
    pub roots: Option<Vec<String>>,
    pub exclude: Option<Vec<String>>,
    /// Allow-list: only index these directories (relative to root).
    /// When set, only matching top-level directories are indexed; everything else is skipped.
    pub include: Option<Vec<String>>,
    pub no_ignore: Option<bool>,
}

fn config_path(root: &Path) -> Option<PathBuf> {
    [".ast-index.yaml", ".ast-index.yml"]
        .iter()
        .map(|name| root.join(name))
        .find(|path| path.exists())
}

/// Load project config from `.ast-index.yaml` or `.ast-index.yml` in the given root.
/// Returns `None` if no config file found or on parse error (with warning).
pub fn load_config(root: &Path) -> Option<ProjectConfig> {
    let config_path = config_path(root)?;
    match fs::read_to_string(&config_path) {
        Ok(content) => match serde_yaml::from_str::<ProjectConfig>(&content) {
            Ok(config) => {
                eprintln!("Loaded config from {}", config_path.display());
                Some(config)
            }
            Err(e) => {
                eprintln!("Warning: failed to parse {}: {}", config_path.display(), e);
                None
            }
        },
        Err(e) => {
            eprintln!("Warning: failed to read {}: {}", config_path.display(), e);
            None
        }
    }
}

/// [`load_config`] without its stderr lines, for the grep-based commands that
/// read the config on every call. A broken file is reported by `rebuild`.
pub fn load_config_quiet(root: &Path) -> Option<ProjectConfig> {
    let content = fs::read_to_string(config_path(root)?).ok()?;
    serde_yaml::from_str(&content).ok()
}

/// Check if project has build system markers (Gradle/Maven build files)
pub fn has_android_markers(root: &Path) -> bool {
    root.join("settings.gradle.kts").exists()
        || root.join("settings.gradle").exists()
        || root.join("build.gradle.kts").exists()
        || root.join("build.gradle").exists()
        || root.join("pom.xml").exists()
}

/// Root files that mark a SwiftPM or Tuist project.
const SWIFT_ROOT_MARKERS: &[&str] = &["Package.swift", "Project.swift", "Workspace.swift", "Tuist.swift"];

/// Check if project has iOS markers (Xcode/SPM/Tuist)
pub fn has_ios_markers(root: &Path) -> bool {
    if SWIFT_ROOT_MARKERS.iter().any(|m| root.join(m).exists()) {
        return true;
    }
    // Check for .xcodeproj
    fs::read_dir(root)
        .map(|entries| {
            entries.filter_map(|e| e.ok()).any(|e| {
                e.path()
                    .extension()
                    .map(|ext| ext == "xcodeproj")
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// Find immediate subdirectories that are project roots.
/// Returns list of (path, project_type) for dirs with recognized project markers.
/// If 2+ subdirs have markers, treats root as monorepo and includes ALL subdirs.
/// `exclude` — optional gitignore-style matcher anchored to `root`; matching dirs are skipped.
/// `include` — optional allow-list. When set, include entries are treated as explicit
/// scoped roots (relative to `root`), and can point to arbitrarily nested directories —
/// not just immediate subdirs of `root`. Each include entry becomes a separate sub-project.
pub fn find_sub_projects(
    root: &Path,
    exclude: Option<&ignore::gitignore::Gitignore>,
    include: Option<&[String]>,
) -> Vec<(PathBuf, ProjectType)> {
    // When include is explicitly set, honor it literally: each entry is a scoped root.
    // This allows deep paths like "smart_devices/tools/burn_data" instead of being forced
    // to top-level subdirs only.
    if let Some(inc) = include {
        let mut result: Vec<(PathBuf, ProjectType)> = Vec::new();
        for entry in inc {
            let path = root.join(entry);
            if !path.is_dir() {
                continue;
            }
            let pt = detect_project_type(&path);
            result.push((path, pt));
        }
        result.sort_by(|a, b| a.0.cmp(&b.0));
        return result;
    }

    let mut marked = Vec::new();
    let mut all_dirs = Vec::new();
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return marked,
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // Skip hidden and hard-coded excluded dirs
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with('.') || EXCLUDED_DIRS.contains(&name) {
                continue;
            }
        }
        // Skip dirs matching config exclude patterns
        if let Some(m) = exclude {
            if m.matched(&path, true).is_ignore() {
                continue;
            }
        }
        let pt = detect_project_type(&path);
        let has_marker = pt != ProjectType::Unknown || has_build_marker(&path);
        if has_marker {
            marked.push((path.clone(), pt));
        }
        all_dirs.push((path, pt));
    }
    // If 2+ subdirs have markers → monorepo, index ALL subdirs
    let mut result = if marked.len() >= 2 { all_dirs } else { marked };
    result.sort_by(|a, b| a.0.cmp(&b.0));
    result
}

/// Check if directory has any build system marker (for monorepo sub-project detection)
fn has_build_marker(path: &Path) -> bool {
    path.join("ya.make").exists()
        || path.join("Makefile").exists()
        || path.join("BUILD").exists()
        || path.join("BUILD.bazel").exists()
        || path.join("CMakeLists.txt").exists()
}

/// Detect project type by looking for marker files
pub fn detect_project_type(root: &Path) -> ProjectType {
    let has_gradle = root.join("settings.gradle.kts").exists()
        || root.join("settings.gradle").exists()
        || root.join("build.gradle.kts").exists()
        || root.join("build.gradle").exists()
        || root.join("pom.xml").exists();

    let has_swift = SWIFT_ROOT_MARKERS.iter().any(|m| root.join(m).exists())
        || fs::read_dir(root)
            .map(|entries| {
                entries.filter_map(|e| e.ok()).any(|e| {
                    e.path()
                        .extension()
                        .map(|ext| ext == "xcodeproj")
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);

    // Also check subdirectories for Package.swift (SPM structure)
    let has_swift = has_swift || {
        fs::read_dir(root)
            .map(|entries| {
                entries.filter_map(|e| e.ok()).any(|e| {
                    let path = e.path();
                    path.is_dir() && path.join("Package.swift").exists()
                })
            })
            .unwrap_or(false)
    };

    // Perl project detection: Makefile.PL, Build.PL, or .pm files in root
    let has_perl = root.join("Makefile.PL").exists()
        || root.join("Build.PL").exists()
        || root.join("cpanfile").exists()
        || fs::read_dir(root)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .any(|e| e.path().extension().map(|ext| ext == "pm").unwrap_or(false))
            })
            .unwrap_or(false);

    // Frontend (JS/TS) project detection
    let has_frontend = root.join("package.json").exists();

    // Python project detection
    let has_python = PYTHON_STACK_MARKER_NAMES
        .iter()
        .any(|name| root.join(name).exists());

    // Go project detection
    let has_go = root.join("go.mod").exists();

    // Rust project detection
    let has_rust = root.join("Cargo.toml").exists();

    // Bazel project detection
    let has_bazel = root.join("WORKSPACE").exists()
        || root.join("WORKSPACE.bazel").exists()
        || root.join("MODULE.bazel").exists();

    // 1C:Enterprise (BSL) project detection
    let has_bsl = root.join("src/Configuration/Configuration.mdo").exists()
        || root.join("Configuration/Configuration.mdo").exists()
        || root.join("Configuration.xml").exists()
        || root.join("ConfigDumpInfo.xml").exists()
        || root.join("packagedef").exists()
        || fs::read_dir(root)
            .map(|entries| {
                entries.filter_map(|e| e.ok()).any(|e| {
                    e.path()
                        .extension()
                        .map(|ext| ext == "bsl" || ext == "os")
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);

    // C# project detection
    let has_csharp = root.join("Directory.Build.props").exists()
        || fs::read_dir(root)
            .map(|entries| {
                entries.filter_map(|e| e.ok()).any(|e| {
                    e.path()
                        .extension()
                        .map(|ext| ext == "sln" || ext == "csproj")
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);

    // C++ project detection (CMakeLists.txt without other markers, or ya.make with C/C++ files)
    let has_cpp = root.join("CMakeLists.txt").exists()
        || (root.join("Makefile").exists() && !has_perl)
        || (root.join("ya.make").exists() && !has_gradle && !has_python && !has_go && !has_rust);

    // Dart/Flutter project detection
    let has_dart = root.join("pubspec.yaml").exists();

    // PHP project detection
    let has_php = root.join("composer.json").exists();

    // Ruby project detection
    let has_ruby = root.join("Gemfile").exists()
        || fs::read_dir(root)
            .map(|entries| {
                entries.filter_map(|e| e.ok()).any(|e| {
                    e.path()
                        .extension()
                        .map(|ext| ext == "gemspec")
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);

    // Scala project detection
    let has_scala = root.join("build.sbt").exists();

    // Matlab project detection: look for startup.m, pathdef.m, + package dirs,
    // or .m files containing classdef/function keywords (not ObjC markers)
    let has_matlab = root.join("startup.m").exists()
        || root.join("pathdef.m").exists()
        || fs::read_dir(root)
            .map(|entries| {
                entries.filter_map(|e| e.ok()).any(|e| {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    // + prefix directories are Matlab package directories
                    name.starts_with('+') && e.path().is_dir()
                })
            })
            .unwrap_or(false)
        || {
            // Sample a .m file to check for Matlab keywords
            fs::read_dir(root)
                .map(|entries| {
                    entries
                        .filter_map(|e| e.ok())
                        .filter(|e| e.path().extension().map(|ext| ext == "m").unwrap_or(false))
                        .take(3)
                        .any(|e| {
                            fs::read_to_string(e.path())
                                .map(|content| {
                                    let trimmed = content.trim_start();
                                    trimmed.starts_with("classdef")
                                        || trimmed.starts_with("function")
                                        || trimmed.starts_with('%')
                                })
                                .unwrap_or(false)
                        })
                })
                .unwrap_or(false)
        };

    // Zig project detection: build.zig (primary) or build.zig.zon (package manifest)
    let has_zig = root.join("build.zig").exists() || root.join("build.zig.zon").exists();

    // SQL project detection: no canonical build-system marker, so fall back to a
    // .sql file in root (migrations/, schemas/, query dumps).
    let has_sql = fs::read_dir(root)
        .map(|entries| {
            entries.filter_map(|e| e.ok()).any(|e| {
                e.path()
                    .extension()
                    .map(|ext| ext == "sql")
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);

    // Count how many platforms are detected
    let count = [
        has_gradle,
        has_swift,
        has_perl,
        has_frontend,
        has_python,
        has_go,
        has_rust,
        has_bazel,
        has_bsl,
        has_csharp,
        has_cpp,
        has_dart,
        has_php,
        has_ruby,
        has_scala,
        has_matlab,
        has_zig,
        has_sql,
    ]
    .iter()
    .filter(|&&x| x)
    .count();

    if count > 1 {
        ProjectType::Mixed
    } else if has_gradle {
        ProjectType::Android
    } else if has_swift {
        ProjectType::IOS
    } else if has_perl {
        ProjectType::Perl
    } else if has_frontend {
        ProjectType::Frontend
    } else if has_python {
        ProjectType::Python
    } else if has_go {
        ProjectType::Go
    } else if has_rust {
        ProjectType::Rust
    } else if has_bazel {
        ProjectType::Bazel
    } else if has_bsl {
        ProjectType::Bsl
    } else if has_csharp {
        ProjectType::CSharp
    } else if has_dart {
        ProjectType::Dart
    } else if has_cpp {
        ProjectType::Cpp
    } else if has_php {
        ProjectType::PHP
    } else if has_ruby {
        ProjectType::Ruby
    } else if has_scala {
        ProjectType::Scala
    } else if has_matlab {
        ProjectType::Matlab
    } else if has_zig {
        ProjectType::Zig
    } else if has_sql {
        ProjectType::Sql
    } else {
        ProjectType::Unknown
    }
}

/// One stack detected in the project root by marker files.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DetectedStack {
    /// Short id: "android", "ios", "kmp", "web", "rust", ...
    pub kind: String,
    /// Human-readable label suitable for CLI output.
    pub label: String,
    /// Specific marker files that triggered the detection (relative to root).
    pub markers: Vec<String>,
}

/// Result of `detect_stacks()`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StackDetection {
    pub stacks: Vec<DetectedStack>,
    /// Kotlin Multiplatform: Kotlin plugin + commonMain/<platform>Main source sets.
    pub is_kmp: bool,
    /// True when more than one independent stack is present and it is not a KMP repo.
    pub is_polyglot: bool,
    /// True when filesystem or Gradle-file inspection reached a resource limit.
    /// Detected stacks are still valid, but the list may be incomplete.
    pub scan_truncated: bool,
}

const STACK_SCAN_MAX_DEPTH: usize = 8;
const STACK_SCAN_MAX_ENTRIES: usize = 20_000;
const STACK_MARKERS_PER_KIND: usize = 32;
const STACK_GRADLE_MAX_FILES: usize = 64;
const STACK_GRADLE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// A build marker under a test or fixture directory describes the sample
/// project a test indexes, not the repository: `tests/fixtures/java/pom.xml`
/// made this Rust repository an Android project.
const STACK_FIXTURE_DIR_SEGMENTS: &[&str] = &[
    "test",
    "tests",
    "__tests__",
    "fixtures",
    "__fixtures__",
    "test-fixtures",
    "testdata",
];

fn is_under_fixture_dir(relative: &str) -> bool {
    let mut segments: Vec<&str> = relative.split('/').collect();
    segments.pop();
    segments
        .iter()
        .any(|segment| STACK_FIXTURE_DIR_SEGMENTS.contains(segment))
}

/// Python manifests that mark a Python project wherever they appear, so they
/// also make a subdirectory a sub-project in [`detect_project_type`].
const PYTHON_STACK_MARKER_NAMES: &[&str] = &[
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "Pipfile",
    "Pipfile.lock",
    "poetry.lock",
];

/// Python markers counted only at the project root. pip-tools / uv projects
/// often ship nothing else, but nested copies are routinely tooling for a
/// non-Python project (`docs/requirements.txt` for a docs build, a `tox.ini`
/// next to helper scripts) and must not turn it into a polyglot one.
/// `.python-version` is left out: node-gyp and pre-commit setups pin it in
/// projects that contain no Python code.
const PYTHON_ROOT_STACK_MARKER_NAMES: &[&str] =
    &["requirements.txt", "requirements.in", "pytest.ini", "tox.ini"];

const ROOT_STACK_MARKER_NAMES: &[&str] = &[
    "settings.gradle.kts",
    "settings.gradle",
    "build.gradle.kts",
    "build.gradle",
    "libs.versions.toml",
    "pom.xml",
    "Package.swift",
    "Project.swift",
    "Workspace.swift",
    "Tuist.swift",
    "Podfile",
    "package.json",
    "tsconfig.json",
    "vite.config.ts",
    "vite.config.js",
    "next.config.js",
    "next.config.mjs",
    "nuxt.config.ts",
    "angular.json",
    "Cargo.toml",
    "Directory.Build.props",
    "Gemfile",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "requirements.in",
    "Pipfile",
    "Pipfile.lock",
    "poetry.lock",
    "pytest.ini",
    "tox.ini",
    "go.mod",
    "pubspec.yaml",
    "composer.json",
    "build.sbt",
    "build.zig",
    "build.zig.zon",
    "CMakeLists.txt",
    "Makefile.PL",
    "Build.PL",
    "cpanfile",
];

#[derive(Debug)]
struct StackScanEntry {
    path: PathBuf,
    relative: String,
    is_dir: bool,
}

#[derive(Debug)]
struct StackMarkerScan {
    entries: Vec<StackScanEntry>,
    truncated: bool,
}

#[derive(Debug, Clone, Copy)]
struct StackScanLimits {
    max_depth: usize,
    max_entries: usize,
    max_gradle_files: usize,
    max_gradle_bytes: usize,
}

impl Default for StackScanLimits {
    fn default() -> Self {
        Self {
            max_depth: STACK_SCAN_MAX_DEPTH,
            max_entries: STACK_SCAN_MAX_ENTRIES,
            max_gradle_files: STACK_GRADLE_MAX_FILES,
            max_gradle_bytes: STACK_GRADLE_MAX_BYTES,
        }
    }
}

/// Collect the small amount of filesystem metadata needed by stack detection
/// in one bounded traversal. Sorting the walk makes both the entry budget and
/// the reported marker order deterministic across filesystems.
fn scan_stack_markers(root: &Path, limits: StackScanLimits) -> StackMarkerScan {
    use ignore::WalkBuilder;

    // Preserve root-only detection even when a very large, lexically earlier
    // subtree consumes the recursive entry budget.
    let mut entries: Vec<StackScanEntry> = ROOT_STACK_MARKER_NAMES
        .iter()
        .filter_map(|name| {
            let path = root.join(name);
            path.is_file().then(|| StackScanEntry {
                path,
                relative: (*name).to_string(),
                is_dir: false,
            })
        })
        .collect();
    let mut seen: std::collections::HashSet<String> =
        entries.iter().map(|entry| entry.relative.clone()).collect();

    let use_git_ignore = has_git_repo(root);
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true)
        .follow_links(false)
        .max_depth(Some(limits.max_depth))
        .git_ignore(use_git_ignore)
        .git_global(use_git_ignore)
        .git_exclude(use_git_ignore)
        .filter_entry(|entry| !is_excluded_dir(entry));

    // Do not sort the walker itself: ignore's sorted walk must enumerate and
    // buffer a whole directory before yielding its first child. Take at most
    // `cap + 1` raw results, then sort only that bounded sample.
    let mut raw_items = 0usize;
    let mut walked: Vec<(StackScanEntry, usize)> = builder
        .build()
        .skip(1)
        .take(limits.max_entries.saturating_add(1))
        .filter_map(|entry| {
            raw_items += 1;
            let entry = entry.ok()?;
            let depth = entry.depth();
            let is_dir = entry
                .file_type()
                .map(|file_type| file_type.is_dir())
                .unwrap_or(false);
            let path = entry.into_path();
            let relative = path
                .strip_prefix(root)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            Some((
                StackScanEntry {
                    path,
                    relative,
                    is_dir,
                },
                depth,
            ))
        })
        .collect();
    let entry_limit_reached = raw_items > limits.max_entries;
    walked.truncate(limits.max_entries);
    let depth_limit_reached = walked
        .iter()
        .any(|(entry, depth)| entry.is_dir && *depth == limits.max_depth);
    walked.sort_unstable_by(|left, right| left.0.relative.cmp(&right.0.relative));
    entries.extend(
        walked
            .into_iter()
            .map(|(entry, _)| entry)
            .filter(|entry| !is_under_fixture_dir(&entry.relative))
            .filter(|entry| seen.insert(entry.relative.clone())),
    );

    StackMarkerScan {
        entries,
        truncated: entry_limit_reached || depth_limit_reached,
    }
}

fn collect_markers(scan: &[StackScanEntry], candidates: &[&str]) -> Vec<String> {
    let mut markers = Vec::new();
    for candidate in candidates {
        markers.extend(
            scan.iter()
                .filter(|entry| {
                    !entry.is_dir
                        && entry.path.file_name().and_then(|name| name.to_str()) == Some(*candidate)
                })
                .map(|entry| entry.relative.clone())
                .take(STACK_MARKERS_PER_KIND.saturating_sub(markers.len())),
        );
        if markers.len() == STACK_MARKERS_PER_KIND {
            break;
        }
    }
    markers
}

fn collect_ext_markers(scan: &[StackScanEntry], ext: &str, limit: usize) -> Vec<String> {
    scan.iter()
        .filter(|entry| {
            entry.path.extension().and_then(|value| value.to_str()) == Some(ext)
                && (entry.is_dir || entry.path.is_file())
        })
        .map(|entry| entry.relative.clone())
        .take(limit)
        .collect()
}

fn has_kmp_markers(
    root: &Path,
    scan: &[StackScanEntry],
    limits: StackScanLimits,
) -> (bool, Vec<String>, bool) {
    use std::io::Read;

    // KMP requires two independent signals:
    //   * a Kotlin multiplatform source set directory (commonMain / *Main),
    //   * a Gradle plugin reference (`kotlin("multiplatform")` or
    //     `org.jetbrains.kotlin.multiplatform`).
    // Either alone is too weak — non-KMP Android repos sometimes have stray
    // `commonMain` folders, and some Gradle catalogs declare the plugin without
    // applying it.
    let kmp_source_sets = [
        "commonMain",
        "commonTest",
        "androidMain",
        "iosMain",
        "iosArm64Main",
        "iosSimulatorArm64Main",
        "iosX64Main",
        "jsMain",
        "wasmJsMain",
        "jvmMain",
        "nativeMain",
    ];

    let mut files_read = 0usize;
    let mut bytes_read = 0usize;
    let mut budget_truncated = false;
    for plugin in scan.iter().filter(|entry| {
        !entry.is_dir
            && matches!(
                entry.path.file_name().and_then(|name| name.to_str()),
                Some("build.gradle.kts" | "build.gradle")
            )
    }) {
        if files_read == limits.max_gradle_files {
            budget_truncated = true;
            break;
        }
        let Ok(metadata) = fs::metadata(&plugin.path) else {
            continue;
        };
        if metadata.len() > max_file_size_bytes() {
            budget_truncated = true;
            continue;
        }
        let Ok(file_size) = usize::try_from(metadata.len()) else {
            budget_truncated = true;
            continue;
        };
        if file_size > limits.max_gradle_bytes.saturating_sub(bytes_read) {
            budget_truncated = true;
            break;
        }

        let Ok(file) = fs::File::open(&plugin.path) else {
            continue;
        };
        let mut content = Vec::with_capacity(file_size);
        let Ok(read) = file.take(file_size as u64).read_to_end(&mut content) else {
            continue;
        };
        files_read += 1;
        bytes_read = bytes_read.saturating_add(read);
        let content = String::from_utf8_lossy(&content);
        if !content.contains("kotlin(\"multiplatform\")")
            && !content.contains("org.jetbrains.kotlin.multiplatform")
        {
            continue;
        }

        let Some(module_dir) = plugin.path.parent() else {
            continue;
        };
        let source_marker = scan.iter().find(|entry| {
            if !entry.is_dir {
                return false;
            }
            let Ok(relative_to_module) = entry.path.strip_prefix(module_dir) else {
                return false;
            };
            let components: Vec<&str> = relative_to_module
                .components()
                .filter_map(|component| component.as_os_str().to_str())
                .collect();
            match components.as_slice() {
                [source_set] => kmp_source_sets.contains(source_set),
                ["src", source_set] => kmp_source_sets.contains(source_set),
                _ => false,
            }
        });

        if let Some(source_marker) = source_marker {
            let plugin_marker = plugin
                .path
                .strip_prefix(root)
                .unwrap_or(&plugin.path)
                .to_string_lossy()
                .replace('\\', "/");
            return (
                true,
                vec![source_marker.relative.clone(), plugin_marker],
                budget_truncated,
            );
        }
    }

    (false, Vec::new(), budget_truncated)
}

/// Detect every stack present in `root` by inspecting marker files.
///
/// Unlike `detect_project_type` (which collapses multiple stacks to
/// `ProjectType::Mixed`), this returns the full list with the specific
/// marker files that triggered each detection. The smart `initialize`
/// command consumes this to compose Android+iOS rules for KMP repos and
/// per-stack rules for polyglot monorepos.
pub fn detect_stacks(root: &Path) -> StackDetection {
    detect_stacks_with_limits(root, StackScanLimits::default(), true)
}

/// Metadata key holding [`project_label`] as of the last full rebuild of the
/// primary root; the stack scan takes seconds on a large tree, too long for
/// `stats`.
pub const PROJECT_LABEL_KEY: &str = "project_label";

/// Record [`project_label`] of the primary `root` for `stats` and `map`.
/// Called by `rebuild` for the primary root only, never for an extra root
/// or subtree indexed into the same database.
pub fn record_project_label(conn: &Connection, root: &Path) -> Result<()> {
    db::set_metadata_value(conn, PROJECT_LABEL_KEY, &project_label(root))
}

/// What `stats` and `map` call the project: the stacks [`detect_stacks`]
/// finds, joined (`Ruby + Web (TypeScript/JavaScript)`), or the
/// [`detect_project_type`] label when no stack marker is present.
pub fn project_label(root: &Path) -> String {
    let detection = detect_stacks_with_limits(root, StackScanLimits::default(), false);
    if detection.stacks.is_empty() {
        return detect_project_type(root).as_str().to_string();
    }
    detection
        .stacks
        .iter()
        .map(|stack| stack.label.as_str())
        .collect::<Vec<_>>()
        .join(" + ")
}

fn detect_stacks_with_limits(
    root: &Path,
    limits: StackScanLimits,
    emit_diagnostic: bool,
) -> StackDetection {
    let mut stacks: Vec<DetectedStack> = Vec::new();
    let scan = scan_stack_markers(root, limits);
    let entries = &scan.entries;

    let android_markers = collect_markers(
        entries,
        &[
            "settings.gradle.kts",
            "settings.gradle",
            "build.gradle.kts",
            "build.gradle",
            "libs.versions.toml",
            "pom.xml",
        ],
    );
    if !android_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "android".to_string(),
            label: "Android (Kotlin/Java/JVM)".to_string(),
            markers: android_markers,
        });
    }

    let mut ios_markers = collect_markers(
        entries,
        &["Package.swift", "Project.swift", "Workspace.swift", "Tuist.swift", "Podfile"],
    );
    ios_markers.extend(collect_ext_markers(entries, "xcodeproj", 3));
    ios_markers.extend(collect_ext_markers(entries, "xcworkspace", 3));
    if !ios_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "ios".to_string(),
            label: "iOS (Swift/ObjC)".to_string(),
            markers: ios_markers,
        });
    }

    let (kmp_found, kmp_markers, gradle_scan_truncated) = has_kmp_markers(root, entries, limits);
    if kmp_found {
        stacks.push(DetectedStack {
            kind: "kmp".to_string(),
            label: "Kotlin Multiplatform".to_string(),
            markers: kmp_markers,
        });
    }

    let web_markers = collect_markers(
        entries,
        &[
            "package.json",
            "tsconfig.json",
            "vite.config.ts",
            "vite.config.js",
            "next.config.js",
            "next.config.mjs",
            "nuxt.config.ts",
            "angular.json",
        ],
    );
    if !web_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "web".to_string(),
            label: "Web (TypeScript/JavaScript)".to_string(),
            markers: web_markers,
        });
    }

    let rust_markers = collect_markers(entries, &["Cargo.toml"]);
    if !rust_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "rust".to_string(),
            label: "Rust".to_string(),
            markers: rust_markers,
        });
    }

    let mut csharp_markers = collect_markers(entries, &["Directory.Build.props"]);
    csharp_markers.extend(collect_ext_markers(entries, "sln", 3));
    csharp_markers.extend(collect_ext_markers(entries, "csproj", 3));
    if !csharp_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "csharp".to_string(),
            label: "C# / .NET".to_string(),
            markers: csharp_markers,
        });
    }

    let mut ruby_markers = collect_markers(entries, &["Gemfile"]);
    ruby_markers.extend(collect_ext_markers(entries, "gemspec", 3));
    if !ruby_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "ruby".to_string(),
            label: "Ruby".to_string(),
            markers: ruby_markers,
        });
    }

    let mut python_markers = collect_markers(entries, PYTHON_STACK_MARKER_NAMES);
    let root_entries: Vec<&StackScanEntry> = entries
        .iter()
        .filter(|entry| !entry.relative.contains('/'))
        .collect();
    for name in PYTHON_ROOT_STACK_MARKER_NAMES {
        if python_markers.len() >= STACK_MARKERS_PER_KIND {
            break;
        }
        if root_entries
            .iter()
            .any(|entry| !entry.is_dir && entry.relative == *name)
        {
            python_markers.push((*name).to_string());
        }
    }
    if !python_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "python".to_string(),
            label: "Python".to_string(),
            markers: python_markers,
        });
    }

    let go_markers = collect_markers(entries, &["go.mod"]);
    if !go_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "go".to_string(),
            label: "Go".to_string(),
            markers: go_markers,
        });
    }

    let dart_markers = collect_markers(entries, &["pubspec.yaml"]);
    if !dart_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "dart".to_string(),
            label: "Dart / Flutter".to_string(),
            markers: dart_markers,
        });
    }

    let php_markers = collect_markers(entries, &["composer.json"]);
    if !php_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "php".to_string(),
            label: "PHP".to_string(),
            markers: php_markers,
        });
    }

    let scala_markers = collect_markers(entries, &["build.sbt"]);
    if !scala_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "scala".to_string(),
            label: "Scala".to_string(),
            markers: scala_markers,
        });
    }

    let zig_markers = collect_markers(entries, &["build.zig", "build.zig.zon"]);
    if !zig_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "zig".to_string(),
            label: "Zig".to_string(),
            markers: zig_markers,
        });
    }

    let cpp_markers = collect_markers(entries, &["CMakeLists.txt"]);
    if !cpp_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "cpp".to_string(),
            label: "C / C++".to_string(),
            markers: cpp_markers,
        });
    }

    let mut perl_markers = collect_markers(entries, &["Makefile.PL", "Build.PL", "cpanfile"]);
    if !collect_ext_markers(entries, "pm", 1).is_empty() {
        perl_markers.push("*.pm".to_string());
    }
    if !perl_markers.is_empty() {
        stacks.push(DetectedStack {
            kind: "perl".to_string(),
            label: "Perl".to_string(),
            markers: perl_markers,
        });
    }

    let is_kmp = stacks.iter().any(|s| s.kind == "kmp");
    // Distinct top-level stacks excluding KMP itself: android+ios pair under KMP
    // does NOT count as polyglot.
    let distinct_primary = stacks
        .iter()
        .filter(|s| {
            if is_kmp {
                // KMP repos legitimately have android+ios+kmp markers.
                !matches!(s.kind.as_str(), "android" | "ios" | "kmp")
            } else {
                true
            }
        })
        .count();
    let is_polyglot = if is_kmp {
        distinct_primary >= 1 // KMP + at least one extra stack
    } else {
        stacks.len() >= 2
    };

    let scan_truncated = scan.truncated || gradle_scan_truncated;
    if scan_truncated && emit_diagnostic {
        eprintln!(
            "Warning: stack detection reached its scan budget; detected stacks may be incomplete"
        );
    }

    StackDetection {
        stacks,
        is_kmp,
        is_polyglot,
        scan_truncated,
    }
}

/// Parsed file data for parallel processing
struct ParsedFile {
    rel_path: String,
    root_path: String,
    mtime: i64,
    size: i64,
    symbols: Vec<ParsedSymbol>,
    qualified_names: HashMap<(String, usize, String), String>,
    refs: Vec<ParsedRef>,
    /// [`content_words`] of the text, when it was read.
    words: Option<String>,
}

/// Whether `c` belongs to a word for [`content_words`] and
/// [`literal_word_runs`]. Both sides must split text the same way.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The distinct maximal runs of word characters in `content`, sorted and
/// joined by `\n`.
///
/// Every occurrence of a literal lies in the text, so each of the literal's
/// own word runs lies inside one of these words. A file whose words hold no
/// word containing some run of the literal cannot contain the literal, and a
/// grep for it can skip the file without opening it.
pub fn content_words(content: &str) -> String {
    let mut words: Vec<&str> = content
        .split(|c: char| !is_word_char(c))
        .filter(|word| !word.is_empty())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    words.sort_unstable();
    words.join("\n")
}

/// The maximal runs of word characters in `literal`, the pieces
/// [`content_words`] can vouch for.
pub fn literal_word_runs(literal: &str) -> Vec<String> {
    literal
        .split(|c: char| !is_word_char(c))
        .filter(|run| !run.is_empty())
        .map(str::to_string)
        .collect()
}

// keep following links to individual files without walking linked directories
fn is_source_file(entry: &ignore::DirEntry) -> bool {
    entry.file_type().is_some_and(|ty| {
        // a failed stat must reach the parser, or update would delete the old row
        ty.is_file()
            || (ty.is_symlink() && fs::metadata(entry.path()).map_or(true, |m| m.is_file()))
    })
}

#[derive(Default)]
struct ParseDiagnostics {
    binary: AtomicUsize,
    failures: Mutex<(usize, Option<String>)>,
}

impl ParseDiagnostics {
    // only classify bytes after a successful read and failed UTF-8 decoding
    // invalid text alone must still surface as a failure and be retried
    fn read_source(&self, path: &Path, size: i64) -> Result<Option<String>> {
        if size as u64 > max_file_size_bytes() {
            return Ok(None);
        }
        let bytes = fs::read(path)?;
        match String::from_utf8(bytes) {
            Ok(text) => Ok(Some(text)),
            Err(error) => {
                let bytes = error.as_bytes();
                // a single stray control (e.g. DOS EOF) can occur in legacy text
                let controls = bytes
                    .iter()
                    .filter(|b| b.is_ascii_control() && !b.is_ascii_whitespace())
                    .count();
                let binary = bytes.contains(&0) || (controls >= 2 && controls * 20 >= bytes.len());
                // MPEG transport streams share the TypeScript extension
                let transport_stream = path.extension().is_some_and(|ext| ext == "ts")
                    && bytes.len() >= 3 * 188
                    && bytes.len().is_multiple_of(188)
                    && bytes.iter().step_by(188).all(|&sync| sync == 0x47);
                if !binary && !transport_stream {
                    return Err(error.utf8_error().into());
                }
                self.binary.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
        }
    }

    fn capture<T>(&self, path: &Path, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                let mut failures = self.failures.lock().unwrap();
                failures.0 += 1;
                failures
                    .1
                    .get_or_insert_with(|| format!("{path:?}: {error:#}"));
                None
            }
        }
    }

    fn report(self, progress: bool) {
        let binary = self.binary.into_inner();
        if progress && binary > 0 {
            eprintln!("Recorded metadata only for {binary} binary file(s)");
        }
        let (count, example) = self.failures.into_inner().unwrap();
        if let Some(example) = example {
            eprintln!("Warning: failed to index {count} file(s), e.g. {example}");
        }
    }
}

/// File scheduled by incremental update.
enum PendingUpdateFile {
    Regular {
        root: PathBuf,
        root_key: String,
        path: PathBuf,
    },
    NodeModulesDts {
        path: PathBuf,
        rel_path: String,
        root_path: String,
    },
}

/// Parse a single file without DB access (thread-safe). `None` for a
/// minified file, which stays out of the index altogether.
#[cfg(test)]
fn parse_file(root: &Path, file_path: &Path) -> Result<Option<ParsedFile>> {
    parse_file_keyed(
        root,
        &db::normalize_root_for_storage(root),
        file_path,
        &ParseDiagnostics::default(),
    )
}

/// [`parse_file`] with the storage key of `root` computed by the caller.
/// The key costs a thread and a `realpath` per call, which a walk over tens
/// of thousands of files must not pay per file.
fn parse_file_keyed(
    root: &Path,
    root_key: &str,
    file_path: &Path,
    diagnostics: &ParseDiagnostics,
) -> Result<Option<ParsedFile>> {
    if minified::skip_by_name(file_path) {
        return Ok(None);
    }
    let metadata = fs::metadata(file_path)?;
    let modified = metadata
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)?;
    let mtime = modified.as_secs() as i64;
    let size = metadata.len() as i64;
    let root_path = root_key.to_string();

    let rel_path = file_path
        .strip_prefix(root)
        .unwrap_or(file_path)
        .to_string_lossy()
        .to_string();

    // track oversized and binary files by metadata so updates notice replacements
    // without parsing unchanged data or keeping symbols from a previous version
    let Some(content) = diagnostics.read_source(file_path, size)? else {
        if minified::skip(file_path, None) {
            return Ok(None);
        }
        return Ok(Some(ParsedFile {
            rel_path,
            root_path,
            mtime: metadata_only_mtime(modified),
            size,
            symbols: vec![],
            qualified_names: HashMap::new(),
            refs: vec![],
            words: None,
        }));
    };
    if minified::skip(file_path, Some(content.as_bytes())) {
        return Ok(None);
    }
    let words = Some(content_words(&content));

    // Detect file type by extension, with content-based sniffing for .m files
    let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let file_type = match if ext == "m" {
        Some(parsers::FileType::detect_m_file_type(&content))
    } else {
        parsers::FileType::from_extension(ext)
    } {
        Some(ft) => ft,
        None => {
            return Ok(Some(ParsedFile {
                rel_path,
                root_path,
                mtime,
                size,
                symbols: vec![],
                qualified_names: HashMap::new(),
                refs: vec![],
                words,
            }));
        }
    };

    let (mut symbols, refs) = parsers::parse_file_symbols(&content, file_type)?;
    let mut qualified_names = HashMap::new();

    if file_type == parsers::FileType::Cpp {
        qualified_names = parsers::treesitter::cpp::collect_qualified_names(&content)?;
    }

    if file_type == parsers::FileType::TypeScript {
        parsers::treesitter::typescript::name_default_export(&mut symbols, &rel_path);
    }

    // BSL (1C:Enterprise) — module names are encoded in directory structure,
    // not in file content. Extract module name from path and emit synthetic symbol.
    if file_type == parsers::FileType::Bsl {
        if let Some(module_name) = parsers::treesitter::bsl::extract_bsl_module_name(&rel_path) {
            symbols.push(parsers::ParsedSymbol {
                name: module_name,
                kind: crate::db::SymbolKind::Package,
                line: 1,
                signature: format!("module {}", rel_path),
                parents: vec![],
                end_line: Some(content.lines().count().max(1)),
            });
        }
    }

    // Vue/Svelte single-file components export an anonymous `export default {}`,
    // so the component itself has no named symbol — its identity is the file
    // name (e.g. NavBar.vue → component `NavBar`). Emit a synthetic symbol so
    // the component is discoverable by name (search/explore/go-to), in addition
    // to the script-block symbols the parser already extracts.
    if matches!(
        file_type,
        parsers::FileType::Vue | parsers::FileType::Svelte
    ) {
        if let Some(stem) = Path::new(&rel_path).file_stem().and_then(|s| s.to_str()) {
            if !symbols.iter().any(|s| s.name == stem && s.line == 1) {
                symbols.push(parsers::ParsedSymbol {
                    name: stem.to_string(),
                    kind: crate::db::SymbolKind::Class,
                    line: 1,
                    signature: format!("component {}", stem),
                    parents: vec![],
                    end_line: None,
                });
            }
        }
    }

    Ok(Some(ParsedFile {
        rel_path,
        root_path,
        mtime,
        size,
        symbols,
        qualified_names,
        refs,
        words,
    }))
}

/// Directories to always exclude from indexing (regardless of .gitignore).
/// Keep this list to generated caches/build outputs only; ordinary dependency
/// or source directories can be excluded via .gitignore or .ast-index.yaml.
const EXCLUDED_DIRS: &[&str] = &[
    "node_modules",
    "__pycache__",
    ".build",
    "build",
    "dist",
    "target",
    ".gradle",
    ".idea",
    "Pods",
    "DerivedData",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    ".tox",
    "coverage",
    ".cache",
    // Build system outputs
    "out",
    "bazel-out",
    "bazel-bin",
    "bazel-genfiles",
    "bazel-testlogs",
    "buck-out",
    "_build",
    // IDE / tooling
    ".metals",
    ".bsp",
    ".dart_tool",
    // Temp / generated
    "tmp",
    "temp",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    // Other
    "_site",
    ".turbo",
    ".parcel-cache",
];

/// Check if root has a .git directory/file (false for arc/FUSE mounts)
pub fn has_git_repo(root: &Path) -> bool {
    root.join(".git").exists()
}

/// Find Arc repository root (Yandex Arcadia monorepo).
/// Searches up from root looking for .arc/HEAD, stops at $HOME.
/// Returns the arc repo root path if found.
pub fn find_arc_root(root: &Path) -> Option<PathBuf> {
    let home = dirs::home_dir();
    let mut current = Some(root.to_path_buf());
    while let Some(dir) = current {
        if dir.join(".arc").join("HEAD").exists() {
            return Some(dir);
        }
        // Stop at $HOME to avoid confusing ~/.arc (client storage) with repo marker
        if home.as_ref().map(|h| h == &dir).unwrap_or(false) {
            break;
        }
        current = dir.parent().map(|p| p.to_path_buf());
    }
    None
}

/// Check if root is inside an Arc repository
pub fn has_arc_repo(root: &Path) -> bool {
    find_arc_root(root).is_some()
}

/// Quickly count source files in a directory, stopping at `limit`.
/// Returns the count (capped at `limit`) — avoids full traversal for large dirs.
/// Quick file count for auto-detection threshold.
/// Intentionally skips arc/gitignore checks — this is just a rough estimate,
/// and stat-ing .gitignore on every dir is too slow on FUSE mounts.
pub fn quick_file_count(root: &Path, no_ignore: bool, limit: usize) -> usize {
    use ignore::WalkBuilder;

    let use_git = has_git_repo(root) && !no_ignore;
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true)
        .follow_links(false)
        .max_depth(Some(50))
        .git_ignore(use_git)
        .git_exclude(use_git)
        .filter_entry(|entry| !is_excluded_dir(entry));
    // No arc ignore here — quick_file_count is just a rough estimate,
    // and add_custom_ignore_filename causes stat per directory (slow on FUSE)

    let mut count = 0;
    for entry in builder.build().filter_map(|e| e.ok()) {
        if let Some(ext) = entry.path().extension().and_then(|e| e.to_str()) {
            if parsers::is_supported_extension(ext) && is_source_file(&entry) {
                count += 1;
                if count >= limit {
                    return count;
                }
            }
        }
    }
    count
}

/// Check if a path component matches an excluded directory
pub fn is_excluded_dir(entry: &ignore::DirEntry) -> bool {
    if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
        return false;
    }
    if let Some(name) = entry.path().file_name().and_then(|n| n.to_str()) {
        EXCLUDED_DIRS.contains(&name)
    } else {
        false
    }
}

/// Fingerprint of the build files that define the module graph: their paths,
/// modification times and sizes. Perl `.pm` files are module files too, but
/// they are ordinary sources edited all the time; their packages are refreshed
/// by `rebuild`.
pub fn build_files_fingerprint(module_files: &[PathBuf]) -> String {
    use std::hash::{Hash, Hasher};
    let mut entries: Vec<(String, i64, u64)> = module_files
        .iter()
        .filter(|path| path.extension().is_none_or(|ext| ext != "pm"))
        .map(|path| {
            let metadata = fs::metadata(path).ok();
            let mtime = metadata
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64);
            (path.to_string_lossy().to_string(), mtime, metadata.map_or(0, |m| m.len()))
        })
        .collect();
    entries.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    entries.hash(&mut hasher);
    format!("{}:{:016x}", entries.len(), hasher.finish())
}

/// Module-related file names to collect during directory walk
fn is_module_file(name: &str) -> bool {
    name == "build.gradle"
        || name == "build.gradle.kts"
        || swift_manifest_kind(name).is_some()
        || name.ends_with(".pm")
        || name == "pom.xml"
        || name == "pyproject.toml"
        || name == "setup.py"
        || name == "setup.cfg"
        || name == "ya.make"
        || name.ends_with(".gemspec")
}

fn sample_parseable_files_without_ignore(walk_dir: &Path, limit: usize) -> Vec<PathBuf> {
    use ignore::WalkBuilder;

    let mut builder = WalkBuilder::new(walk_dir);
    builder
        .hidden(true)
        .follow_links(false)
        .max_depth(Some(50))
        .git_ignore(false)
        .git_exclude(false)
        .filter_entry(|entry| !is_excluded_dir(entry));

    let mut files = Vec::new();
    for entry in builder.build().filter_map(|e| e.ok()) {
        let path = entry.path();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if parsers::is_supported_extension(ext) && is_source_file(&entry) {
                files.push(path.to_path_buf());
                if files.len() >= limit {
                    break;
                }
            }
        }
    }
    files
}

/// Result of the filesystem walk in index_directory.
/// Collects all interesting paths in a single walk to avoid redundant traversals.
pub struct WalkResult {
    pub file_count: usize,
    pub module_files: Vec<PathBuf>,
    // iOS
    pub storyboard_files: Vec<PathBuf>, // .storyboard, .xib
    pub xcassets_dirs: Vec<PathBuf>,    // .xcassets directories
    // Android
    pub xml_layout_files: Vec<PathBuf>, // .xml in /res/(layout|menu|navigation)
    pub res_files: Vec<PathBuf>,        // all files under /res/
    /// True when the walker aborted because `AST_INDEX_MAX_FILES` was hit.
    /// The caller should surface a clear error with bypass instructions
    /// instead of pretending the partial result is complete.
    pub aborted_by_cap: bool,
}

#[derive(Clone, Copy)]
enum WriteMode {
    FreshRebuild,
    ReplaceExisting,
}

#[derive(Debug, Default)]
struct WalkErrorSummary {
    count: usize,
    samples: Vec<String>,
}

impl WalkErrorSummary {
    const MAX_SAMPLES: usize = 5;

    fn record(&mut self, err: ignore::Error) {
        self.record_message(err.to_string());
    }

    fn record_message(&mut self, message: String) {
        self.count += 1;
        if self.samples.len() < Self::MAX_SAMPLES {
            self.samples.push(message);
        }
    }

    fn finish(&self, walk_dir: &Path, source_files: usize, progress: bool, verbose: bool) {
        if self.count == 0 {
            return;
        }

        let should_log = progress || source_files == 0;
        if !should_log {
            return;
        }

        if source_files == 0 {
            eprintln!(
                "Warning: filesystem walk under {} hit {} error(s) and found 0 parseable files. The index may be incomplete.",
                walk_dir.display(),
                self.count
            );
        } else {
            eprintln!(
                "Warning: skipped {} filesystem entr{} due to walk errors while indexing {}",
                self.count,
                if self.count == 1 { "y" } else { "ies" },
                walk_dir.display()
            );
        }

        if verbose {
            for sample in &self.samples {
                eprintln!("[verbose] walk error: {}", sample);
            }
        } else if let Some(sample) = self.samples.first() {
            eprintln!("First walk error: {}", sample);
            eprintln!("Run with --verbose to show more walk errors.");
        }
    }

    fn merge_from(&mut self, other: Self) {
        self.count += other.count;
        let remaining = Self::MAX_SAMPLES.saturating_sub(self.samples.len());
        self.samples
            .extend(other.samples.into_iter().take(remaining));
    }
}

#[derive(Default)]
struct CollectedWalkData {
    files: Vec<PathBuf>,
    module_files: Vec<PathBuf>,
    storyboard_files: Vec<PathBuf>,
    xcassets_dirs: Vec<PathBuf>,
    xml_layout_files: Vec<PathBuf>,
    res_files: Vec<PathBuf>,
    walk_errors: WalkErrorSummary,
}

/// Canonical Android resource directory prefixes under `/res/`.
///
/// Used to (1) keep `res_files` Android-specific instead of grabbing any
/// `/res/` substring (a Python project's `assets/res/` would otherwise leak
/// in and falsely mark the tree as Android), and (2) narrow `xml_layout_files`
/// to actual layout/menu/navigation directories without matching `values-pl/
/// layout_attrs.xml`.
const ANDROID_RES_SUBDIRS: &[&str] = &[
    "values",
    "layout",
    "drawable",
    "menu",
    "navigation",
    "mipmap",
    "anim",
    "animator",
    "color",
    "font",
    "interpolator",
    "raw",
    "transition",
    "xml",
];

/// `path_str` is under one of `<name>` or `<name>-<qualifier>` subdirs of `/res/`.
fn android_res_subdir_match(path_str: &str, name: &str) -> bool {
    let needle_slash = format!("/res/{}/", name);
    let needle_dash = format!("/res/{}-", name);
    path_str.contains(&needle_slash) || path_str.contains(&needle_dash)
}

fn is_android_res_path(path_str: &str) -> bool {
    ANDROID_RES_SUBDIRS
        .iter()
        .any(|name| android_res_subdir_match(path_str, name))
}

fn is_android_layout_path(path_str: &str) -> bool {
    ["layout", "menu", "navigation"]
        .iter()
        .any(|name| android_res_subdir_match(path_str, name))
}

fn collect_walk_entry(data: &mut CollectedWalkData, entry: &ignore::DirEntry) {
    let path = entry.path();
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if is_module_file(name) {
            data.module_files.push(path.to_path_buf());
        }
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if parsers::is_supported_extension(ext) && is_source_file(entry) {
            data.files.push(path.to_path_buf());
        }
        if ext == "storyboard" || ext == "xib" {
            data.storyboard_files.push(path.to_path_buf());
        }
        if ext == "xcassets" && path.is_dir() {
            data.xcassets_dirs.push(path.to_path_buf());
        }
        let path_str = path.to_string_lossy();
        if is_android_res_path(&path_str) {
            data.res_files.push(path.to_path_buf());
            if ext == "xml" && is_android_layout_path(&path_str) {
                data.xml_layout_files.push(path.to_path_buf());
            }
        }
    }
}

struct ParallelWalkCollectorBuilder {
    shared: Arc<Mutex<CollectedWalkData>>,
    entries_seen: Arc<AtomicUsize>,
    verbose: bool,
    walk_start: std::time::Instant,
    max_files: usize,
    warn_threshold: usize,
    aborted: Arc<std::sync::atomic::AtomicBool>,
    warned: Arc<std::sync::atomic::AtomicBool>,
}

struct ParallelWalkCollector {
    shared: Arc<Mutex<CollectedWalkData>>,
    entries_seen: Arc<AtomicUsize>,
    verbose: bool,
    walk_start: std::time::Instant,
    max_files: usize,
    warn_threshold: usize,
    aborted: Arc<std::sync::atomic::AtomicBool>,
    warned: Arc<std::sync::atomic::AtomicBool>,
    local: CollectedWalkData,
}

impl<'s> ignore::ParallelVisitorBuilder<'s> for ParallelWalkCollectorBuilder {
    fn build(&mut self) -> Box<dyn ignore::ParallelVisitor + 's> {
        Box::new(ParallelWalkCollector {
            shared: self.shared.clone(),
            entries_seen: self.entries_seen.clone(),
            verbose: self.verbose,
            walk_start: self.walk_start,
            max_files: self.max_files,
            warn_threshold: self.warn_threshold,
            aborted: self.aborted.clone(),
            warned: self.warned.clone(),
            local: CollectedWalkData::default(),
        })
    }
}

fn emit_soft_warning(seen: usize, walk_start: std::time::Instant) {
    eprintln!(
        "[ast-index] warning: scanning a very large root ({}+ candidate files in {:?}). \
         Indexing will continue, but rebuild may take a while and consume substantial \
         memory. Consider scoping via .ast-index.yaml `include` or running from a deeper \
         subdirectory. The hard abort cap is AST_INDEX_MAX_FILES (default 2,000,000).",
        seen,
        walk_start.elapsed()
    );
}

impl ignore::ParallelVisitor for ParallelWalkCollector {
    fn visit(&mut self, entry: Result<ignore::DirEntry, ignore::Error>) -> ignore::WalkState {
        // Cooperative early-stop when another worker has tripped the cap.
        if self.max_files > 0 && self.aborted.load(std::sync::atomic::Ordering::Relaxed) {
            return ignore::WalkState::Quit;
        }
        match entry {
            Ok(entry) => {
                let seen = self.entries_seen.fetch_add(1, Ordering::Relaxed) + 1;
                if self.verbose && seen % 10000 == 0 {
                    eprintln!(
                        "[verbose] walk: {} entries scanned in {:?}...",
                        seen,
                        self.walk_start.elapsed()
                    );
                }
                if self.warn_threshold > 0
                    && seen > self.warn_threshold
                    && !self.warned.swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    emit_soft_warning(seen, self.walk_start);
                }
                if self.max_files > 0 && seen > self.max_files {
                    self.aborted
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    return ignore::WalkState::Quit;
                }
                collect_walk_entry(&mut self.local, &entry);
            }
            Err(err) => self.local.walk_errors.record(err),
        }
        ignore::WalkState::Continue
    }
}

impl Drop for ParallelWalkCollector {
    fn drop(&mut self) {
        if self.local.files.is_empty()
            && self.local.module_files.is_empty()
            && self.local.storyboard_files.is_empty()
            && self.local.xcassets_dirs.is_empty()
            && self.local.xml_layout_files.is_empty()
            && self.local.res_files.is_empty()
            && self.local.walk_errors.count == 0
        {
            return;
        }

        let mut shared = self.shared.lock().unwrap();
        shared.files.append(&mut self.local.files);
        shared.module_files.append(&mut self.local.module_files);
        shared
            .storyboard_files
            .append(&mut self.local.storyboard_files);
        shared.xcassets_dirs.append(&mut self.local.xcassets_dirs);
        shared
            .xml_layout_files
            .append(&mut self.local.xml_layout_files);
        shared.res_files.append(&mut self.local.res_files);
        let local_errors = std::mem::take(&mut self.local.walk_errors);
        shared.walk_errors.merge_from(local_errors);
    }
}

pub fn index_directory(
    conn: &mut Connection,
    root: &Path,
    progress: bool,
    no_ignore: bool,
) -> Result<WalkResult> {
    index_directory_scoped(conn, root, root, progress, no_ignore, None)
}

pub fn index_directory_with_config(
    conn: &mut Connection,
    root: &Path,
    progress: bool,
    no_ignore: bool,
    extra_exclude: Option<&[String]>,
) -> Result<WalkResult> {
    index_directory_scoped(conn, root, root, progress, no_ignore, extra_exclude)
}

/// Index only direct entries under `root`.
///
/// Sub-project rebuild mode walks each child project separately. This helper
/// preserves root-level files and module markers without recursively walking
/// the same child trees again.
pub fn index_directory_direct_entries(
    conn: &mut Connection,
    root: &Path,
    progress: bool,
    no_ignore: bool,
    extra_exclude: Option<&[String]>,
) -> Result<WalkResult> {
    index_directory_scoped_with_max_depth(
        conn,
        root,
        root,
        progress,
        no_ignore,
        extra_exclude,
        Some(1),
    )
}

/// Index a directory, walking `walk_dir` but storing paths relative to `root`.
/// When walk_dir == root, behaves identically to index_directory.
/// When walk_dir is a subdirectory of root, only indexes that subdirectory.
/// `extra_exclude` — additional directory names to skip (from .ast-index.yaml config).
pub fn index_directory_scoped(
    conn: &mut Connection,
    root: &Path,
    walk_dir: &Path,
    progress: bool,
    no_ignore: bool,
    extra_exclude: Option<&[String]>,
) -> Result<WalkResult> {
    index_directory_scoped_with_max_depth(
        conn,
        root,
        walk_dir,
        progress,
        no_ignore,
        extra_exclude,
        Some(50),
    )
}

fn index_directory_scoped_with_max_depth(
    conn: &mut Connection,
    root: &Path,
    walk_dir: &Path,
    progress: bool,
    no_ignore: bool,
    extra_exclude: Option<&[String]>,
    max_depth: Option<usize>,
) -> Result<WalkResult> {
    use ignore::WalkBuilder;
    use std::time::Instant;

    let verbose = std::env::var("AST_INDEX_VERBOSE").is_ok();
    let experimental_parallel_walk = std::env::var("AST_INDEX_EXPERIMENTAL_PARALLEL_WALK").is_ok();

    // Collect all file paths (paths are lightweight, OK to keep in memory)
    if verbose {
        eprintln!(
            "[verbose] checking git repo: walk_dir={}",
            walk_dir.display()
        );
    }
    let t = Instant::now();
    let use_git = has_git_repo(walk_dir) || has_git_repo(root);
    let use_git = use_git && !no_ignore;
    if verbose {
        eprintln!("[verbose] has_git_repo: {} in {:?}", use_git, t.elapsed());
    }

    let t = Instant::now();
    let arc_root = if no_ignore {
        None
    } else {
        find_arc_root(walk_dir).or_else(|| find_arc_root(root))
    };
    if verbose {
        eprintln!(
            "[verbose] find_arc_root: {:?} in {:?}",
            arc_root.as_ref().map(|p| p.display().to_string()),
            t.elapsed()
        );
    }

    // Build gitignore-style exclude matcher from config patterns.
    // Full gitignore semantics: *, **, ?, [abc], leading / anchors to walk_dir, trailing / = dirs only.
    let exclude_matcher: Option<ignore::gitignore::Gitignore> = {
        let patterns = extra_exclude.unwrap_or(&[]);
        if patterns.is_empty() {
            None
        } else {
            let mut gb = ignore::gitignore::GitignoreBuilder::new(walk_dir);
            for p in patterns {
                gb.add_line(None, p).ok();
            }
            gb.build().ok()
        }
    };
    let schema_exclude = exclude_matcher.clone();

    let mut builder = WalkBuilder::new(walk_dir);
    builder
        .hidden(true)
        .follow_links(false) // Never follow symlinks — prevents loops in monorepos
        .max_depth(max_depth) // Prevent runaway traversal in deeply nested structures
        .git_ignore(use_git) // Respect .gitignore only if .git exists
        .git_exclude(use_git)
        .filter_entry(move |entry| {
            if is_excluded_dir(entry) {
                return false;
            }
            if let Some(ref matcher) = exclude_matcher {
                let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                if matcher.matched(entry.path(), is_dir).is_ignore() {
                    return false;
                }
            }
            true
        });
    // Arc repos: respect .gitignore and .arcignore without .git directory
    if let Some(ref arc) = arc_root {
        if verbose {
            eprintln!("[verbose] arc mode: adding .gitignore + .arcignore custom ignore filenames");
        }
        builder.add_custom_ignore_filename(".gitignore");
        builder.add_custom_ignore_filename(".arcignore");
        // Add root .gitignore from arc repo root (may be above walk root)
        let root_gitignore = arc.join(".gitignore");
        if root_gitignore.exists() {
            if verbose {
                eprintln!(
                    "[verbose] adding root .gitignore: {}",
                    root_gitignore.display()
                );
            }
            builder.add_ignore(root_gitignore);
        }
    }

    // Thread count: --threads flag > AST_INDEX_THREADS env > CPU cores (max 8 for local, higher for network FS)
    let num_threads = effective_num_threads();

    if verbose {
        eprintln!("[verbose] starting file walk...");
    }
    let walk_start = Instant::now();
    let mut collected = CollectedWalkData::default();

    let max_files = if cap_disabled_for_root(conn) {
        0
    } else {
        max_files_cap()
    };
    // The soft warning fires regardless of the hard cap bypass — even users
    // who opt into indexing the whole monorepo deserve a heads-up that the
    // run is going to be heavy.
    let warn_threshold = warn_files_threshold();
    let aborted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let warned_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let walk_entries = if experimental_parallel_walk {
        builder.threads(num_threads);
        let shared = Arc::new(Mutex::new(CollectedWalkData::default()));
        let entries_seen = Arc::new(AtomicUsize::new(0));
        let mut collector = ParallelWalkCollectorBuilder {
            shared: shared.clone(),
            entries_seen: entries_seen.clone(),
            verbose,
            walk_start,
            max_files,
            warn_threshold,
            aborted: aborted_flag.clone(),
            warned: warned_flag.clone(),
        };
        builder.build_parallel().visit(&mut collector);
        let mut shared = shared.lock().unwrap();
        collected = std::mem::take(&mut *shared);
        entries_seen.load(Ordering::Relaxed)
    } else {
        let walker = builder.build();
        let mut walk_entries = 0usize;
        for entry in walker {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    collected.walk_errors.record(err);
                    continue;
                }
            };
            walk_entries += 1;
            if verbose && walk_entries % 10000 == 0 {
                eprintln!(
                    "[verbose] walk: {} entries scanned in {:?}...",
                    walk_entries,
                    walk_start.elapsed()
                );
            }
            if warn_threshold > 0
                && walk_entries > warn_threshold
                && !warned_flag.swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                emit_soft_warning(walk_entries, walk_start);
            }
            if max_files > 0 && walk_entries > max_files {
                aborted_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
            collect_walk_entry(&mut collected, &entry);
        }
        walk_entries
    };
    let aborted_by_cap = aborted_flag.load(std::sync::atomic::Ordering::Relaxed);

    if aborted_by_cap {
        return Err(anyhow::anyhow!(
            "walker stopped after {} candidate files (configurable cap).\n\
             \n\
             ast-index is tuned for a project subtree, not for a monorepo /\n\
             VCS root. Re-run from a narrower subdirectory, or override:\n\
             \n  ast-index rebuild --force\n\
                 index this root anyway for one run (slow, may use a lot of memory)\n\
             \n  ast-index rebuild --force --remember\n\
                 same, but persist the opt-in for this project — subsequent\n\
                 `ast-index rebuild` runs no longer hit the cap\n\
             \n  ast-index rebuild --max-files 5000000\n\
                 raise the cap explicitly for one run\n\
             \n\
             The cap also respects AST_INDEX_MAX_FILES (set to 0 to disable).",
            max_files
        ));
    }

    let mut files = collected.files;
    if use_git || arc_root.is_some() {
        for schema in rails_schema_files(root, walk_dir, schema_exclude.as_ref()) {
            if !files.contains(&schema) {
                files.push(schema);
            }
        }
    }
    let module_files = collected.module_files;
    let storyboard_files = collected.storyboard_files;
    let xcassets_dirs = collected.xcassets_dirs;
    let xml_layout_files = collected.xml_layout_files;
    let res_files = collected.res_files;
    let walk_errors = collected.walk_errors;

    if verbose {
        eprintln!(
            "[verbose] walk complete: {} total entries, {} source files, {} module files in {:?}",
            walk_entries,
            files.len(),
            module_files.len(),
            walk_start.elapsed()
        );
    }

    walk_errors.finish(walk_dir, files.len(), progress, verbose);

    if progress && files.is_empty() && !no_ignore {
        let visible_without_ignore = sample_parseable_files_without_ignore(walk_dir, 5);
        if !visible_without_ignore.is_empty() {
            eprintln!(
                "Warning: ignore rules filtered out all parseable source files under {}.",
                walk_dir.display()
            );
            eprintln!("Try `ast-index rebuild --no-ignore` to confirm.");
            if arc_root.is_some() {
                eprintln!(
                    "Note: in Arc mode ast-index also loads `.gitignore` from the repo root."
                );
            }
            eprintln!("Example files visible without ignore rules:");
            for path in &visible_without_ignore {
                let display = path.strip_prefix(root).unwrap_or(path);
                eprintln!("  - {}", display.display());
            }
        }
    }

    let total_files = files.len();
    let chunk_size = effective_chunk_size(total_files);
    if progress {
        eprintln!("Found {} files to parse...", total_files);
    }

    let mut total_count = 0;
    let parsed_global = Arc::new(AtomicUsize::new(0));
    let minified_skipped = AtomicUsize::new(0);
    let diagnostics = ParseDiagnostics::default();
    if verbose {
        eprintln!("[verbose] using {} threads for parsing", num_threads);
    }
    let root_key = db::normalize_root_for_storage(root);
    let parse_start = Instant::now();
    parse_and_write_in_order(
        conn,
        &files,
        num_threads,
        chunk_size,
        &|path: &PathBuf| {
            let result = parse_file_keyed(root, &root_key, path, &diagnostics);
            if matches!(result, Ok(None)) {
                minified_skipped.fetch_add(1, Ordering::Relaxed);
            }
            let result = diagnostics.capture(path, result).flatten();
            let c = parsed_global.fetch_add(1, Ordering::Relaxed) + 1;
            if progress && c % 2000 == 0 {
                eprintln!("Parsed {} / {} files...", c, total_files);
            }
            result
        },
        &mut total_count,
        |written| {
            if progress {
                eprintln!("Written {} / {} files to DB", written, total_files);
            }
        },
    )?;
    if verbose {
        eprintln!(
            "[verbose] parsed and wrote {} files in {:?}",
            total_count,
            parse_start.elapsed()
        );
    }

    diagnostics.report(progress);
    let minified_skipped = minified_skipped.into_inner();
    if progress && minified_skipped > 0 {
        eprintln!(
            "Skipped {} minified file{} (set {}=0 to index them)",
            minified_skipped,
            if minified_skipped == 1 { "" } else { "s" },
            minified::SKIP_ENV
        );
    }
    record_minified_filter(conn)?;

    Ok(WalkResult {
        file_count: total_count,
        module_files,
        storyboard_files,
        xcassets_dirs,
        xml_layout_files,
        res_files,
        aborted_by_cap: false,
    })
}

/// Metadata key present while no minified file is left in the index. An index
/// written by an older version or with the filter off lacks it, and the next
/// `update` then checks unchanged files too, dropping the minified ones.
const MINIFIED_FILTER_KEY: &str = "minified_filter";

fn record_minified_filter(conn: &Connection) -> Result<()> {
    if minified::enabled() {
        db::set_metadata_value(conn, MINIFIED_FILTER_KEY, "1")
    } else {
        db::delete_metadata_value(conn, MINIFIED_FILTER_KEY)
    }
}

/// Parse `items` on `threads` workers and write the results to `conn` in
/// input order, one transaction per `batch` items, while later items are
/// still being parsed.
///
/// Parsing a chunk and then writing it left every parse thread idle during
/// the write, and one large file held up its whole chunk. Workers now run at
/// most two batches ahead of the writer, which bounds memory like the chunks
/// did. Items are written in the order they are given, with the same
/// transaction boundaries, so every file gets the id it got before.
fn parse_and_write_in_order<T: Sync>(
    conn: &mut Connection,
    items: &[T],
    threads: usize,
    batch: usize,
    parse: &(dyn Fn(&T) -> Option<ParsedFile> + Sync),
    total_count: &mut usize,
    mut after_batch: impl FnMut(usize),
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let batch = batch.max(1);
    let window = batch * 2;
    let next = AtomicUsize::new(0);
    let written = AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (tx, rx) = crossbeam_channel::bounded::<(usize, Option<ParsedFile>)>(window);

    std::thread::scope(|scope| -> Result<()> {
        for _ in 0..threads.max(1).min(items.len()) {
            let tx = tx.clone();
            let (next, written, stop) = (&next, &written, &stop);
            std::thread::Builder::new()
                .stack_size(RAYON_WORKER_STACK_SIZE)
                .spawn_scoped(scope, move || loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= items.len() {
                        break;
                    }
                    while index >= written.load(Ordering::Acquire) + window
                        && !stop.load(Ordering::Relaxed)
                    {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    if tx.send((index, parse(&items[index]))).is_err() {
                        break;
                    }
                })
                .map_err(|e| anyhow::anyhow!("Failed to start a parse thread: {}", e))?;
        }
        drop(tx);

        let mut pending: HashMap<usize, Option<ParsedFile>> = HashMap::new();
        let mut frontier = 0usize;
        let mut consumed = 0usize;
        let mut current: Vec<ParsedFile> = Vec::with_capacity(batch);
        let result = (|| -> Result<()> {
            for (index, parsed) in &rx {
                pending.insert(index, parsed);
                while let Some(parsed) = pending.remove(&frontier) {
                    frontier += 1;
                    consumed += 1;
                    current.extend(parsed);
                    if consumed == batch || frontier == items.len() {
                        write_batch_to_db(
                            conn,
                            std::mem::take(&mut current),
                            total_count,
                            WriteMode::FreshRebuild,
                        )?;
                        consumed = 0;
                        written.store(frontier, Ordering::Release);
                        after_batch(*total_count);
                    }
                }
            }
            Ok(())
        })();
        if result.is_err() {
            stop.store(true, Ordering::Relaxed);
        }
        drop(rx);
        result
    })
}

/// Write a batch of parsed files to DB in a single transaction
fn write_batch_to_db(
    conn: &mut Connection,
    batch: Vec<ParsedFile>,
    total_count: &mut usize,
    mode: WriteMode,
) -> Result<()> {
    let tx = conn.transaction()?;
    if !batch.is_empty() {
        db::bump_index_generation(&tx)?;
    }

    {
        let file_sql = match mode {
            WriteMode::FreshRebuild => {
                "INSERT INTO files (path, root_path, mtime, size) VALUES (?1, ?2, ?3, ?4)"
            }
            WriteMode::ReplaceExisting => {
                "INSERT OR REPLACE INTO files (path, root_path, mtime, size) VALUES (?1, ?2, ?3, ?4)"
            }
        };
        let mut file_stmt = tx.prepare_cached(file_sql)?;
        let mut sym_stmt = tx.prepare_cached(
            "INSERT INTO symbols (file_id, name, qualified_name, kind, line, end_line, signature) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
        )?;
        let mut inh_stmt = tx.prepare_cached(
            "INSERT INTO inheritance (child_id, parent_name, kind) VALUES (?1, ?2, ?3)",
        )?;
        let mut ref_stmt = tx.prepare_cached(
            "INSERT INTO refs (file_id, name, line, context) VALUES (?1, ?2, ?3, ?4)",
        )?;
        // An index created before the table existed gains it on its next write.
        tx.execute_batch(db::CREATE_FILE_WORDS_SQL)?;
        let mut words_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO file_words (file_id, mtime, size, words) VALUES (?1, ?2, ?3, ?4)",
        )?;

        for pf in batch {
            let ParsedFile {
                rel_path,
                root_path,
                mtime,
                size,
                symbols,
                qualified_names,
                refs,
                words,
            } = pf;

            file_stmt.execute(rusqlite::params![rel_path, root_path, mtime, size])?;
            let file_id = tx.last_insert_rowid();
            if let Some(words) = words {
                words_stmt.execute(rusqlite::params![file_id, mtime, size, words])?;
            }
            // `INSERT OR REPLACE` on `files.path` drops the previous file row first, and
            // `ON DELETE CASCADE` clears old symbols/refs automatically. Explicit deletes
            // here only add extra work, especially during full rebuilds on a fresh DB.

            for sym in symbols {
                let qualified_name = qualified_names.get(&(
                    sym.kind.as_str().to_string(),
                    sym.line,
                    sym.name.clone(),
                ));
                sym_stmt.execute(rusqlite::params![
                    file_id,
                    sym.name,
                    qualified_name,
                    sym.kind.as_str(),
                    sym.line as i64,
                    sym.end_line.map(|l| l as i64),
                    parsers::truncate_signature(&sym.signature)
                ])?;
                let symbol_id = tx.last_insert_rowid();

                for (parent_name, inherit_kind) in sym.parents {
                    inh_stmt.execute(rusqlite::params![symbol_id, parent_name, inherit_kind])?;
                }
            }

            for r in refs {
                ref_stmt.execute(rusqlite::params![file_id, r.name, r.line as i64, r.context])?;
            }

            *total_count += 1;
        }
    }

    tx.commit()?;
    Ok(())
}

// use the negative range for metadata-only rows so an equal-size source
// replacement within the same second is visible, without migrating existing
// seconds-based rows or changing the mtime used by the text search index
fn metadata_only_mtime(modified: Duration) -> i64 {
    i64::try_from(modified.as_nanos()).map_or(modified.as_secs() as i64, |ns| !ns)
}

fn needs_parse(stat: Option<(Duration, i64)>, stored: Option<&(i64, i64, i64)>) -> bool {
    let (Some((modified, size)), Some(&(_, db_mtime, db_size))) = (stat, stored) else {
        return true;
    };
    let mtime = if db_mtime < 0 {
        metadata_only_mtime(modified)
    } else {
        modified.as_secs() as i64
    };
    mtime != db_mtime || size != db_size
}

// stat in parallel and keep failures distinct from unchanged empty files
fn stat_mtime_size_parallel(paths: &[PathBuf]) -> Vec<Option<(Duration, i64)>> {
    paths
        .par_iter()
        .map(|path| {
            let metadata = fs::metadata(path).ok()?;
            let modified = metadata
                .modified()
                .ok()?
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()?;
            Some((modified, metadata.len() as i64))
        })
        .collect()
}

/// Incremental update: only re-index changed/new files, delete removed files.
///
/// Walks the primary root AND every extra_root registered in metadata. Each
/// root's files are stored with paths relative to that root (matching how
/// `rebuild` indexed them), so reconciliation against the DB works correctly
/// for extra_roots — without this, extra-root files were seen as "missing"
/// during the primary walk and deleted on every `update`.
///
/// `include` — optional allow-list (as in `.ast-index.yaml`). When set, the
/// primary root is replaced with the listed sub-paths; everything else under
/// `root` is skipped. Paths in the DB stay relative to the outer `root` so
/// they match what `rebuild` wrote. extra_roots are walked unconditionally.
///
/// `exclude_matcher` — optional gitignore-style matcher applied to every
/// walked entry, mirroring the rebuild path so update doesn't re-index dirs
/// that rebuild deliberately skipped.
pub fn update_directory_incremental(
    conn: &mut Connection,
    root: &Path,
    progress: bool,
    include: Option<&[String]>,
    exclude_matcher: Option<&ignore::gitignore::Gitignore>,
) -> Result<(usize, usize, usize)> {
    use ignore::WalkBuilder;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Load existing files from DB with their mtime and size.
    let mut existing_files: HashMap<(String, String), (i64, i64, i64)> = HashMap::new(); // (root_path, path) -> (file_id, mtime, size)
    {
        let mut stmt = conn.prepare("SELECT id, root_path, path, mtime, size FROM files")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (id, root_path, path, mtime, size) = row?;
            existing_files.insert((root_path, path), (id, mtime, size));
        }
    }

    if progress {
        eprintln!("Loaded {} files from index", existing_files.len());
    }

    // Files already in the index are only re-read when they change, so a
    // minified file an older index kept would never be noticed; until the
    // filter has run over every file once, unchanged files are checked too.
    let minified_filter_recorded =
        db::get_metadata_value(conn, MINIFIED_FILTER_KEY)?.as_deref() == Some("1");
    let check_unchanged_for_minified = minified::enabled() && !minified_filter_recorded;

    // 2. Build the list of (walk_dir, path_anchor) pairs. `path_anchor` is the
    //    base used for `strip_prefix` when computing rel_path — keeping it equal
    //    to the outer root for include sub-paths means the DB stays consistent
    //    with what `rebuild` wrote (paths are relative to the project root, not
    //    the sub-include). extra_roots are anchored to themselves.
    let mut walk_specs: Vec<(PathBuf, PathBuf)> = Vec::new();
    match include {
        Some(inc) if !inc.is_empty() => {
            for entry in inc {
                let walk_dir = root.join(entry);
                if walk_dir.is_dir() {
                    walk_specs.push((walk_dir, root.to_path_buf()));
                } else if progress {
                    eprintln!("Skipping missing include path: {}", walk_dir.display());
                }
            }
        }
        _ => {
            walk_specs.push((root.to_path_buf(), root.to_path_buf()));
        }
    }
    for e in db::get_extra_roots(conn)? {
        let p = PathBuf::from(&e);
        if p.exists() {
            walk_specs.push((p.clone(), p));
        } else if progress {
            eprintln!("Skipping missing extra root: {}", e);
        }
    }

    // 3. Walk each (walk_dir, anchor) pair and categorize its files. Paths are
    //    stored relative to `anchor`, matching `index_directory_scoped`'s scheme.
    let mut files_to_parse: Vec<PendingUpdateFile> = Vec::new();
    let mut current_paths: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    // Build files are collected regardless of extension: `build.gradle.kts`,
    // `pom.xml`, `ya.make` are not parsed as sources but define the module graph.
    let mut module_files: Vec<PathBuf> = Vec::new();

    for (walk_dir, anchor) in &walk_specs {
        let anchor_key = db::normalize_root_for_storage(anchor);
        let is_git = has_git_repo(walk_dir) || has_git_repo(anchor);
        let arc_root = find_arc_root(walk_dir).or_else(|| find_arc_root(anchor));
        let mut builder = WalkBuilder::new(walk_dir);
        let exclude_matcher_owned = exclude_matcher.cloned();
        builder
            .hidden(true)
            .git_ignore(is_git)
            .filter_entry(move |entry| {
                if is_excluded_dir(entry) {
                    return false;
                }
                if let Some(ref m) = exclude_matcher_owned {
                    let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                    if m.matched(entry.path(), is_dir).is_ignore() {
                        return false;
                    }
                }
                true
            });
        if let Some(ref arc) = arc_root {
            builder.add_custom_ignore_filename(".gitignore");
            builder.add_custom_ignore_filename(".arcignore");
            let root_gitignore = arc.join(".gitignore");
            if root_gitignore.exists() {
                builder.add_ignore(root_gitignore);
            }
        }
        // A parallel walk, sorted afterwards so the outcome does not depend
        // on thread timing. Only the order changed files are written in (and
        // so the ids they get) differs from the former serial walk order.
        let (tx, rx) = crossbeam_channel::unbounded::<PathBuf>();
        let (module_tx, module_rx) = crossbeam_channel::unbounded::<PathBuf>();
        builder
            .threads(effective_num_threads())
            .build_parallel()
            .run(|| {
                let tx = tx.clone();
                let module_tx = module_tx.clone();
                Box::new(move |entry| {
                    if let Ok(entry) = entry {
                        if entry.file_type().is_some_and(|t| t.is_file())
                            && entry.file_name().to_str().is_some_and(is_module_file)
                        {
                            let _ = module_tx.send(entry.path().to_path_buf());
                        }
                        let is_supported = entry
                            .path()
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(parsers::is_supported_extension)
                            .unwrap_or(false);
                        if is_supported && is_source_file(&entry) {
                            let _ = tx.send(entry.into_path());
                        }
                    }
                    ignore::WalkState::Continue
                })
            });
        drop(tx);
        drop(module_tx);
        let mut walked: Vec<PathBuf> = rx.into_iter().collect();
        walked.sort_unstable();
        let mut walked_modules: Vec<PathBuf> = module_rx.into_iter().collect();
        walked_modules.sort_unstable();
        module_files.extend(walked_modules);
        let schema_files = if is_git || arc_root.is_some() {
            rails_schema_files(anchor, walk_dir, exclude_matcher)
        } else {
            Vec::new()
        };

        // Stat in parallel but decide in walk order: which pending file comes
        // first sets the order changed files are written, and so their ids.
        let paths: Vec<PathBuf> = walked.into_iter().chain(schema_files).collect();
        let stats = stat_mtime_size_parallel(&paths);
        for (file_path, stat) in paths.into_iter().zip(stats) {
            let rel_path = file_path
                .strip_prefix(anchor)
                .unwrap_or(&file_path)
                .to_string_lossy()
                .to_string();
            let key = (anchor_key.clone(), rel_path);
            if current_paths.contains(&key) {
                continue;
            }
            // Left out of `current_paths`, a minified file already in the
            // index is removed below like a deleted one.
            if minified::skip_by_name(&file_path) {
                continue;
            }

            let need_parse = needs_parse(stat, existing_files.get(&key));
            if (need_parse || check_unchanged_for_minified) && minified::skip(&file_path, None) {
                continue;
            }

            if need_parse {
                files_to_parse.push(PendingUpdateFile::Regular {
                    root: anchor.clone(),
                    root_key: anchor_key.clone(),
                    path: file_path,
                });
            }
            current_paths.insert(key);
        }
    }

    let root_key = db::normalize_root_for_storage(root);
    let dts_files = collect_node_modules_dts_files(root);
    let dts_paths: Vec<PathBuf> = dts_files.iter().map(|(path, _)| path.clone()).collect();
    let dts_stats = stat_mtime_size_parallel(&dts_paths);
    for ((file_path, rel_path), stat) in dts_files.into_iter().zip(dts_stats) {
        let key = (root_key.clone(), rel_path.clone());
        if needs_parse(stat, existing_files.get(&key)) {
            files_to_parse.push(PendingUpdateFile::NodeModulesDts {
                path: file_path,
                rel_path: rel_path.clone(),
                root_path: root_key.clone(),
            });
        }
        current_paths.insert(key);
    }

    // 4. Find deleted files
    let deleted_paths: Vec<(String, String)> = existing_files
        .keys()
        .filter(|p| !current_paths.contains(*p))
        .cloned()
        .collect();

    if progress {
        eprintln!(
            "Found {} new/changed files, {} deleted files",
            files_to_parse.len(),
            deleted_paths.len()
        );
    }

    let was_dirty = db::has_index_update_dirty(conn)?;
    let has_planned_mutations = !files_to_parse.is_empty() || !deleted_paths.is_empty();
    if has_planned_mutations {
        db::mark_index_update_dirty(conn)?;
    }

    // 5. Delete removed files from DB
    if !deleted_paths.is_empty() {
        let tx = conn.transaction()?;
        {
            let mut del_file_stmt =
                tx.prepare_cached("DELETE FROM files WHERE root_path = ?1 AND path = ?2")?;
            for (root_path, path) in &deleted_paths {
                del_file_stmt.execute(rusqlite::params![root_path, path])?;
            }
        }
        db::bump_index_generation(&tx)?;
        tx.commit()?;
    }

    // 6. Parse and update changed/new files
    //    Thread count: AST_INDEX_THREADS env > 32 (high default — update on
    //    monorepos benefits from higher parallelism than the cautious rebuild
    //    default; per-file parsing is CPU-bound and the I/O is mostly cached
    //    after the walker has already touched the inodes).
    let updated_count = if !files_to_parse.is_empty() {
        let total_files = files_to_parse.len();
        let parsed_count = Arc::new(AtomicUsize::new(0));
        let parsed_count_clone = parsed_count.clone();

        let num_threads = std::env::var("AST_INDEX_THREADS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or_else(|| effective_num_threads().max(16));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .stack_size(RAYON_WORKER_STACK_SIZE)
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build thread pool: {}", e))?;

        let diagnostics = ParseDiagnostics::default();
        let parsed_files: Vec<ParsedFile> = pool.install(|| {
            files_to_parse
                .par_iter()
                .filter_map(|pending| {
                    let result = match pending {
                        PendingUpdateFile::Regular {
                            root,
                            root_key,
                            path,
                        } => diagnostics
                            .capture(path, parse_file_keyed(root, root_key, path, &diagnostics))
                            .flatten(),
                        PendingUpdateFile::NodeModulesDts {
                            path,
                            rel_path,
                            root_path,
                        } => diagnostics.capture(
                            path,
                            parse_dts_file(path, rel_path, root_path, &diagnostics),
                        ),
                    };
                    let c = parsed_count_clone.fetch_add(1, Ordering::Relaxed) + 1;
                    if progress && c % 500 == 0 {
                        eprintln!("Parsed {} / {} changed files...", c, total_files);
                    }
                    result
                })
                .collect()
        });

        diagnostics.report(progress);
        let count = parsed_files.len();
        let mut dummy_total = 0;
        write_batch_to_db(
            conn,
            parsed_files,
            &mut dummy_total,
            WriteMode::ReplaceExisting,
        )?;
        count
    } else {
        0
    };

    let all_planned_files_written = updated_count == files_to_parse.len();
    if all_planned_files_written && (has_planned_mutations || was_dirty) {
        db::complete_index_update(conn)?;
    }
    if minified::enabled() != minified_filter_recorded {
        record_minified_filter(conn)?;
    }

    // The module graph is derived from build files, not from parsed symbols,
    // so an added, removed or edited build file needs a separate refresh.
    let fingerprint = build_files_fingerprint(&module_files);
    match db::get_build_files_fingerprint(conn)? {
        Some(stored) if stored != fingerprint => {
            refresh_module_graph(conn, root, &module_files, false)?;
            db::set_build_files_fingerprint(conn, &fingerprint)?;
        }
        // First update after a rebuild: the graph was just derived from these files.
        None => db::set_build_files_fingerprint(conn, &fingerprint)?,
        Some(_) => {}
    }

    Ok((updated_count, files_to_parse.len(), deleted_paths.len()))
}

/// Module `kind` for targets declared in a Swift manifest, keyed by file name.
fn swift_manifest_kind(file_name: &str) -> Option<&'static str> {
    match file_name {
        "Package.swift" => Some("spm"),
        "Project.swift" => Some("tuist"),
        _ => None,
    }
}

/// Target name of a Swift module row, the key its dependents refer to it by.
/// Swift module names cannot contain `.`, so the last segment of a
/// disambiguated `pkg.dir.Target` name is the target itself.
fn swift_target_name(module_name: &str) -> &str {
    module_name.rsplit('.').next().unwrap_or(module_name)
}

/// Declare modules for every target of the given Swift manifests. A module is
/// named after its target — the Swift `import` name — unless that name is
/// declared more than once or already taken, in which case every such target
/// gets a manifest-qualified `dir.path.Target` name so none silently wins.
fn index_swift_manifest_modules(
    conn: &Connection,
    root: &Path,
    manifests: &[&Path],
) -> Result<usize> {
    let mut declared = Vec::new();
    let mut unread = Vec::new();
    for manifest in manifests {
        let (Some(kind), Some(dir)) = (
            manifest
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(swift_manifest_kind),
            manifest.parent(),
        ) else {
            continue;
        };
        let Ok(content) = fs::read_to_string(manifest) else {
            continue;
        };
        let parsed = swift_manifest::parse_manifest(&content);
        if parsed.declares_project && parsed.targets.is_empty() {
            unread.push(manifest.strip_prefix(root).unwrap_or(manifest).to_string_lossy().to_string());
        }
        for target in parsed.targets {
            declared.push((kind, dir, target));
        }
    }
    db::set_unread_module_manifests(conn, &unread)?;

    let mut name_counts: HashMap<&str, usize> = HashMap::new();
    for (_, _, target) in &declared {
        *name_counts.entry(target.name.as_str()).or_default() += 1;
    }

    let mut count = 0;
    for (kind, dir, target) in &declared {
        let taken: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM modules WHERE name = ?1)",
            rusqlite::params![target.name],
            |row| row.get(0),
        )?;
        let module_name = if taken || name_counts[target.name.as_str()] > 1 {
            let dir_rel = dir.strip_prefix(root).unwrap_or(dir).to_string_lossy();
            if dir_rel.is_empty() {
                target.name.clone()
            } else {
                format!("{}.{}", dir_rel.replace('/', "."), target.name)
            }
        } else {
            target.name.clone()
        };
        let target_dir = swift_manifest::target_dir(dir, target);
        let module_path = target_dir
            .strip_prefix(root)
            .unwrap_or(&target_dir)
            .to_string_lossy()
            .to_string();
        conn.execute(
            "INSERT OR IGNORE INTO modules (name, path, kind) VALUES (?1, ?2, ?3)",
            rusqlite::params![module_name, module_path, kind],
        )?;
        count += 1;
    }
    Ok(count)
}

/// Index modules from build.gradle files (Android) and Package.swift / Tuist Project.swift (iOS)
pub fn index_modules(conn: &Connection, root: &Path) -> Result<usize> {
    let files = collect_module_files(root);
    index_modules_from_files(conn, root, &files)
}

/// Build files (Gradle, SwiftPM/Tuist manifests, Maven, ya.make, Python, Perl)
/// under `root`, honouring the same ignore rules as indexing.
pub fn collect_module_files(root: &Path) -> Vec<PathBuf> {
    use ignore::WalkBuilder;

    let is_git = has_git_repo(root);
    let arc_root = find_arc_root(root);
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true)
        .git_ignore(is_git)
        .filter_entry(|entry| !is_excluded_dir(entry));
    if let Some(ref arc) = arc_root {
        builder.add_custom_ignore_filename(".gitignore");
        builder.add_custom_ignore_filename(".arcignore");
        let root_gitignore = arc.join(".gitignore");
        if root_gitignore.exists() {
            builder.add_ignore(root_gitignore);
        }
    }
    let walker = builder.build();

    let files: Vec<PathBuf> = walker
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .file_name()
                .and_then(|n| n.to_str())
                .map(is_module_file)
                .unwrap_or(false)
        })
        .map(|e| e.path().to_path_buf())
        .collect();
    files
}

/// Re-derive the module list from build files, keeping the id of every module
/// that still exists. Resources, XML/storyboard usages and assets reference
/// modules by id with `ON DELETE CASCADE`, so deleting and re-inserting all
/// modules would silently drop them.
pub fn sync_modules_from_files(conn: &Connection, root: &Path, files: &[PathBuf]) -> Result<usize> {
    let scratch = Connection::open_in_memory()?;
    db::init_db(&scratch)?;
    let count = index_modules_from_files(&scratch, root, files)?;
    let fresh: Vec<(String, String, Option<String>)> = scratch
        .prepare("SELECT name, path, kind FROM modules")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let unread = db::get_unread_module_manifests(&scratch)?;

    let fresh_names: std::collections::HashSet<&str> =
        fresh.iter().map(|(name, _, _)| name.as_str()).collect();
    let existing: Vec<String> = conn
        .prepare("SELECT name FROM modules")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;

    let tx = conn.unchecked_transaction()?;
    {
        let mut upsert = tx.prepare_cached(
            "INSERT INTO modules (name, path, kind) VALUES (?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET path = excluded.path, kind = excluded.kind",
        )?;
        for (name, path, kind) in &fresh {
            upsert.execute(rusqlite::params![name, path, kind])?;
        }
        let mut delete = tx.prepare_cached("DELETE FROM modules WHERE name = ?1")?;
        for name in existing.iter().filter(|name| !fresh_names.contains(name.as_str())) {
            delete.execute(rusqlite::params![name])?;
        }
    }
    db::set_unread_module_manifests(&tx, &unread)?;
    tx.commit()?;
    Ok(count)
}

/// Rebuild modules, their dependencies and transitive closure from the given
/// build files, keeping the ids of modules that still exist.
pub fn refresh_module_graph(
    conn: &mut Connection,
    root: &Path,
    files: &[PathBuf],
    progress: bool,
) -> Result<(usize, usize)> {
    let module_count = sync_modules_from_files(conn, root, files)?;
    let dep_count = index_module_dependencies(conn, root, files, progress)?;
    build_transitive_deps(conn, progress)?;
    Ok((module_count, dep_count))
}

/// Index modules from a pre-collected list of module files (avoids re-walking the filesystem)
pub fn index_modules_from_files(
    conn: &Connection,
    root: &Path,
    files: &[PathBuf],
) -> Result<usize> {
    let mut count = 0;

    let mut swift_manifests: Vec<&Path> = Vec::new();

    // Outer repository root — used to normalize ya.make module paths so they match PEERDIR
    // entries, which are written relative to the outer repo root, not the rebuild root.
    let mono_root = find_arc_root(root);

    for path in files {
        if let Some(name) = path.file_name() {
            let name_str = name.to_string_lossy();

            // Android/Gradle modules
            if name_str == "build.gradle" || name_str == "build.gradle.kts" {
                if let Some(parent) = path.parent() {
                    let module_path = parent
                        .strip_prefix(root)
                        .unwrap_or(parent)
                        .to_string_lossy()
                        .to_string();

                    // Convert path to module name (e.g., features/payments/api -> features.payments.api)
                    let module_name = module_path.replace('/', ".");

                    if !module_name.is_empty() {
                        conn.execute(
                            "INSERT OR IGNORE INTO modules (name, path) VALUES (?1, ?2)",
                            rusqlite::params![module_name, module_path],
                        )?;
                        count += 1;
                    }
                }
            }

            // iOS modules (Package.swift / Tuist Project.swift) need a global view
            // of target names for collision handling; declared after this loop.
            if swift_manifest_kind(&name_str).is_some() {
                swift_manifests.push(path.as_path());
            }

            // Perl modules (.pm files with package declarations)
            if name_str.ends_with(".pm") {
                if let Ok(content) = fs::read_to_string(path) {
                    static PERL_PACKAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
                        Regex::new(r"^\s*package\s+([A-Za-z_][A-Za-z0-9_:]*)\s*;").unwrap()
                    });
                    let re = &*PERL_PACKAGE_RE;
                    {
                        for caps in re.captures_iter(&content) {
                            let package_name = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                            if !package_name.is_empty() {
                                let module_path = path
                                    .strip_prefix(root)
                                    .unwrap_or(path)
                                    .to_string_lossy()
                                    .to_string();

                                conn.execute(
                                    "INSERT OR IGNORE INTO modules (name, path) VALUES (?1, ?2)",
                                    rusqlite::params![package_name, module_path],
                                )?;
                                count += 1;
                            }
                        }
                    }
                }
            }

            // Maven modules (pom.xml)
            if name_str == "pom.xml" {
                if let Some(parent) = path.parent() {
                    let module_path = parent
                        .strip_prefix(root)
                        .unwrap_or(parent)
                        .to_string_lossy()
                        .to_string();

                    if let Ok(content) = fs::read_to_string(path) {
                        static ARTIFACT_RE: LazyLock<Regex> = LazyLock::new(|| {
                            Regex::new(r"<artifactId>\s*([^<]+?)\s*</artifactId>").unwrap()
                        });
                        let artifact_re = &*ARTIFACT_RE;
                        if let Some(caps) = artifact_re.captures(&content) {
                            let artifact_id = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                            if !artifact_id.is_empty() {
                                let module_name = if module_path.is_empty() {
                                    artifact_id.to_string()
                                } else {
                                    module_path.replace('/', ".")
                                };
                                conn.execute(
                                    "INSERT OR IGNORE INTO modules (name, path) VALUES (?1, ?2)",
                                    rusqlite::params![module_name, module_path],
                                )?;
                                count += 1;
                            }
                        }
                    }
                }
            }

            // ya.make build files — each directory with ya.make is a module, keyed by
            // its path relative to the outer repo root so that PEERDIR entries (which
            // use repo-root-relative paths) can be matched by literal lookup.
            if name_str == "ya.make" {
                if let Some(parent) = path.parent() {
                    // Prefer monorepo-root-relative; fall back to rebuild-root-relative if not in a monorepo
                    let rel = if let Some(ref mono) = mono_root {
                        parent.strip_prefix(mono).ok()
                    } else {
                        None
                    }
                    .or_else(|| parent.strip_prefix(root).ok())
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| parent.to_path_buf());

                    let module_name = rel.to_string_lossy().replace('\\', "/");
                    let module_path = parent
                        .strip_prefix(root)
                        .unwrap_or(parent)
                        .to_string_lossy()
                        .to_string();

                    if !module_name.is_empty() {
                        conn.execute(
                            "INSERT OR IGNORE INTO modules (name, path, kind) VALUES (?1, ?2, ?3)",
                            rusqlite::params![module_name, module_path, "ya.make"],
                        )?;
                        count += 1;
                    }
                }
            }

            // Python modules (pyproject.toml, setup.py, setup.cfg)
            if name_str == "pyproject.toml" || name_str == "setup.py" || name_str == "setup.cfg" {
                if let Some(parent) = path.parent() {
                    let module_path = parent
                        .strip_prefix(root)
                        .unwrap_or(parent)
                        .to_string_lossy()
                        .to_string();

                    // Use directory name as module name
                    let module_name = if module_path.is_empty() {
                        // Root project — try to extract name from pyproject.toml
                        if name_str == "pyproject.toml" {
                            if let Ok(content) = fs::read_to_string(path) {
                                extract_python_module_name(&content).unwrap_or_else(|| {
                                    root.file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("root")
                                        .to_string()
                                })
                            } else {
                                root.file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("root")
                                    .to_string()
                            }
                        } else {
                            root.file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("root")
                                .to_string()
                        }
                    } else {
                        module_path.replace('/', ".")
                    };

                    if !module_name.is_empty() {
                        conn.execute(
                            "INSERT OR IGNORE INTO modules (name, path) VALUES (?1, ?2)",
                            rusqlite::params![module_name, module_path],
                        )?;
                        count += 1;
                    }
                }
            }

            // Ruby gems (`*.gemspec`): a Rails engine or a gem vendored in the
            // repository, named by its directory like a Python module.
            if name_str.ends_with(".gemspec") {
                if let Some(parent) = path.parent() {
                    let module_path = parent
                        .strip_prefix(root)
                        .unwrap_or(parent)
                        .to_string_lossy()
                        .to_string();
                    let module_name = if module_path.is_empty() {
                        name_str.trim_end_matches(".gemspec").to_string()
                    } else {
                        module_path.replace('/', ".")
                    };
                    if !module_name.is_empty() {
                        conn.execute(
                            "INSERT OR IGNORE INTO modules (name, path) VALUES (?1, ?2)",
                            rusqlite::params![module_name, module_path],
                        )?;
                        count += 1;
                    }
                }
            }
        }
    }

    swift_manifests.sort();
    count += index_swift_manifest_modules(conn, root, &swift_manifests)?;

    Ok(count)
}

/// Extract quoted strings from a Python/TOML list body (the text inside [...]).
/// Handles both single and double quotes and ignores comments.
fn extract_py_list_strings(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' || c == b'\'' {
            let quote = c;
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j] != quote {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                j += 1;
            }
            if j < bytes.len() {
                if let Ok(s) = std::str::from_utf8(&bytes[start..j]) {
                    out.push(s.to_string());
                }
                i = j + 1;
                continue;
            }
        }
        if c == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        }
        i += 1;
    }
    out
}

/// Strip PEP 508 version specifiers / extras / markers from a dependency string,
/// returning just the package name. e.g. "foo[extra]>=1.0; python_version>='3.8'" -> "foo"
fn strip_py_version(dep: &str) -> String {
    let dep = dep.trim();
    let end = dep
        .find(|c: char| {
            c == '['
                || c == '<'
                || c == '>'
                || c == '='
                || c == '!'
                || c == '~'
                || c == ';'
                || c == ' '
        })
        .unwrap_or(dep.len());
    dep[..end].to_string()
}

/// Extract project name from pyproject.toml content
fn extract_python_module_name(content: &str) -> Option<String> {
    static PYPROJECT_NAME_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?m)^\s*name\s*=\s*["']([^"']+)["']"#).unwrap());
    let re = &*PYPROJECT_NAME_RE;
    re.captures(content)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
}

/// Collect build files (Gradle, Maven, ya.make, Python, Swift manifests) from module paths in DB (for standalone rebuild modules/deps)
pub fn collect_build_files_from_db(conn: &Connection, root: &Path) -> Result<Vec<PathBuf>> {
    let mut stmt = conn.prepare("SELECT path, kind FROM modules")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut files = Vec::new();
    let mut seen_manifests = std::collections::HashSet::new();
    for row in rows {
        let (module_path, kind) = row?;
        let dir = root.join(&module_path);
        if matches!(kind.as_deref(), Some("spm" | "tuist")) {
            // A Swift module's path is its source directory; the manifest that
            // declares it lives in an ancestor directory.
            let manifest = dir
                .ancestors()
                .take_while(|d| d.starts_with(root))
                .flat_map(|d| [d.join("Project.swift"), d.join("Package.swift")])
                .find(|p| p.is_file());
            if let Some(manifest) = manifest {
                if seen_manifests.insert(manifest.clone()) {
                    files.push(manifest);
                }
            }
            continue;
        }
        for name in &[
            "build.gradle.kts",
            "build.gradle",
            "pom.xml",
            "ya.make",
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
        ] {
            let p = dir.join(name);
            if p.exists() {
                files.push(p);
                break;
            }
        }
    }
    Ok(files)
}

/// Locate Forma-style `<name>dependencies = wrapper(...) [+ wrapper(...)]*` blocks in a
/// Gradle file. Returns the byte ranges (start of the assignment, end of the last
/// chained wrapper call). Used to scope the unanchored `project(...)` fallback so it
/// does not match comments, string literals, or unrelated code elsewhere in the file.
fn find_forma_deps_blocks(content: &str) -> Vec<(usize, usize)> {
    static START_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)\b\w*[Dd]ependencies\s*=\s*\w+\s*\(").unwrap());

    let bytes = content.as_bytes();
    let mut blocks = Vec::new();

    for m in START_RE.find_iter(content) {
        let span_start = m.start();
        let mut i = m.end();
        let mut depth = 1usize;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            i += 1;
            if depth == 0 {
                break;
            }
        }

        loop {
            let ws_end = bytes[i..]
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .map(|p| i + p)
                .unwrap_or(bytes.len());
            if ws_end >= bytes.len() || bytes[ws_end] != b'+' {
                break;
            }
            let mut j = ws_end + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let ident_start = j;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j == ident_start {
                break;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() || bytes[j] != b'(' {
                break;
            }
            j += 1;
            let mut d2 = 1usize;
            while j < bytes.len() && d2 > 0 {
                match bytes[j] {
                    b'(' => d2 += 1,
                    b')' => d2 -= 1,
                    _ => {}
                }
                j += 1;
                if d2 == 0 {
                    break;
                }
            }
            i = j;
        }

        blocks.push((span_start, i));
    }

    blocks
}

/// Strip `//` line comments from a Kotlin/Gradle slice. Naive — does not understand
/// string literals — but the only consumer is regex capture of a quoted path, where
/// a `//` inside a string would already be malformed Kotlin.
fn strip_kt_line_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, line) in s.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match line.find("//") {
            Some(idx) => out.push_str(&line[..idx]),
            None => out.push_str(line),
        }
    }
    out
}

/// Convert a stored Gradle module path to the accessor emitted by Gradle's
/// type-safe project accessors feature. Filesystem path components retain the
/// project hierarchy, while punctuation inside each component is a word
/// boundary (`design-icon`, `design_icon`, and `design.icon` all become
/// `designIcon`).
fn gradle_project_accessor(module_path: &str) -> Option<String> {
    let components: Vec<String> = module_path
        .split(['/', '\\'])
        .filter(|component| !component.is_empty())
        .map(|component| {
            let mut accessor = String::with_capacity(component.len());
            let mut capitalize_next = false;
            for ch in component.chars() {
                if matches!(ch, '-' | '_' | '.') {
                    capitalize_next = true;
                } else if capitalize_next {
                    accessor.extend(ch.to_uppercase());
                    capitalize_next = false;
                } else {
                    accessor.push(ch);
                }
            }
            accessor
        })
        .filter(|component| !component.is_empty())
        .collect();

    (!components.is_empty()).then(|| components.join("."))
}

/// Resolve an accessor without guessing when two real Gradle project paths
/// normalize to the same generated accessor. Exact module-name lookups stay
/// first for backwards compatibility with already-supported declarations.
fn resolve_gradle_module_id(
    accessor: &str,
    module_ids: &HashMap<String, i64>,
    accessor_candidates: &HashMap<String, Vec<(String, i64)>>,
) -> std::result::Result<Option<i64>, Vec<String>> {
    match accessor_candidates.get(accessor).map(Vec::as_slice) {
        // Some module names are already written exactly as an accessor. Keep
        // that compatibility only when normalization does not reveal another
        // real project path with the same generated accessor.
        None => Ok(module_ids.get(accessor).copied()),
        Some([(_, module_id)]) => Ok(Some(*module_id)),
        Some(candidates) => Err(candidates
            .iter()
            .map(|(module_name, _)| module_name.clone())
            .collect()),
    }
}

/// Parse module dependencies from collected build files (Gradle, Maven, ya.make, Python)
pub fn index_module_dependencies(
    conn: &mut Connection,
    root: &Path,
    gradle_files: &[PathBuf],
    progress: bool,
) -> Result<usize> {
    // Regex patterns for dependency declarations
    // Gradle projects DSL style: modules { api(projects.features.payments.api) }
    static PROJECTS_DEP_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\s*(api|implementation|compileOnly|testImplementation)\s*\(\s*projects\.([a-zA-Z_][a-zA-Z0-9_.]*)\s*\)").unwrap()
    });

    let projects_dep_re = &*PROJECTS_DEP_RE;

    // Gradle project(...) deps: implementation(project(":features:payments:api"))
    // Matches patterns like: implementation(project(":path")) or deps(project(":path"))
    // Capture group 1 is the configuration/wrapper identifier; the leading `:` on the path is optional.
    static GRADLE_PROJECT_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)\b(\w+)\s*\(\s*project\s*\(\s*["']:?([^"']+)["']\s*\)"#).unwrap()
    });

    let gradle_project_re = &*GRADLE_PROJECT_RE;

    // Fallback: match any project(":path") inside a Forma-style `dependencies = wrapper(...)`
    // block. The wrapper-anchored regex above only fires once per `wrapper(`, missing 2nd+
    // project() declarations in a single block. Scoping to the assignment block (via
    // `find_forma_deps_blocks`) prevents matches in top-level comments, string literals,
    // or unrelated code that happens to contain `project("...")`.
    // See https://github.com/formatools/forma for the Forma DSL.
    static PROJECT_ONLY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?m)project\s*\(\s*["']:?([^"']+)["']\s*\)"#).unwrap());

    let project_only_re = &*PROJECT_ONLY_RE;

    // ya.make PEERDIR(...) — accepts one or more whitespace-separated paths
    static PEERDIR_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)PEERDIR\s*\(\s*([^)]*)\s*\)").unwrap());
    let peerdir_re = &*PEERDIR_RE;

    // Python pyproject.toml: [project] dependencies = ["foo>=1.0", ...]
    static PY_PROJECT_DEPS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?ms)^\s*dependencies\s*=\s*\[([^\]]*)\]").unwrap());
    let py_project_deps_re = &*PY_PROJECT_DEPS_RE;

    // Python pyproject.toml poetry section: [tool.poetry.dependencies]
    static PY_POETRY_SECTION_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ms)^\s*\[\s*tool\.poetry\.dependencies\s*\]\s*$(.*?)(?:^\s*\[|\z)").unwrap()
    });
    let py_poetry_section_re = &*PY_POETRY_SECTION_RE;

    // Python setup.py install_requires=[...]
    static PY_SETUP_DEPS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?ms)install_requires\s*=\s*\[([^\]]*)\]"#).unwrap());
    let py_setup_deps_re = &*PY_SETUP_DEPS_RE;

    let mono_root = find_arc_root(root);

    // First, ensure all modules are indexed and get their IDs. Gradle's
    // generated accessors must be derived from the stored filesystem path:
    // dots in a directory name are word boundaries, while path separators are
    // hierarchy boundaries.
    let module_rows: Vec<(String, String, i64)> = {
        let mut stmt = conn.prepare("SELECT name, path, id FROM modules ORDER BY name")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let module_ids: HashMap<String, i64> = module_rows
        .iter()
        .map(|(name, _, id)| (name.clone(), *id))
        .collect();
    let mut gradle_accessor_candidates: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    for (module_name, module_path, module_id) in &module_rows {
        if let Some(accessor) = gradle_project_accessor(module_path) {
            gradle_accessor_candidates
                .entry(accessor)
                .or_default()
                .push((module_name.clone(), *module_id));
        }
    }
    for candidates in gradle_accessor_candidates.values_mut() {
        candidates.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        candidates.dedup_by_key(|(_, module_id)| *module_id);
    }

    // Swift dependencies refer to targets by bare name, across manifests; a
    // manifest's own targets are identified by their source directory.
    let mut swift_modules = SwiftModuleIds::default();
    {
        let mut stmt =
            conn.prepare("SELECT name, path, id FROM modules WHERE kind IN ('spm', 'tuist')")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (name, path, id) = row?;
            swift_modules
                .by_target
                .entry(swift_target_name(&name).to_string())
                .or_default()
                .push(id);
            swift_modules.by_path.entry(path).or_insert(id);
        }
    }

    if progress {
        eprintln!("Found {} modules in index", module_ids.len());
    }

    let mut dep_count = 0;
    let tx = conn.transaction()?;

    // Clear existing dependencies
    tx.execute("DELETE FROM module_deps", [])?;

    {
        let mut dep_stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO module_deps (module_id, dep_module_id, dep_kind) VALUES (?1, ?2, ?3)"
        )?;

        // Maven dependency regex: <dependency>...<artifactId>name</artifactId>...</dependency>
        static MAVEN_DEP_RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?s)<dependency>.*?<artifactId>\s*([^<]+?)\s*</artifactId>.*?</dependency>",
            )
            .unwrap()
        });
        let maven_dep_re = &*MAVEN_DEP_RE;

        let mut edges: Vec<(i64, i64, String)> = {
            let num_threads = effective_num_threads();
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(num_threads)
                .stack_size(RAYON_WORKER_STACK_SIZE)
                .build()
                .map_err(|e| anyhow::anyhow!("Failed to build thread pool: {}", e))?;
            let root_buf = root.to_path_buf();
            let mono_root = mono_root.clone();
            let module_ids = Arc::new(module_ids.clone());
            let gradle_accessor_candidates = Arc::new(gradle_accessor_candidates);
            let swift_modules = Arc::new(swift_modules);
            let ambiguous_gradle_refs = Arc::new(Mutex::new(std::collections::BTreeMap::<
                String,
                Vec<String>,
            >::new()));

            let edges = pool.install(|| {
                gradle_files
                    .par_iter()
                    .flat_map_iter(|path| {
                        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        let parent = match path.parent() {
                            Some(p) => p,
                            None => return Vec::new(),
                        };

                        if swift_manifest_kind(file_name).is_some() {
                            return swift_manifest_edges(path, parent, &root_buf, &swift_modules);
                        }

                        let source_module_name: String = match file_name {
                            "ya.make" => {
                                let rel = if let Some(ref mono) = mono_root {
                                    parent.strip_prefix(mono).ok()
                                } else {
                                    None
                                }
                                .or_else(|| parent.strip_prefix(&root_buf).ok())
                                .map(|p| p.to_path_buf())
                                .unwrap_or_else(|| parent.to_path_buf());
                                rel.to_string_lossy().replace('\\', "/")
                            }
                            "pyproject.toml" | "setup.py" | "setup.cfg" => {
                                let module_path = parent
                                    .strip_prefix(&root_buf)
                                    .unwrap_or(parent)
                                    .to_string_lossy()
                                    .to_string();
                                if module_path.is_empty() {
                                    if file_name == "pyproject.toml" {
                                        fs::read_to_string(path)
                                            .ok()
                                            .as_deref()
                                            .and_then(extract_python_module_name)
                                            .unwrap_or_else(|| {
                                                root_buf
                                                    .file_name()
                                                    .and_then(|n| n.to_str())
                                                    .unwrap_or("root")
                                                    .to_string()
                                            })
                                    } else {
                                        root_buf
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("root")
                                            .to_string()
                                    }
                                } else {
                                    module_path.replace('/', ".")
                                }
                            }
                            _ => parent
                                .strip_prefix(&root_buf)
                                .unwrap_or(parent)
                                .to_string_lossy()
                                .replace('/', "."),
                        };

                        let module_id = match module_ids.get(&source_module_name) {
                            Some(&id) => id,
                            None => return Vec::new(),
                        };

                        let content = match fs::read_to_string(path) {
                            Ok(c) => c,
                            Err(_) => return Vec::new(),
                        };

                        let mut edges = Vec::new();
                        match file_name {
                            "pom.xml" => {
                                for caps in maven_dep_re.captures_iter(&content) {
                                    let artifact_id = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                                    for (mod_name, &mod_id) in module_ids.iter() {
                                        let last_segment =
                                            mod_name.rsplit('.').next().unwrap_or(mod_name);
                                        if last_segment == artifact_id {
                                            edges.push((module_id, mod_id, "compile".to_string()));
                                        }
                                    }
                                }
                            }
                            "ya.make" => {
                                for caps in peerdir_re.captures_iter(&content) {
                                    let raw = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                                    for token in raw.split_ascii_whitespace() {
                                        let dep_name = token.trim_end_matches(',').trim();
                                        if dep_name.is_empty() || dep_name.starts_with('#') {
                                            continue;
                                        }
                                        let dep_name = dep_name.replace('\\', "/");
                                        if let Some(&dep_id) = module_ids.get(&dep_name) {
                                            edges.push((module_id, dep_id, "peerdir".to_string()));
                                        }
                                    }
                                }
                            }
                            "pyproject.toml" => {
                                for caps in py_project_deps_re.captures_iter(&content) {
                                    let body = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                                    for raw in extract_py_list_strings(body) {
                                        let dep_name = strip_py_version(&raw);
                                        if let Some(&dep_id) = module_ids.get(&dep_name) {
                                            edges.push((module_id, dep_id, "compile".to_string()));
                                        }
                                    }
                                }
                                if let Some(caps) = py_poetry_section_re.captures(&content) {
                                    let section = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                                    for line in section.lines() {
                                        let line = line.trim();
                                        if line.is_empty()
                                            || line.starts_with('#')
                                            || line.starts_with('[')
                                        {
                                            continue;
                                        }
                                        if let Some(eq_pos) = line.find('=') {
                                            let dep_name = line[..eq_pos]
                                                .trim()
                                                .trim_matches('"')
                                                .trim_matches('\'');
                                            if dep_name == "python" || dep_name.is_empty() {
                                                continue;
                                            }
                                            if let Some(&dep_id) = module_ids.get(dep_name) {
                                                edges.push((
                                                    module_id,
                                                    dep_id,
                                                    "compile".to_string(),
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            "setup.py" | "setup.cfg" => {
                                for caps in py_setup_deps_re.captures_iter(&content) {
                                    let body = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                                    for raw in extract_py_list_strings(body) {
                                        let dep_name = strip_py_version(&raw);
                                        if let Some(&dep_id) = module_ids.get(&dep_name) {
                                            edges.push((module_id, dep_id, "compile".to_string()));
                                        }
                                    }
                                }
                            }
                            _ => {
                                let mut inserted: std::collections::HashSet<(i64, i64)> =
                                    std::collections::HashSet::new();
                                let resolve_accessor =
                                    |accessor: &str| match resolve_gradle_module_id(
                                        accessor,
                                        &module_ids,
                                        &gradle_accessor_candidates,
                                    ) {
                                        Ok(module_id) => module_id,
                                        Err(candidates) => {
                                            ambiguous_gradle_refs
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                                .entry(accessor.to_string())
                                                .or_insert(candidates);
                                            None
                                        }
                                    };
                                for caps in projects_dep_re.captures_iter(&content) {
                                    let dep_kind =
                                        caps.get(1).map(|m| m.as_str()).unwrap_or("implementation");
                                    let dep_name = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                                    if let Some(dep_id) = resolve_accessor(dep_name) {
                                        if inserted.insert((module_id, dep_id)) {
                                            edges.push((module_id, dep_id, dep_kind.to_string()));
                                        }
                                    }
                                }
                                for caps in gradle_project_re.captures_iter(&content) {
                                    let dep_kind =
                                        caps.get(1).map(|m| m.as_str()).unwrap_or("implementation");
                                    let dep_path = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                                    let dep_name =
                                        dep_path.trim_start_matches(':').replace(':', ".");
                                    if let Some(&dep_id) = module_ids.get(&dep_name) {
                                        if inserted.insert((module_id, dep_id)) {
                                            edges.push((module_id, dep_id, dep_kind.to_string()));
                                        }
                                    }
                                }
                                for (b_start, b_end) in find_forma_deps_blocks(&content) {
                                    let block = strip_kt_line_comments(&content[b_start..b_end]);
                                    for caps in project_only_re.captures_iter(&block) {
                                        let dep_path =
                                            caps.get(1).map(|m| m.as_str()).unwrap_or("");
                                        let dep_name =
                                            dep_path.trim_start_matches(':').replace(':', ".");
                                        if let Some(&dep_id) = module_ids.get(&dep_name) {
                                            if inserted.insert((module_id, dep_id)) {
                                                edges.push((
                                                    module_id,
                                                    dep_id,
                                                    "implementation".to_string(),
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        edges
                    })
                    .collect()
            });

            let ambiguous_gradle_refs = ambiguous_gradle_refs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (accessor, candidates) in ambiguous_gradle_refs.iter() {
                eprintln!(
                    "Warning: ambiguous Gradle project accessor `projects.{}` matches modules {}; dependency skipped",
                    accessor,
                    candidates.join(", ")
                );
            }

            edges
        };

        edges.sort_unstable();
        edges.dedup();

        for (module_id, dep_id, dep_kind) in edges {
            dep_stmt.execute(rusqlite::params![module_id, dep_id, dep_kind])?;
            dep_count += 1;
        }
    }

    db::mark_modules_indexed(&tx)?;
    tx.commit()?;

    Ok(dep_count)
}

#[derive(Default)]
struct SwiftModuleIds {
    by_target: HashMap<String, Vec<i64>>,
    by_path: HashMap<String, i64>,
}

/// Dependency edges declared by the targets of one Swift manifest. A
/// dependency resolves to a target of the same manifest first, then to the
/// only workspace target with that name; ambiguous or external names are skipped.
fn swift_manifest_edges(
    manifest: &Path,
    manifest_dir: &Path,
    root: &Path,
    modules: &SwiftModuleIds,
) -> Vec<(i64, i64, String)> {
    let Ok(content) = fs::read_to_string(manifest) else {
        return Vec::new();
    };
    let targets = swift_manifest::parse_manifest(&content).targets;
    let local_id = |target: &swift_manifest::ManifestTarget| {
        let dir = swift_manifest::target_dir(manifest_dir, target);
        let rel = dir.strip_prefix(root).unwrap_or(&dir).to_string_lossy();
        modules.by_path.get(rel.as_ref()).copied()
    };

    let mut edges = Vec::new();
    for target in &targets {
        let Some(module_id) = local_id(target) else {
            continue;
        };
        for dep in &target.dependencies {
            let local = targets
                .iter()
                .find(|t| t.name == dep.name)
                .and_then(local_id);
            let dep_id =
                local.or_else(
                    || match modules.by_target.get(&dep.name).map(Vec::as_slice) {
                        Some([only]) => Some(*only),
                        _ => None,
                    },
                );
            if let Some(dep_id) = dep_id.filter(|id| *id != module_id) {
                edges.push((module_id, dep_id, dep.kind.clone()));
            }
        }
    }
    edges
}

/// Get dependencies of a module
pub fn get_module_deps(
    conn: &Connection,
    module_name: &str,
) -> Result<Vec<(String, String, String)>> {
    // Returns (dep_module_name, dep_module_path, dep_kind)
    let mut stmt = conn.prepare(
        r#"
        SELECT m2.name, m2.path, md.dep_kind
        FROM module_deps md
        JOIN modules m1 ON md.module_id = m1.id
        JOIN modules m2 ON md.dep_module_id = m2.id
        WHERE m1.name = ?1 OR m1.path = ?1
        ORDER BY md.dep_kind, m2.name
        "#,
    )?;

    let results = stmt
        .query_map(rusqlite::params![module_name], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Get modules that depend on this module
pub fn get_module_dependents(
    conn: &Connection,
    module_name: &str,
) -> Result<Vec<(String, String, String)>> {
    // Returns (dependent_module_name, dependent_module_path, dep_kind)
    let mut stmt = conn.prepare(
        r#"
        SELECT m1.name, m1.path, md.dep_kind
        FROM module_deps md
        JOIN modules m1 ON md.module_id = m1.id
        JOIN modules m2 ON md.dep_module_id = m2.id
        WHERE m2.name = ?1 OR m2.path = ?1
        ORDER BY md.dep_kind, m1.name
        "#,
    )?;

    let results = stmt
        .query_map(rusqlite::params![module_name], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(results)
}

/// Parsed XML usage
#[derive(Debug)]
pub struct XmlUsage {
    pub file_path: String,
    pub line: usize,
    pub class_name: String,
    pub usage_type: String,
    pub element_id: Option<String>,
}

/// Index XML layouts for class usages
pub fn index_xml_usages(
    conn: &mut Connection,
    root: &Path,
    xml_layout_files: &[PathBuf],
    progress: bool,
) -> Result<usize> {
    let module_lookup = ModuleLookup::from_db(conn)?;

    // Regex for class names in XML
    // Full class name: <com.example.MyView ...>
    static FULL_CLASS_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"<([a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*)*\.[A-Z][a-zA-Z0-9_]*)").unwrap()
    });

    let full_class_re = &*FULL_CLASS_RE;
    // view class="..." or fragment android:name="..."
    static CLASS_ATTR_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:class|android:name)\s*=\s*["']([a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*)*\.[A-Z][a-zA-Z0-9_]*)["']"#).unwrap()
    });

    let class_attr_re = &*CLASS_ATTR_RE;
    // android:id="@+id/xxx"
    static ID_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"android:id\s*=\s*["']@\+?id/([^"']+)["']"#).unwrap());

    let id_re = &*ID_RE;

    if progress {
        eprintln!(
            "Found {} XML layout files to index...",
            xml_layout_files.len()
        );
    }

    let tx = conn.transaction()?;

    // Clear existing XML usages
    tx.execute("DELETE FROM xml_usages", [])?;

    let mut count = 0;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO xml_usages (module_id, file_path, line, class_name, usage_type, element_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
        )?;

        let usage_rows: Vec<(
            Option<i64>,
            String,
            i64,
            String,
            &'static str,
            Option<String>,
        )> = {
            let num_threads = effective_num_threads();
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(num_threads)
                .stack_size(RAYON_WORKER_STACK_SIZE)
                .build()
                .map_err(|e| anyhow::anyhow!("Failed to build thread pool: {}", e))?;
            let root_buf = root.to_path_buf();
            let module_lookup = module_lookup.clone();

            pool.install(|| {
                xml_layout_files
                    .par_iter()
                    .flat_map_iter(|xml_path| {
                        let rel_path = xml_path
                            .strip_prefix(&root_buf)
                            .unwrap_or(xml_path)
                            .to_string_lossy()
                            .to_string();
                        let module_id = module_lookup.find(&rel_path);
                        let content = match fs::read_to_string(xml_path) {
                            Ok(content) => content,
                            Err(_) => return Vec::new(),
                        };

                        let mut rows = Vec::new();
                        for (line_idx, line) in content.lines().enumerate() {
                            if !line.contains('.')
                                && !line.contains("class")
                                && !line.contains("android:name")
                            {
                                continue;
                            }

                            let line_num = line_idx as i64 + 1;
                            let element_id = id_re
                                .captures(line)
                                .map(|c| c.get(1).unwrap().as_str().to_string());

                            if line.contains('<') && line.contains('.') {
                                for caps in full_class_re.captures_iter(line) {
                                    rows.push((
                                        module_id,
                                        rel_path.clone(),
                                        line_num,
                                        caps.get(1).unwrap().as_str().to_string(),
                                        "view_tag",
                                        element_id.clone(),
                                    ));
                                }
                            }

                            if line.contains("class") || line.contains("android:name") {
                                let usage_type = if line.contains("<fragment")
                                    || line.contains("android:name")
                                {
                                    "fragment"
                                } else {
                                    "view_class_attr"
                                };
                                for caps in class_attr_re.captures_iter(line) {
                                    rows.push((
                                        module_id,
                                        rel_path.clone(),
                                        line_num,
                                        caps.get(1).unwrap().as_str().to_string(),
                                        usage_type,
                                        element_id.clone(),
                                    ));
                                }
                            }
                        }
                        rows
                    })
                    .collect()
            })
        };

        for (module_id, rel_path, line_num, class_name, usage_type, element_id) in usage_rows {
            stmt.execute(rusqlite::params![
                module_id, rel_path, line_num, class_name, usage_type, element_id
            ])?;
            count += 1;
        }
    }

    tx.commit()?;

    Ok(count)
}

/// Resource type
#[derive(Debug, Clone, PartialEq)]
pub enum ResourceType {
    Drawable,
    String,
    Color,
    Dimen,
    Style,
    Layout,
    Id,
    Mipmap,
    Other(String),
}

impl ResourceType {
    pub fn as_str(&self) -> &str {
        match self {
            ResourceType::Drawable => "drawable",
            ResourceType::String => "string",
            ResourceType::Color => "color",
            ResourceType::Dimen => "dimen",
            ResourceType::Style => "style",
            ResourceType::Layout => "layout",
            ResourceType::Id => "id",
            ResourceType::Mipmap => "mipmap",
            ResourceType::Other(s) => s,
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "drawable" => ResourceType::Drawable,
            "string" => ResourceType::String,
            "color" => ResourceType::Color,
            "dimen" => ResourceType::Dimen,
            "style" => ResourceType::Style,
            "layout" => ResourceType::Layout,
            "id" => ResourceType::Id,
            "mipmap" => ResourceType::Mipmap,
            other => ResourceType::Other(other.to_string()),
        }
    }
}

/// Index Android resources (drawable, string, color, etc.)
pub fn index_resources(
    conn: &mut Connection,
    root: &Path,
    res_files: &[PathBuf],
    progress: bool,
) -> Result<(usize, usize)> {
    let module_lookup = ModuleLookup::from_db(conn)?;

    if progress {
        eprintln!("Found {} resource files to analyze...", res_files.len());
    }

    let tx = conn.transaction()?;

    // Clear existing resources
    tx.execute("DELETE FROM resource_usages", [])?;
    tx.execute("DELETE FROM resources", [])?;

    let mut resource_count = 0;
    let mut usage_count = 0;

    // Regex for resource references
    static R_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"R\.(drawable|string|color|dimen|style|layout|id|mipmap)\.([a-zA-Z_][a-zA-Z0-9_]*)",
        )
        .unwrap()
    });

    let r_ref_re = &*R_REF_RE;
    static XML_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"@(drawable|string|color|dimen|style|layout|id|mipmap)/([a-zA-Z_][a-zA-Z0-9_]*)"#,
        )
        .unwrap()
    });

    let xml_ref_re = &*XML_REF_RE;

    // Resource definitions regex for values/*.xml
    static STRING_DEF_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<string\s+name="([^"]+)""#).unwrap());

    let string_def_re = &*STRING_DEF_RE;
    static COLOR_DEF_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<color\s+name="([^"]+)""#).unwrap());

    let color_def_re = &*COLOR_DEF_RE;
    static DIMEN_DEF_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<dimen\s+name="([^"]+)""#).unwrap());

    let dimen_def_re = &*DIMEN_DEF_RE;
    static STYLE_DEF_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<style\s+name="([^"]+)""#).unwrap());

    let style_def_re = &*STYLE_DEF_RE;

    {
        let mut res_stmt = tx.prepare_cached(
            "INSERT INTO resources (module_id, type, name, file_path, line) VALUES (?1, ?2, ?3, ?4, ?5)"
        )?;

        // First pass: index resource definitions
        for res_path in res_files {
            let rel_path = res_path
                .strip_prefix(root)
                .unwrap_or(res_path)
                .to_string_lossy()
                .to_string();

            let module_id = module_lookup.find(&rel_path);

            // Drawable files
            if rel_path.contains("/drawable") || rel_path.contains("/mipmap") {
                if let Some(name) = res_path.file_stem().and_then(|n| n.to_str()) {
                    let res_type = if rel_path.contains("/mipmap") {
                        "mipmap"
                    } else {
                        "drawable"
                    };
                    res_stmt.execute(rusqlite::params![module_id, res_type, name, rel_path, 1])?;
                    resource_count += 1;
                }
            }

            // Layout files
            if rel_path.contains("/layout") && rel_path.ends_with(".xml") {
                if let Some(name) = res_path.file_stem().and_then(|n| n.to_str()) {
                    res_stmt.execute(rusqlite::params![module_id, "layout", name, rel_path, 1])?;
                    resource_count += 1;
                }
            }

            // Values files (strings, colors, dimens, styles)
            if rel_path.contains("/values") && rel_path.ends_with(".xml") {
                if let Ok(content) = fs::read_to_string(res_path) {
                    for (line_num, line) in content.lines().enumerate() {
                        let line_num = line_num + 1;

                        if let Some(caps) = string_def_re.captures(line) {
                            let name = caps.get(1).unwrap().as_str();
                            res_stmt.execute(rusqlite::params![
                                module_id,
                                "string",
                                name,
                                rel_path,
                                line_num as i64
                            ])?;
                            resource_count += 1;
                        }
                        if let Some(caps) = color_def_re.captures(line) {
                            let name = caps.get(1).unwrap().as_str();
                            res_stmt.execute(rusqlite::params![
                                module_id,
                                "color",
                                name,
                                rel_path,
                                line_num as i64
                            ])?;
                            resource_count += 1;
                        }
                        if let Some(caps) = dimen_def_re.captures(line) {
                            let name = caps.get(1).unwrap().as_str();
                            res_stmt.execute(rusqlite::params![
                                module_id,
                                "dimen",
                                name,
                                rel_path,
                                line_num as i64
                            ])?;
                            resource_count += 1;
                        }
                        if let Some(caps) = style_def_re.captures(line) {
                            let name = caps.get(1).unwrap().as_str();
                            res_stmt.execute(rusqlite::params![
                                module_id,
                                "style",
                                name,
                                rel_path,
                                line_num as i64
                            ])?;
                            resource_count += 1;
                        }
                    }
                }
            }
        }
    }

    // Build resource ID map: type -> name -> id (two-level for allocation-free lookup)
    let resource_ids: std::collections::HashMap<String, std::collections::HashMap<String, i64>> = {
        let mut stmt = tx.prepare("SELECT id, type, name FROM resources")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut map: std::collections::HashMap<String, std::collections::HashMap<String, i64>> =
            std::collections::HashMap::new();
        for row in rows {
            let (id, res_type, name) = row?;
            map.entry(res_type).or_default().insert(name, id);
        }
        map
    };

    // Second pass: index resource usages
    {
        let mut usage_stmt = tx.prepare_cached(
            "INSERT INTO resource_usages (resource_id, usage_file, usage_line, usage_type) VALUES (?1, ?2, ?3, ?4)"
        )?;

        // Query code files from DB instead of walking filesystem again
        let code_rel_paths: Vec<String> = {
            let mut stmt = tx.prepare("SELECT path FROM files WHERE path LIKE '%.kt' OR path LIKE '%.java' OR path LIKE '%.xml'")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        if progress {
            eprintln!("Scanning resource usages in parallel...");
        }

        let num_threads = effective_num_threads();

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .stack_size(RAYON_WORKER_STACK_SIZE)
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build thread pool: {}", e))?;

        let root_buf = root.to_path_buf();
        let resource_ids = Arc::new(resource_ids);
        let usage_batches: Vec<Vec<(i64, String, i64, &'static str)>> = pool.install(|| {
            code_rel_paths
                .par_iter()
                .map(|rel_path| {
                    let file_path = root_buf.join(rel_path);
                    let content = match fs::read_to_string(file_path) {
                        Ok(content) => content,
                        Err(_) => return Vec::new(),
                    };

                    let is_xml = rel_path.ends_with(".xml");
                    let mut usages = Vec::new();

                    for (line_idx, line) in content.lines().enumerate() {
                        let line_num = line_idx as i64 + 1;

                        if !is_xml && line.contains("R.") {
                            for caps in r_ref_re.captures_iter(line) {
                                let res_type = caps.get(1).unwrap().as_str();
                                let res_name = caps.get(2).unwrap().as_str();

                                if let Some(&resource_id) =
                                    resource_ids.get(res_type).and_then(|m| m.get(res_name))
                                {
                                    usages.push((resource_id, rel_path.clone(), line_num, "code"));
                                }
                            }
                        }

                        if line.contains('@') {
                            for caps in xml_ref_re.captures_iter(line) {
                                let res_type = caps.get(1).unwrap().as_str();
                                let res_name = caps.get(2).unwrap().as_str();

                                if let Some(&resource_id) =
                                    resource_ids.get(res_type).and_then(|m| m.get(res_name))
                                {
                                    usages.push((resource_id, rel_path.clone(), line_num, "xml"));
                                }
                            }
                        }
                    }

                    usages
                })
                .collect()
        });

        for batch in usage_batches {
            for (resource_id, rel_path, line_num, usage_type) in batch {
                usage_stmt.execute(rusqlite::params![
                    resource_id,
                    rel_path,
                    line_num,
                    usage_type
                ])?;
                usage_count += 1;
            }
        }
    }

    tx.commit()?;

    Ok((resource_count, usage_count))
}

/// Build transitive dependencies cache
pub fn build_transitive_deps(conn: &mut Connection, progress: bool) -> Result<usize> {
    // Get all direct dependencies
    let direct_deps: Vec<(i64, i64, String)> = {
        let mut stmt =
            conn.prepare("SELECT module_id, dep_module_id, dep_kind FROM module_deps")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    // Get module names
    let module_names: std::collections::HashMap<i64, String> = {
        let mut stmt = conn.prepare("SELECT id, name FROM modules")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let (id, name) = row?;
            map.insert(id, name);
        }
        map
    };

    // Build adjacency list (only api dependencies create transitive access)
    let mut api_deps: std::collections::HashMap<i64, Vec<i64>> = std::collections::HashMap::new();
    for (module_id, dep_id, dep_kind) in &direct_deps {
        if dep_kind == "api" {
            api_deps.entry(*module_id).or_default().push(*dep_id);
        }
    }

    let tx = conn.transaction()?;

    // Clear existing
    tx.execute("DELETE FROM transitive_deps", [])?;

    let mut count = 0;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO transitive_deps (module_id, dependency_id, depth, path) VALUES (?1, ?2, ?3, ?4)"
        )?;

        let unknown = "?";

        // For each module, BFS to find all transitive dependencies
        for (module_id, dep_id, _) in &direct_deps {
            let mod_name = module_names
                .get(module_id)
                .map(|s| s.as_str())
                .unwrap_or(unknown);
            let dep_name = module_names
                .get(dep_id)
                .map(|s| s.as_str())
                .unwrap_or(unknown);

            // Direct dependency
            let path = format!("{} -> {}", mod_name, dep_name);
            stmt.execute(rusqlite::params![module_id, dep_id, 1, path])?;
            count += 1;

            // BFS for transitive (only through api deps)
            let mut visited: std::collections::HashSet<i64> = std::collections::HashSet::new();
            visited.insert(*dep_id);
            let mut queue: std::collections::VecDeque<(i64, usize, String)> =
                std::collections::VecDeque::new();

            // Add api dependencies of dep_id
            if let Some(next_deps) = api_deps.get(dep_id) {
                for &next_dep in next_deps {
                    let next_name = module_names
                        .get(&next_dep)
                        .map(|s| s.as_str())
                        .unwrap_or(unknown);
                    let next_path = format!("{} -> {} -> {}", mod_name, dep_name, next_name);
                    queue.push_back((next_dep, 2, next_path));
                }
            }

            while let Some((trans_dep, depth, path)) = queue.pop_front() {
                if visited.contains(&trans_dep) || depth > 5 {
                    continue;
                }
                visited.insert(trans_dep);

                stmt.execute(rusqlite::params![module_id, trans_dep, depth as i64, path])?;
                count += 1;

                // Continue BFS
                if let Some(next_deps) = api_deps.get(&trans_dep) {
                    for &next_dep in next_deps {
                        if !visited.contains(&next_dep) {
                            let next_name = module_names
                                .get(&next_dep)
                                .map(|s| s.as_str())
                                .unwrap_or(unknown);
                            let next_path = format!("{} -> {}", path, next_name);
                            queue.push_back((next_dep, depth + 1, next_path));
                        }
                    }
                }
            }
        }
    }

    tx.commit()?;

    if progress {
        eprintln!("Built {} transitive dependency entries", count);
    }

    Ok(count)
}

/// Parsed iOS Storyboard/XIB usage
#[derive(Debug)]
pub struct StoryboardUsage {
    pub file_path: String,
    pub line: usize,
    pub class_name: String,
    pub usage_type: String, // "viewController", "view", "cell", "segue"
    pub storyboard_id: Option<String>,
}

/// Index iOS storyboard and XIB files for class usages
pub fn index_storyboard_usages(
    conn: &mut Connection,
    root: &Path,
    storyboard_files: &[PathBuf],
    progress: bool,
) -> Result<usize> {
    let module_lookup = ModuleLookup::from_db(conn)?;

    // Regex for customClass in storyboards/xibs
    // <viewController customClass="MyViewController" ...>
    static CUSTOM_CLASS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"customClass\s*=\s*["']([A-Z][a-zA-Z0-9_]+)["']"#).unwrap());

    let custom_class_re = &*CUSTOM_CLASS_RE;
    // storyboardIdentifier="..."
    static STORYBOARD_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:storyboardIdentifier|identifier)\s*=\s*["']([^"']+)["']"#).unwrap()
    });

    let storyboard_id_re = &*STORYBOARD_ID_RE;

    if progress {
        eprintln!(
            "Found {} storyboard/xib files to index...",
            storyboard_files.len()
        );
    }

    let tx = conn.transaction()?;

    // Clear existing storyboard usages
    tx.execute("DELETE FROM storyboard_usages", [])?;

    let mut count = 0;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO storyboard_usages (module_id, file_path, line, class_name, usage_type, storyboard_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
        )?;

        for sb_path in storyboard_files {
            let rel_path = sb_path
                .strip_prefix(root)
                .unwrap_or(sb_path)
                .to_string_lossy()
                .to_string();

            // Find module for this file
            let module_id = module_lookup.find(&rel_path);

            if let Ok(content) = fs::read_to_string(sb_path) {
                for (line_num, line) in content.lines().enumerate() {
                    let line_num = line_num + 1;

                    // Extract storyboard identifier if present
                    let sb_id = storyboard_id_re
                        .captures(line)
                        .map(|c| c.get(1).unwrap().as_str().to_string());

                    // Extract custom classes
                    if let Some(caps) = custom_class_re.captures(line) {
                        let class_name = caps.get(1).unwrap().as_str();

                        // Determine usage type based on element
                        let usage_type = if line.contains("<viewController")
                            || line.contains("<tableViewController")
                            || line.contains("<collectionViewController")
                            || line.contains("<navigationController")
                            || line.contains("<tabBarController")
                        {
                            "viewController"
                        } else if line.contains("<tableViewCell")
                            || line.contains("<collectionViewCell")
                        {
                            "cell"
                        } else if line.contains("<view") || line.contains("<View") {
                            "view"
                        } else {
                            "other"
                        };

                        stmt.execute(rusqlite::params![
                            module_id,
                            rel_path,
                            line_num as i64,
                            class_name,
                            usage_type,
                            sb_id
                        ])?;
                        count += 1;
                    }
                }
            }
        }
    }

    tx.commit()?;

    if progress {
        eprintln!("Indexed {} storyboard/xib class usages", count);
    }

    Ok(count)
}

/// iOS Asset type
#[derive(Debug, Clone, PartialEq)]
pub enum IosAssetType {
    ImageSet,
    ColorSet,
    AppIcon,
    LaunchImage,
    DataSet,
    Other(String),
}

impl IosAssetType {
    pub fn as_str(&self) -> &str {
        match self {
            IosAssetType::ImageSet => "imageset",
            IosAssetType::ColorSet => "colorset",
            IosAssetType::AppIcon => "appiconset",
            IosAssetType::LaunchImage => "launchimage",
            IosAssetType::DataSet => "dataset",
            IosAssetType::Other(s) => s,
        }
    }

    pub fn from_extension(ext: &str) -> Self {
        match ext {
            "imageset" => IosAssetType::ImageSet,
            "colorset" => IosAssetType::ColorSet,
            "appiconset" => IosAssetType::AppIcon,
            "launchimage" => IosAssetType::LaunchImage,
            "dataset" => IosAssetType::DataSet,
            other => IosAssetType::Other(other.to_string()),
        }
    }
}

/// Index iOS Assets.xcassets
pub fn index_ios_assets(
    conn: &mut Connection,
    root: &Path,
    xcassets_dirs: &[PathBuf],
    progress: bool,
) -> Result<(usize, usize)> {
    use ignore::WalkBuilder;

    let module_lookup = ModuleLookup::from_db(conn)?;

    if progress {
        eprintln!("Found {} .xcassets directories...", xcassets_dirs.len());
    }

    let tx = conn.transaction()?;

    // Clear existing iOS assets
    tx.execute("DELETE FROM ios_asset_usages", [])?;
    tx.execute("DELETE FROM ios_assets", [])?;

    let mut asset_count = 0;
    let mut usage_count = 0;

    {
        let mut asset_stmt = tx.prepare_cached(
            "INSERT INTO ios_assets (module_id, type, name, file_path) VALUES (?1, ?2, ?3, ?4)",
        )?;

        // Index assets from .xcassets directories
        for xcassets_dir in xcassets_dirs {
            let rel_xcassets = xcassets_dir
                .strip_prefix(root)
                .unwrap_or(xcassets_dir)
                .to_string_lossy()
                .to_string();

            let module_id = module_lookup.find(&rel_xcassets);

            // Walk inside xcassets to find imagesets, colorsets, etc.
            let inner_walker = WalkBuilder::new(xcassets_dir).hidden(false).build();

            for entry in inner_walker {
                if let Ok(entry) = entry {
                    let path = entry.path();
                    if path.is_dir() {
                        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                            if matches!(
                                ext,
                                "imageset" | "colorset" | "appiconset" | "launchimage" | "dataset"
                            ) {
                                if let Some(name) = path.file_stem().and_then(|n| n.to_str()) {
                                    let rel_path = path
                                        .strip_prefix(root)
                                        .unwrap_or(path)
                                        .to_string_lossy()
                                        .to_string();

                                    let asset_type = IosAssetType::from_extension(ext);
                                    asset_stmt.execute(rusqlite::params![
                                        module_id,
                                        asset_type.as_str(),
                                        name,
                                        rel_path
                                    ])?;
                                    asset_count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Build asset ID map
    let asset_ids: std::collections::HashMap<String, i64> = {
        let mut stmt = tx.prepare("SELECT id, name FROM ios_assets")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(0)?))
        })?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let (name, id) = row?;
            map.insert(name, id);
        }
        map
    };

    // Index asset usages in Swift code
    // UIImage(named: "assetName") or Image("assetName") or Color("colorName")
    static SWIFT_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:UIImage\s*\(\s*named:\s*["']|Image\s*\(\s*["']|\.image\s*\(\s*named:\s*["'])([^"']+)["']"#).unwrap()
    });

    let swift_image_re = &*SWIFT_IMAGE_RE;
    static SWIFT_COLOR_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:UIColor\s*\(\s*named:\s*["']|Color\s*\(\s*["'])([^"']+)["']"#).unwrap()
    });

    let swift_color_re = &*SWIFT_COLOR_RE;

    {
        let mut usage_stmt = tx.prepare_cached(
            "INSERT INTO ios_asset_usages (asset_id, usage_file, usage_line, usage_type) VALUES (?1, ?2, ?3, ?4)"
        )?;

        // Query swift files from DB instead of walking filesystem again
        let swift_rel_paths: Vec<String> = {
            let mut stmt = tx.prepare("SELECT path FROM files WHERE path LIKE '%.swift'")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };

        for rel_path in &swift_rel_paths {
            let file_path = root.join(rel_path);

            if let Ok(content) = fs::read_to_string(file_path) {
                for (line_num, line) in content.lines().enumerate() {
                    let line_num = line_num + 1;

                    // Image references
                    for caps in swift_image_re.captures_iter(line) {
                        let asset_name = caps.get(1).unwrap().as_str();
                        if let Some(&asset_id) = asset_ids.get(asset_name) {
                            usage_stmt.execute(rusqlite::params![
                                asset_id,
                                rel_path,
                                line_num as i64,
                                "code"
                            ])?;
                            usage_count += 1;
                        }
                    }

                    // Color references
                    for caps in swift_color_re.captures_iter(line) {
                        let asset_name = caps.get(1).unwrap().as_str();
                        if let Some(&asset_id) = asset_ids.get(asset_name) {
                            usage_stmt.execute(rusqlite::params![
                                asset_id,
                                rel_path,
                                line_num as i64,
                                "code"
                            ])?;
                            usage_count += 1;
                        }
                    }
                }
            }
        }
    }

    tx.commit()?;

    if progress {
        eprintln!("Indexed {} iOS assets, {} usages", asset_count, usage_count);
    }

    Ok((asset_count, usage_count))
}

/// Index CocoaPods and Carthage dependencies
pub fn index_ios_package_managers(conn: &Connection, root: &Path, progress: bool) -> Result<usize> {
    let mut count = 0;

    // CocoaPods: Podfile
    let podfile = root.join("Podfile");
    if podfile.exists() {
        if let Ok(content) = fs::read_to_string(&podfile) {
            // pod 'PodName', '~> 1.0'
            static POD_RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r#"pod\s+['"]([^'"]+)['"]"#).unwrap());

            let pod_re = &*POD_RE;

            for caps in pod_re.captures_iter(&content) {
                let pod_name = caps.get(1).unwrap().as_str();
                conn.execute(
                    "INSERT OR IGNORE INTO modules (name, path, kind) VALUES (?1, ?2, ?3)",
                    rusqlite::params![format!("pod.{}", pod_name), "Pods", "cocoapods"],
                )?;
                count += 1;
            }
        }
    }

    // Podfile.lock for exact versions
    let podfile_lock = root.join("Podfile.lock");
    if podfile_lock.exists() {
        if let Ok(content) = fs::read_to_string(&podfile_lock) {
            // PODS:
            //   - PodName (1.0.0)
            static POD_LOCK_RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r#"^\s+-\s+([A-Za-z0-9_-]+)\s+\("#).unwrap());

            let pod_lock_re = &*POD_LOCK_RE;

            for line in content.lines() {
                if let Some(caps) = pod_lock_re.captures(line) {
                    let pod_name = caps.get(1).unwrap().as_str();
                    conn.execute(
                        "INSERT OR IGNORE INTO modules (name, path, kind) VALUES (?1, ?2, ?3)",
                        rusqlite::params![format!("pod.{}", pod_name), "Pods", "cocoapods"],
                    )?;
                    count += 1;
                }
            }
        }
    }

    // Carthage: Cartfile
    let cartfile = root.join("Cartfile");
    if cartfile.exists() {
        if let Ok(content) = fs::read_to_string(&cartfile) {
            // github "owner/repo" ~> 1.0
            static CARTHAGE_RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r#"github\s+["']([^"']+)["']"#).unwrap());

            let carthage_re = &*CARTHAGE_RE;

            for caps in carthage_re.captures_iter(&content) {
                let repo = caps.get(1).unwrap().as_str();
                let name = repo.split('/').last().unwrap_or(repo);
                conn.execute(
                    "INSERT OR IGNORE INTO modules (name, path, kind) VALUES (?1, ?2, ?3)",
                    rusqlite::params![format!("carthage.{}", name), "Carthage/Build", "carthage"],
                )?;
                count += 1;
            }
        }
    }

    // Carthage.resolved for exact versions
    let cartfile_resolved = root.join("Cartfile.resolved");
    if cartfile_resolved.exists() {
        if let Ok(content) = fs::read_to_string(&cartfile_resolved) {
            static CARTHAGE_RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r#"github\s+["']([^"']+)["']"#).unwrap());

            let carthage_re = &*CARTHAGE_RE;

            for caps in carthage_re.captures_iter(&content) {
                let repo = caps.get(1).unwrap().as_str();
                let name = repo.split('/').last().unwrap_or(repo);
                conn.execute(
                    "INSERT OR IGNORE INTO modules (name, path, kind) VALUES (?1, ?2, ?3)",
                    rusqlite::params![format!("carthage.{}", name), "Carthage/Build", "carthage"],
                )?;
                count += 1;
            }
        }
    }

    if progress {
        eprintln!("Indexed {} CocoaPods/Carthage dependencies", count);
    }

    Ok(count)
}

/// Rails schema dumps under `root` (`db/schema.rb`, `db/<database>_schema.rb`)
/// that lie inside `walk_dir` and outside the configured excludes.
///
/// They are indexed even when ignore rules hide them: teams often gitignore
/// the dump because every migration regenerates it, yet it is the only place
/// that declares a model's columns. Like `node_modules` type declarations, it
/// is generated but describes code the project uses.
fn rails_schema_files(
    root: &Path,
    walk_dir: &Path,
    exclude: Option<&ignore::gitignore::Gitignore>,
) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join("db")) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "schema.rb" || name.ends_with("_schema.rb"))
        })
        .filter(|path| path.starts_with(walk_dir))
        .filter(|path| {
            exclude.is_none_or(|matcher| {
                !path.starts_with(matcher.path())
                    || !matcher.matched_path_or_any_parents(path, false).is_ignore()
            })
        })
        .collect();
    found.sort();
    found
}

fn collect_node_modules_dts_files(root: &Path) -> Vec<(PathBuf, String)> {
    let node_modules = root.join("node_modules");
    if !node_modules.exists() || !node_modules.is_dir() {
        return Vec::new();
    }

    let verbose = std::env::var("AST_INDEX_VERBOSE").is_ok();

    // Collect (resolved_dir, node_modules_prefix) pairs.
    // Resolves symlinks only at the package level (safe for pnpm).
    // E.g.: (resolved_path, "node_modules/@types/react")
    let mut pkg_map: Vec<(PathBuf, String)> = Vec::new();

    if let Ok(entries) = fs::read_dir(&node_modules) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name_str = entry.file_name().to_string_lossy().to_string();

            if name_str.starts_with('.') {
                continue;
            }

            if name_str.starts_with('@') {
                // Scoped packages: enumerate @scope/pkg
                let scope_dir = fs::canonicalize(&path).unwrap_or(path);
                if let Ok(scoped) = fs::read_dir(&scope_dir) {
                    for sub in scoped.filter_map(|e| e.ok()) {
                        let sub_name = sub.file_name().to_string_lossy().to_string();
                        let sub_resolved =
                            fs::canonicalize(sub.path()).unwrap_or_else(|_| sub.path());
                        if sub_resolved.is_dir() {
                            let prefix = format!("node_modules/{}/{}", name_str, sub_name);
                            pkg_map.push((sub_resolved, prefix));
                        }
                    }
                }
            } else {
                let resolved = fs::canonicalize(&path).unwrap_or(path);
                if resolved.is_dir() {
                    let prefix = format!("node_modules/{}", name_str);
                    pkg_map.push((resolved, prefix));
                }
            }
        }
    }

    if verbose {
        eprintln!(
            "[verbose] found {} package dirs in node_modules",
            pkg_map.len()
        );
    }

    // Walk each resolved package dir for .d.ts files.
    // follow_links=false — already resolved top-level symlinks.
    // Store (abs_path, rel_path) pairs for correct DB storage.
    // Thousands of small package walks run in parallel and are concatenated
    // in package order, so the list comes out exactly as a serial walk's.
    let per_package: Vec<Vec<(PathBuf, String)>> = pkg_map
        .par_iter()
        .map(|(pkg_dir, nm_prefix)| walk_package_dts(pkg_dir, nm_prefix))
        .collect();
    per_package.concat()
}

fn walk_package_dts(pkg_dir: &Path, nm_prefix: &str) -> Vec<(PathBuf, String)> {
    use ignore::WalkBuilder;

    let mut dts_files: Vec<(PathBuf, String)> = Vec::new();
    let mut builder = WalkBuilder::new(pkg_dir);
    builder
        .hidden(false)
        .git_ignore(false)
        .git_exclude(false)
        .follow_links(false)
        .max_depth(Some(8))
        .filter_entry(|entry| {
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                if let Some(name) = entry.file_name().to_str() {
                    if name == "node_modules" || name.starts_with('.') {
                        return false;
                    }
                }
            }
            true
        });

    for entry in builder.build().filter_map(|e| e.ok()) {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(".d.ts") && is_source_file(&entry) {
                // Map resolved path back to node_modules/... relative path
                let sub_path = path.strip_prefix(pkg_dir).unwrap_or(path).to_string_lossy();
                let rel_path = if sub_path.is_empty() || sub_path == "." {
                    nm_prefix.to_string()
                } else {
                    format!("{}/{}", nm_prefix, sub_path)
                };
                dts_files.push((path.to_path_buf(), rel_path));
            }
        }
    }
    dts_files
}

/// Index .d.ts files from node_modules (type declarations for external libraries).
/// These provide symbol definitions for imported libraries (e.g., React, lodash).
/// Only .d.ts files are indexed — not full JS/TS source from node_modules.
///
/// Handles pnpm (symlinks to store) by resolving top-level package symlinks
/// and mapping paths back to node_modules/... for storage.
/// Does NOT use follow_links to avoid loops on FUSE mounts (Arcadia).
pub fn index_node_modules_dts(conn: &mut Connection, root: &Path, progress: bool) -> Result<usize> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    let node_modules = root.join("node_modules");
    if !node_modules.exists() || !node_modules.is_dir() {
        return Ok(0);
    }

    if progress {
        eprintln!("Scanning node_modules for .d.ts type declarations...");
    }

    let walk_start = Instant::now();
    let verbose = std::env::var("AST_INDEX_VERBOSE").is_ok();
    let dts_files = collect_node_modules_dts_files(root);

    if dts_files.is_empty() {
        if verbose {
            eprintln!("[verbose] no .d.ts files found in node_modules");
        }
        return Ok(0);
    }

    if progress {
        eprintln!("Found {} .d.ts files in node_modules", dts_files.len());
    }
    if verbose {
        eprintln!(
            "[verbose] .d.ts walk completed in {:?}",
            walk_start.elapsed()
        );
    }

    // Parse in parallel and write to DB in chunks.
    // Uses parse_dts_file which takes an explicit rel_path (since real paths
    // may be in pnpm store, outside project root).
    let parsed_global = Arc::new(AtomicUsize::new(0));
    let total_files = dts_files.len();
    let chunk_size = effective_chunk_size(total_files);

    let num_threads = effective_num_threads();

    let mut total_count = 0;
    let root_path = db::normalize_root_for_storage(root);
    let diagnostics = ParseDiagnostics::default();
    parse_and_write_in_order(
        conn,
        &dts_files,
        num_threads,
        chunk_size,
        &|(abs_path, rel_path): &(PathBuf, String)| {
            let result = diagnostics.capture(
                abs_path,
                parse_dts_file(abs_path, rel_path, &root_path, &diagnostics),
            );
            let c = parsed_global.fetch_add(1, Ordering::Relaxed) + 1;
            if progress && c % 1000 == 0 {
                eprintln!("Parsed {} / {} .d.ts files...", c, total_files);
            }
            result
        },
        &mut total_count,
        |_| {},
    )?;

    diagnostics.report(progress);
    if progress {
        eprintln!("Indexed {} .d.ts files from node_modules", total_count);
    }

    Ok(total_count)
}

/// Parse a .d.ts file with an explicit relative path (for pnpm store paths)
fn parse_dts_file(
    file_path: &Path,
    rel_path: &str,
    root_path: &str,
    diagnostics: &ParseDiagnostics,
) -> Result<ParsedFile> {
    let metadata = fs::metadata(file_path)?;
    let modified = metadata
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)?;
    let mtime = modified.as_secs() as i64;
    let size = metadata.len() as i64;

    let Some(content) = diagnostics.read_source(file_path, size)? else {
        return Ok(ParsedFile {
            rel_path: rel_path.to_string(),
            root_path: root_path.to_string(),
            mtime: metadata_only_mtime(modified),
            size,
            symbols: vec![],
            qualified_names: HashMap::new(),
            refs: vec![],
            words: None,
        });
    };
    // Symbols only: a .d.ts is indexed so that a library's exported types resolve,
    // and its internal references would otherwise dominate `usages`/`refs` output
    // for common names, pushing the project's own code past the result limit.
    let mut symbols = parsers::parse_file_symbols_only(&content, parsers::FileType::TypeScript)?;
    parsers::treesitter::typescript::name_default_export(&mut symbols, rel_path);

    Ok(ParsedFile {
        rel_path: rel_path.to_string(),
        root_path: root_path.to_string(),
        mtime,
        size,
        symbols,
        qualified_names: HashMap::new(),
        refs: Vec::new(),
        words: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_detect_android_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("settings.gradle.kts"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Android);
    }

    #[test]
    fn test_detect_ios_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Package.swift"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::IOS);
    }

    #[test]
    fn test_detect_rust_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Rust);
    }

    #[test]
    fn test_detect_python_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Python);
    }

    #[test]
    fn test_detect_go_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("go.mod"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Go);
    }

    #[test]
    fn test_detect_frontend_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Frontend);
    }

    #[test]
    fn test_detect_perl_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("cpanfile"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Perl);
    }

    #[test]
    fn test_detect_mixed_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Mixed);
    }

    #[test]
    fn test_detect_bsl_project_by_file() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("module.bsl"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Bsl);
    }

    #[test]
    fn test_detect_bsl_project_edt() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/Configuration")).unwrap();
        fs::write(dir.path().join("src/Configuration/Configuration.mdo"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Bsl);
    }

    #[test]
    fn test_detect_csharp_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("MyApp.sln"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::CSharp);
    }

    #[test]
    fn test_detect_csharp_project_csproj() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("MyApp.csproj"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::CSharp);
    }

    #[test]
    fn test_detect_cpp_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("CMakeLists.txt"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Cpp);
    }

    #[test]
    fn test_detect_dart_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("pubspec.yaml"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Dart);
    }

    #[test]
    fn test_detect_php_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("composer.json"), "{}").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::PHP);
    }

    #[test]
    fn test_detect_ruby_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Gemfile"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Ruby);
    }

    #[test]
    fn test_detect_ruby_project_gemspec() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("mylib.gemspec"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Ruby);
    }

    #[test]
    fn test_detect_scala_project() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("build.sbt"), "").unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Scala);
    }

    #[test]
    fn test_detect_unknown_project() {
        let dir = TempDir::new().unwrap();
        assert_eq!(detect_project_type(dir.path()), ProjectType::Unknown);
    }

    #[test]
    fn load_config_ignores_legacy_project_type_field() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join(".ast-index.yaml"),
            r#"
project_type: dart
roots:
  - "../shared"
exclude:
  - "vendor"
include:
  - "src"
no_ignore: true
"#,
        )
        .unwrap();

        let config = load_config(dir.path()).expect("legacy config should still parse");
        assert_eq!(config.roots, Some(vec!["../shared".to_string()]));
        assert_eq!(config.exclude, Some(vec!["vendor".to_string()]));
        assert_eq!(config.include, Some(vec!["src".to_string()]));
        assert_eq!(config.no_ignore, Some(true));
    }

    #[test]
    fn test_excluded_dirs_contains_expected() {
        assert!(EXCLUDED_DIRS.contains(&"node_modules"));
        assert!(EXCLUDED_DIRS.contains(&"build"));
        assert!(EXCLUDED_DIRS.contains(&"target"));
        assert!(EXCLUDED_DIRS.contains(&"bazel-out"));
        assert!(EXCLUDED_DIRS.contains(&".gradle"));
        assert!(EXCLUDED_DIRS.contains(&"Pods"));
        assert!(EXCLUDED_DIRS.contains(&"DerivedData"));
    }

    #[test]
    fn test_parse_file_skips_large_files() {
        let dir = TempDir::new().unwrap();
        let large_file = dir.path().join("large.kt");
        let content = "a".repeat(1_100_000);
        fs::write(&large_file, &content).unwrap();

        let result = parse_file(dir.path(), &large_file).unwrap().unwrap();
        assert!(result.symbols.is_empty(), "should skip large files");
        assert!(result.refs.is_empty());
    }

    #[test]
    fn test_parse_file_kotlin() {
        let dir = TempDir::new().unwrap();
        let kt_file = dir.path().join("Test.kt");
        fs::write(&kt_file, "class TestClass {\n    fun doSomething() {}\n}\n").unwrap();

        let result = parse_file(dir.path(), &kt_file).unwrap().unwrap();
        assert!(result.symbols.iter().any(|s| s.name == "TestClass"));
        assert!(result.symbols.iter().any(|s| s.name == "doSomething"));
    }

    #[test]
    fn test_parse_file_swift() {
        let dir = TempDir::new().unwrap();
        let swift_file = dir.path().join("Test.swift");
        fs::write(
            &swift_file,
            "class MyView: UIView {\n    func setup() {}\n}\n",
        )
        .unwrap();

        let result = parse_file(dir.path(), &swift_file).unwrap().unwrap();
        assert!(result.symbols.iter().any(|s| s.name == "MyView"));
        assert!(result.symbols.iter().any(|s| s.name == "setup"));
    }

    #[test]
    fn test_parse_file_python() {
        let dir = TempDir::new().unwrap();
        let py_file = dir.path().join("test.py");
        fs::write(
            &py_file,
            "class Service:\n    def process(self):\n        pass\n",
        )
        .unwrap();

        let result = parse_file(dir.path(), &py_file).unwrap().unwrap();
        assert!(result.symbols.iter().any(|s| s.name == "Service"));
        assert!(result.symbols.iter().any(|s| s.name == "process"));
    }

    #[test]
    fn test_extract_py_list_strings() {
        let body = r#""foo>=1.0", "bar[extra]==2.0", 'baz; python_version>="3.8"'"#;
        let v = extract_py_list_strings(body);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], "foo>=1.0");
        assert_eq!(v[1], "bar[extra]==2.0");
    }

    #[test]
    fn test_strip_py_version() {
        assert_eq!(strip_py_version("foo"), "foo");
        assert_eq!(strip_py_version("foo>=1.0"), "foo");
        assert_eq!(strip_py_version("foo[extra]==1.0"), "foo");
        assert_eq!(strip_py_version("foo ~= 2.0"), "foo");
        assert_eq!(strip_py_version("foo ; python_version>='3.8'"), "foo");
    }

    #[test]
    fn stack_marker_scan_stops_at_entry_budget() {
        let dir = TempDir::new().unwrap();
        for index in 0..12 {
            fs::write(dir.path().join(format!("file-{index}.txt")), "x").unwrap();
        }
        let limits = StackScanLimits {
            max_entries: 3,
            ..StackScanLimits::default()
        };

        let scan = scan_stack_markers(dir.path(), limits);

        assert!(scan.truncated);
        assert_eq!(scan.entries.len(), 3);
    }

    #[test]
    fn stack_detection_reports_exhausted_gradle_read_budget() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("shared/src/commonMain/kotlin")).unwrap();
        fs::write(
            root.join("shared/build.gradle.kts"),
            "plugins { kotlin(\"multiplatform\") }",
        )
        .unwrap();
        let limits = StackScanLimits {
            max_gradle_bytes: 8,
            ..StackScanLimits::default()
        };

        let detection = detect_stacks_with_limits(root, limits, false);

        assert!(detection.scan_truncated);
        assert!(!detection.is_kmp);
        assert_eq!(
            serde_json::to_value(&detection).unwrap()["scan_truncated"],
            true
        );
    }

    #[test]
    fn test_index_modules_ya_make() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("library/cpp/foo")).unwrap();
        fs::create_dir_all(root.join("app/main")).unwrap();
        fs::write(root.join("library/cpp/foo/ya.make"), "LIBRARY()\nEND()\n").unwrap();
        fs::write(
            root.join("app/main/ya.make"),
            "PROGRAM()\nPEERDIR(\n    library/cpp/foo\n)\nEND()\n",
        )
        .unwrap();

        let conn = Connection::open_in_memory().unwrap();
        db::init_db(&conn).unwrap();

        let files = vec![
            root.join("library/cpp/foo/ya.make"),
            root.join("app/main/ya.make"),
        ];
        index_modules_from_files(&conn, root, &files).unwrap();

        let names: Vec<String> = conn
            .prepare("SELECT name FROM modules ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(names.contains(&"library/cpp/foo".to_string()));
        assert!(names.contains(&"app/main".to_string()));
    }

    #[test]
    fn test_index_deps_ya_make_peerdir() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("lib/a")).unwrap();
        fs::create_dir_all(root.join("lib/b")).unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(root.join("lib/a/ya.make"), "LIBRARY()\nEND()\n").unwrap();
        fs::write(root.join("lib/b/ya.make"), "LIBRARY()\nEND()\n").unwrap();
        fs::write(
            root.join("app/ya.make"),
            "PROGRAM()\nPEERDIR(\n    lib/a\n    lib/b\n)\nEND()\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        db::init_db(&conn).unwrap();

        let files = vec![
            root.join("lib/a/ya.make"),
            root.join("lib/b/ya.make"),
            root.join("app/ya.make"),
        ];
        index_modules_from_files(&conn, root, &files).unwrap();
        let dep_count = index_module_dependencies(&mut conn, root, &files, false).unwrap();
        assert_eq!(dep_count, 2);

        let deps = get_module_deps(&conn, "app").unwrap();
        let dep_names: Vec<String> = deps.iter().map(|(n, _, _)| n.clone()).collect();
        assert!(dep_names.contains(&"lib/a".to_string()));
        assert!(dep_names.contains(&"lib/b".to_string()));
    }

    #[test]
    fn gemspec_directories_are_ruby_modules() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("engines/billing")).unwrap();
        fs::write(root.join("engines/billing/billing.gemspec"), "").unwrap();
        fs::write(root.join("toolkit.gemspec"), "").unwrap();
        assert!(is_module_file("billing.gemspec"));

        let conn = Connection::open_in_memory().unwrap();
        db::init_db(&conn).unwrap();
        let files = vec![
            root.join("engines/billing/billing.gemspec"),
            root.join("toolkit.gemspec"),
        ];
        assert_eq!(index_modules_from_files(&conn, root, &files).unwrap(), 2);
        let modules: Vec<(String, String)> = conn
            .prepare("SELECT name, path FROM modules ORDER BY name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            modules,
            vec![
                ("engines.billing".to_string(), "engines/billing".to_string()),
                ("toolkit".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn project_label_names_every_stack_or_falls_back_to_the_project_type() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Gemfile"), "").unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        let label = project_label(dir.path());
        assert!(label.contains("Ruby"), "{label}");
        assert!(label.contains("Web"), "{label}");
        assert!(label.contains(" + "), "{label}");

        let empty = TempDir::new().unwrap();
        assert_eq!(project_label(empty.path()), ProjectType::Unknown.as_str());
    }

    #[test]
    fn project_label_ignores_build_markers_inside_test_fixtures() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        for fixture in ["tests/fixtures/java/pom.xml", "src/test/ios/Package.swift"] {
            let path = dir.path().join(fixture);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        assert_eq!(project_label(dir.path()), "Rust");
    }

    #[test]
    fn test_index_deps_gradle_standard_and_forma() {
        // Two consumer modules in one fixture:
        //   * feature/login uses the canonical Gradle `dependencies { implementation(project(...)) }`
        //   * feature/profile uses the Forma-style `androidLibrary(dependencies = deps(...) + deps(project(...)))`
        // Each consumer also lists external accessors (google.material, androidx.appcompat,
        // test.junit, test.espresso) to confirm the regex does not false-match non-project entries.
        // module_deps has no UNIQUE constraint, so the regex must produce exactly one edge per
        // declaration — a previous version with two overlapping patterns silently doubled
        // standard-form edges.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for sub in &[
            "core/network",
            "core/database",
            "feature/login",
            "feature/profile",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        // Leaf targets — empty build files so they only register as modules.
        fs::write(root.join("core/network/build.gradle.kts"), "").unwrap();
        fs::write(root.join("core/database/build.gradle.kts"), "").unwrap();

        // Standard Gradle consumer.
        fs::write(
            root.join("feature/login/build.gradle.kts"),
            r#"
            plugins {
                id("com.android.library")
                kotlin("android")
            }
            dependencies {
                implementation(project(":core:network"))
                implementation("androidx.appcompat:appcompat:1.6.1")
                testImplementation("junit:junit:4.13.2")
            }
            "#,
        )
        .unwrap();

        // Forma DSL consumer — mirrors the syntax shown in the Forma README
        // (https://github.com/formatools/forma): `dependencies = deps(...) + deps(project(...))`,
        // plus testDependencies/androidTestDependencies.
        fs::write(
            root.join("feature/profile/build.gradle.kts"),
            r#"
            androidLibrary(
                packageName = "tools.forma.sample.profile",
                dependencies = deps(
                    google.material,
                    androidx.appcompat,
                ) + deps(
                    project(":core:database"),
                ),
                testDependencies = deps(
                    test.junit,
                ),
                androidTestDependencies = deps(
                    test.espresso,
                ),
            )
            "#,
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        db::init_db(&conn).unwrap();

        let files = vec![
            root.join("core/network/build.gradle.kts"),
            root.join("core/database/build.gradle.kts"),
            root.join("feature/login/build.gradle.kts"),
            root.join("feature/profile/build.gradle.kts"),
        ];
        index_modules_from_files(&conn, root, &files).unwrap();
        let dep_count = index_module_dependencies(&mut conn, root, &files, false).unwrap();

        // feature.login — exactly one internal edge to core.network via standard Gradle DSL.
        let login_deps = get_module_deps(&conn, "feature.login").unwrap();
        let login_names: Vec<&str> = login_deps.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(
            login_names,
            vec!["core.network"],
            "feature.login: expected only [core.network], got {:?}",
            login_names
        );
        assert_eq!(
            login_deps[0].2, "implementation",
            "feature.login dep_kind mismatch: {:?}",
            login_deps[0]
        );

        // feature.profile — exactly one internal edge to core.database via Forma deps(project(...)).
        // External accessors (google.material, androidx.appcompat, test.junit, test.espresso)
        // must not appear; they have no `project(...)` wrapper and no matching module exists.
        let profile_deps = get_module_deps(&conn, "feature.profile").unwrap();
        let profile_names: Vec<&str> = profile_deps.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(
            profile_names,
            vec!["core.database"],
            "feature.profile: expected only [core.database], got {:?}",
            profile_names
        );

        // Two consumers × one internal dep each = 2 total edges, with no duplicates.
        assert_eq!(dep_count, 2, "expected dep_count == 2, got {}", dep_count);
        let total_edges: i64 = conn
            .query_row("SELECT COUNT(*) FROM module_deps", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            total_edges, 2,
            "module_deps row count mismatch — duplicate edge inserted?"
        );
    }

    #[test]
    fn test_index_deps_gradle_forma_multi_project_per_block() {
        // Real-world Forma layout: a single `deps(...)` block declares many `project(...)` entries
        // separated by other deps and newlines. The wrapper-anchored regex
        // `\b(\w+)\s*\(\s*project\s*\(` only fires once per `deps(` (on the first project),
        // so without the project-only fallback the second and third project edges are silently
        // dropped — manifesting as a huge undercount on `ast-index dependents`.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for sub in &[
            "api/callback",
            "api/dto-common",
            "api/third",
            "feature/payments",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::write(root.join("api/callback/build.gradle.kts"), "").unwrap();
        fs::write(root.join("api/dto-common/build.gradle.kts"), "").unwrap();
        fs::write(root.join("api/third/build.gradle.kts"), "").unwrap();

        fs::write(
            root.join("feature/payments/build.gradle.kts"),
            r#"
            androidLibrary(
                packageName = "tools.forma.sample.payments",
                dependencies = deps(
                    aar(Deps.Files.tapandpay),
                    aar(Deps.Files.saverification),
                ) + deps(
                    Deps.Libraries.rxJava,
                    Deps.Libraries.rxKotlin,
                ) + deps(
                    project(":api:callback"),
                    project(":api:dto-common"),
                    project(":api:third"),
                ),
            )
            "#,
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        db::init_db(&conn).unwrap();

        let files = vec![
            root.join("api/callback/build.gradle.kts"),
            root.join("api/dto-common/build.gradle.kts"),
            root.join("api/third/build.gradle.kts"),
            root.join("feature/payments/build.gradle.kts"),
        ];
        index_modules_from_files(&conn, root, &files).unwrap();
        let dep_count = index_module_dependencies(&mut conn, root, &files, false).unwrap();

        let payments_deps = get_module_deps(&conn, "feature.payments").unwrap();
        let mut payments_names: Vec<&str> =
            payments_deps.iter().map(|(n, _, _)| n.as_str()).collect();
        payments_names.sort();
        assert_eq!(
            payments_names,
            vec!["api.callback", "api.dto-common", "api.third"],
            "feature.payments: expected all three project() edges, got {:?}",
            payments_names
        );
        assert_eq!(dep_count, 3, "expected dep_count == 3, got {}", dep_count);

        let total_edges: i64 = conn
            .query_row("SELECT COUNT(*) FROM module_deps", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            total_edges, 3,
            "module_deps row count mismatch — duplicate or missing edge"
        );
    }

    #[test]
    fn test_index_deps_gradle_project_in_comments_or_strings_is_ignored() {
        // The unanchored project-only fallback must NOT fire on `project("...")` text
        // outside a `dependencies = wrapper(...)` block: line comments, string literals,
        // or unrelated code. Otherwise an indexed module with a matching name produces
        // a phantom edge that silently inflates `ast-index dependents` output.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for sub in &["api/foo", "api/bar", "feature/consumer"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::write(root.join("api/foo/build.gradle.kts"), "").unwrap();
        fs::write(root.join("api/bar/build.gradle.kts"), "").unwrap();

        // Real dep: api.foo. Decoys: api.bar referenced only in a comment / string.
        fs::write(
            root.join("feature/consumer/build.gradle.kts"),
            r#"
            // Earlier draft used project(":api:bar") — kept as a note.
            val sample = "project(\":api:bar\")"
            androidLibrary(
                packageName = "tools.forma.sample.consumer",
                dependencies = deps(
                    project(":api:foo"),
                ),
            )
            // Trailing TODO: bring back project(":api:bar")
            "#,
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        db::init_db(&conn).unwrap();
        let files = vec![
            root.join("api/foo/build.gradle.kts"),
            root.join("api/bar/build.gradle.kts"),
            root.join("feature/consumer/build.gradle.kts"),
        ];
        index_modules_from_files(&conn, root, &files).unwrap();
        let dep_count = index_module_dependencies(&mut conn, root, &files, false).unwrap();

        let consumer_deps = get_module_deps(&conn, "feature.consumer").unwrap();
        let names: Vec<&str> = consumer_deps.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec!["api.foo"],
            "feature.consumer must not pick up api.bar from comments/strings, got {:?}",
            names
        );
        assert_eq!(dep_count, 1, "expected exactly one edge, got {}", dep_count);
    }

    #[test]
    fn test_index_deps_python_pyproject() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("libs/shared")).unwrap();
        fs::create_dir_all(root.join("services/api")).unwrap();
        fs::write(
            root.join("libs/shared/pyproject.toml"),
            "[project]\nname = \"shared\"\n",
        )
        .unwrap();
        fs::write(
            root.join("services/api/pyproject.toml"),
            "[project]\nname = \"api\"\ndependencies = [\n  \"libs.shared>=1.0\",\n  \"requests>=2.0\",\n]\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        db::init_db(&conn).unwrap();

        let files = vec![
            root.join("libs/shared/pyproject.toml"),
            root.join("services/api/pyproject.toml"),
        ];
        index_modules_from_files(&conn, root, &files).unwrap();
        let dep_count = index_module_dependencies(&mut conn, root, &files, false).unwrap();
        // Only the internal dep (libs.shared) should be matched; "requests" is external
        assert_eq!(dep_count, 1);

        let deps = get_module_deps(&conn, "services.api").unwrap();
        let dep_names: Vec<String> = deps.iter().map(|(n, _, _)| n.clone()).collect();
        assert!(dep_names.contains(&"libs.shared".to_string()));
    }

    #[test]
    fn test_index_deps_python_poetry() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("libs/core")).unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(
            root.join("libs/core/pyproject.toml"),
            "[project]\nname = \"core\"\n",
        )
        .unwrap();
        fs::write(
            root.join("app/pyproject.toml"),
            "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\npython = \"^3.10\"\n\"libs.core\" = \"^1.0\"\nexternal = \"^2.0\"\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        db::init_db(&conn).unwrap();

        let files = vec![
            root.join("libs/core/pyproject.toml"),
            root.join("app/pyproject.toml"),
        ];
        index_modules_from_files(&conn, root, &files).unwrap();
        let dep_count = index_module_dependencies(&mut conn, root, &files, false).unwrap();
        assert_eq!(dep_count, 1);

        let deps = get_module_deps(&conn, "app").unwrap();
        assert!(deps.iter().any(|(n, _, _)| n == "libs.core"));
    }

    #[test]
    fn walk_error_summary_zero_files_does_not_fail() {
        let mut summary = WalkErrorSummary::default();
        summary.record_message("Permission denied (os error 13)".to_string());

        summary.finish(Path::new("/repo"), 0, false, false);
    }

    #[test]
    fn walk_error_summary_allows_partial_success() {
        let mut summary = WalkErrorSummary::default();
        summary.record_message("Permission denied (os error 13)".to_string());

        summary.finish(Path::new("/repo"), 1, false, false);
    }

    #[test]
    fn sample_parseable_files_without_ignore_finds_sources() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".gitignore"), "src/\n").unwrap();
        fs::write(root.join("src/Main.java"), "class Main {}\n").unwrap();

        let samples = sample_parseable_files_without_ignore(root, 5);
        assert_eq!(samples.len(), 1);
        assert!(samples[0].ends_with("src/Main.java"));
    }
}
