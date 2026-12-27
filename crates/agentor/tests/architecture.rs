//! Check declared edges, including optional, renamed and target-specific dependencies.
use std::{collections::BTreeMap, path::PathBuf, process::Command};

use serde::Deserialize;

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    dependencies: Vec<Dependency>,
    features: BTreeMap<String, Vec<String>>,
}

impl Package {
    fn production_dependencies(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies
            .iter()
            .filter(|dep| dep.kind.as_deref() != Some("dev"))
    }
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    rename: Option<String>,
    kind: Option<String>,
    target: Option<String>,
    source: Option<String>,
    path: Option<PathBuf>,
    features: Vec<String>,
}

fn allowed(from: &str, dependency: &Dependency, packages: &[Package]) -> bool {
    let to = dependency.name.as_str();
    if matches!(to, "tracing" | "tracing-appender" | "tracing-subscriber") {
        return from == "agentor-diagnostics" && to != "tracing-appender";
    }
    if from == "agentor-diagnostics" && to.starts_with("agentor") {
        return false;
    }
    // The runtime decomposition (docs/runtime-decomposition.md §3–4). Each
    // lower crate answers one question and never depends on the one above it;
    // only `agentor-runtime` may see `agentor-tools-host`, and clients keep
    // using the runtime facade instead of the new crates directly.
    if let Some(allowed) = decomposition_internal(from, to) {
        return allowed;
    }
    let (internal, external): (&[&str], &[&str]) = match from {
        "agentor" => (
            &[
                "agentor-runtime",
                "agentor-protocol",
                "agentor-tui",
                "agentor-diagnostics",
            ],
            &[
                "getrandom",
                "jiff",
                "clap",
                "serde",
                "serde_json",
                "thiserror",
                "tokio",
            ],
        ),
        "agentor-desktop-model" => (&["agentor-protocol"], &["serde_json", "similar"]),
        "agentor-ui" => (&[], &["gpui", "gpui-component"]),
        "agentor-desktop"
            if dependency.kind.as_deref() == Some("build")
                && dependency.target.as_deref() == Some("cfg(windows)") =>
        {
            (&[], &["embed-resource"])
        }
        "agentor-desktop" if dependency.target.as_deref() == Some("cfg(target_os = \"macos\")") => {
            (&[], &["objc2", "objc2-app-kit", "raw-window-handle"])
        }
        "agentor-desktop" => (
            &[
                "agentor-runtime",
                "agentor-protocol",
                "agentor-desktop-model",
                "agentor-diagnostics",
                "agentor-ui",
            ],
            &[
                "gpui",
                "gpui-component",
                "gpui-component-assets",
                "pulldown-cmark",
                // Markdown links: decode local paths and build native file URLs.
                "percent-encoding",
                "url",
                "rusqlite",
                "serde",
                "serde_json",
                "tempfile",
                "tokio",
            ],
        ),
        "agentor-tui" => (
            &["agentor-protocol"],
            &[
                "crossterm",
                "arboard",
                "rpassword",
                "nucleo-matcher",
                "pulldown-cmark",
                "tui-input",
                "unicode-segmentation",
                "unicode-width",
            ],
        ),
        // Shared draft matching is pure; filesystem discovery belongs to runtime.
        "agentor-protocol" => (&[], &["serde", "serde_json", "nucleo-matcher"]),
        _ => {
            // Runtime parses Markdown to distinguish instruction imports from code spans.
            if from == "agentor-runtime" && to == "pulldown-cmark" {
                return dependency.path.is_none()
                    && dependency.source.as_deref()
                        == Some("registry+https://github.com/rust-lang/crates.io-index");
            }
            return !matches!(
                to,
                "agentor"
                    | "agentor-desktop"
                    | "agentor-desktop-model"
                    | "agentor-ui"
                    | "gpui"
                    | "gpui-component"
                    | "agentor-tui"
                    | "rustyline"
                    | "crossterm"
                    | "tui-input"
                    | "pulldown-cmark"
            );
        }
    };
    if let Some(path) = &dependency.path {
        return internal.contains(&to)
            && packages.iter().any(|package| {
                package.name == to && package.manifest_path.parent() == Some(path.as_path())
            });
    }
    external.contains(&to)
        && dependency.source.as_deref()
            == Some("registry+https://github.com/rust-lang/crates.io-index")
}

/// Internal `agentor-*` edges that the decomposition fixes in code.
///
/// Returns `Some(allowed)` when the edge concerns one of the decomposed
/// crates and the generic rule below must not decide it.
fn decomposition_internal(from: &str, to: &str) -> Option<bool> {
    const DECOMPOSED: &[&str] = &[
        "agentor-session-store",
        "agentor-executor",
        "agentor-workspace-change",
        "agentor-tools-host",
        "agentor-team",
    ];
    let client = matches!(
        from,
        "agentor" | "agentor-desktop" | "agentor-desktop-model" | "agentor-tui" | "agentor-ui"
    );
    if client && DECOMPOSED.contains(&to) {
        // Clients go through `agentor-runtime`, which re-exports the modules.
        return Some(false);
    }
    match (from, to) {
        ("agentor-runtime", "agentor-tools-host" | "agentor-team") => Some(true),
        ("agentor-team", "agentor-tools-host") => Some(true),
        (
            "agentor-team",
            "agentor-executor" | "agentor-session-store" | "agentor-workspace-change",
        ) => Some(true),
        (
            "agentor-tools-host",
            "agentor-executor" | "agentor-session-store" | "agentor-workspace-change",
        ) => Some(true),
        ("agentor-executor", "agentor-session-store") => Some(true),
        ("agentor-workspace-change", "agentor-session-store") => Some(true),
        // Leaf crates carry contracts and storage only; depending on them is
        // not a layering violation. The forbidden targets are the runtime
        // above and the decomposed crates beside.
        (_, "agentor-runtime") if DECOMPOSED.contains(&from) => Some(false),
        (from, to) if DECOMPOSED.contains(&from) && DECOMPOSED.contains(&to) => Some(false),
        _ => None,
    }
}

#[test]
fn production_dependencies_respect_client_boundaries() {
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version=1",
            "--no-deps",
            "--locked",
            "--offline",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Metadata = serde_json::from_slice(&output.stdout).unwrap();
    for package in &metadata.packages {
        let from = &package.name;
        for dependency in package.production_dependencies() {
            let to = &dependency.name;
            assert!(
                allowed(from, dependency, &metadata.packages),
                "forbidden production dependency: {from} -> {to}"
            );
            assert!(
                !dependency.features.iter().any(|f| f == "test-support"),
                "forbidden production feature: {from} -> {to}/test-support"
            );
        }

        // Inspect every feature definition, including defaults and inactive aliases.
        for (feature, members) in &package.features {
            for member in members {
                assert_ne!(member, "test-support", "{from}/{feature} enables {member}");
                let Some(alias) = member.strip_suffix("/test-support") else {
                    continue;
                };
                // Both `alias/feature` and `alias?/feature` use the manifest name.
                let alias = alias.strip_suffix('?').unwrap_or(alias);
                let production = package
                    .production_dependencies()
                    .any(|dep| dep.rename.as_deref().unwrap_or(&dep.name) == alias);
                assert!(!production, "{from}/{feature} enables {member}");
            }
        }
    }
}
