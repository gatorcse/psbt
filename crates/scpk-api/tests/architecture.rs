//! Check declared edges, including optional dependencies and other platforms.
//! Cargo checks the resolved graph for cycles when building the workspace.

use std::collections::BTreeSet;
use std::process::Command;

use serde::Deserialize;

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    // Cargo reports the package name here, even when imported under an alias.
    name: String,
    kind: Option<String>,
}

fn violations(metadata: &Metadata) -> BTreeSet<String> {
    let members: BTreeSet<_> = metadata.packages.iter().map(|p| p.name.as_str()).collect();
    let mut errors = BTreeSet::new();
    for package in &metadata.packages {
        let from = package.name.as_str();
        for dep in package.dependencies.iter().filter(|d| d.kind.is_none()) {
            let to = dep.name.as_str();
            let allowed = match to {
                "rustier" => from == "scpk-resolve",
                "clap" => from == "scpk",
                _ if !members.contains(to) => true,
                _ => match from {
                    "scpk" => matches!(to, "scpk-api" | "scpk-bsp" | "scpk-fs"),
                    "scpk-bsp" => matches!(to, "scpk-api" | "scpk-fs"),
                    "scpk-fs" => false,
                    _ => !matches!(to, "scpk" | "scpk-bsp" | "scpk-api"),
                },
            };
            if !allowed {
                errors.insert(format!("{from} -> {to}"));
            }
        }
    }
    errors
}

#[test]
fn frontends_use_the_application_api() {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["metadata", "--no-deps", "--format-version", "1", "--locked", "--offline"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let metadata: Metadata = serde_json::from_slice(&output.stdout).unwrap();
    for name in ["scpk", "scpk-api", "scpk-bsp"] {
        assert!(metadata.packages.iter().any(|p| p.name == name), "missing {name} in workspace metadata");
    }
    let errors = violations(&metadata);
    assert!(errors.is_empty(), "forbidden normal dependencies (internal-docs/application-api.md): {errors:?}");
}

#[test]
fn guard_catches_cross_target_and_reverse_edges_but_allows_fixture_dependencies() {
    let metadata = serde_json::from_value(serde_json::json!({"packages": [
        {"name": "scpk", "dependencies": [
            {"name": "scpk-api", "kind": null},
            {"name": "scpk-model", "kind": "dev"},
            {"name": "scpk-build", "kind": null, "rename": "build", "optional": true, "target": "cfg(windows)"}
        ]},
        {"name": "scpk-api", "dependencies": [{"name": "clap", "kind": null}]},
        {"name": "scpk-model", "dependencies": [{"name": "scpk-api", "kind": null}]},
        {"name": "scpk-build", "dependencies": []}
    ]}))
    .unwrap();
    assert_eq!(
        violations(&metadata),
        ["scpk -> scpk-build", "scpk-api -> clap", "scpk-model -> scpk-api"].map(String::from).into()
    );
}
