use std::path::PathBuf;

use super::fetch::repo_for_url;
use super::lock::NativeFindings;
use super::plan::{JAVA_ONLY_SCALA, boot_roots, semanticdb_version};
use super::*;
use crate::fetch::{self as net_fetch};
use crate::repo::Auth;
use crate::resolver::{Resolution, ResolvedArtifact};
use scpk_fs::fs_util;
use scpk_model::lockfile::{ArtifactLock, ClasspathKind};

#[test]
fn upstreams_by_distance_not_global_order() {
    use scpk_model::graph::{Edge, Graph};
    use scpk_model::workspace::Scope;
    let e = |from: &str, to: &str| Edge { from: from.into(), to: to.into(), scope: Scope::Compile, target_test: false };
    // R depends on A and B; B depends on C. A is nearer than C whatever the global order.
    let graph = Graph {
        order: vec!["A".into(), "C".into(), "B".into(), "R".into()],
        test_order: vec!["A".into(), "B".into(), "C".into(), "R".into()],
        edges: vec![e("R", "A"), e("R", "B"), e("B", "C")],
    };
    assert_eq!(upstream_by_distance(&graph, "R", ClasspathKind::Compile), vec!["A", "B", "C"]);
    // The old rule (reversed global order) put C before A.
    let rev: Vec<String> = upstream_variants(&graph, "R", ClasspathKind::Compile).into_iter().rev().collect();
    assert_eq!(rev, vec!["B", "C", "A"]);
}

fn boot_list(keys: &[&str]) -> Classpath {
    Classpath::plain(keys.iter().map(|k| ClasspathEntry::Artifact(k.to_string())))
}

fn test_host() -> Host {
    Host { system: scpk_model::system::own(), jdk: None, note: None }
}

fn header(systems: &[&str], default_systems: Option<u32>) -> Lockfile {
    Lockfile {
        lockfile_version: LOCKFILE_VERSION,
        systems: systems.iter().map(|s| s.to_string()).collect(),
        default_systems,
        jdk: "25".into(),
        ..Default::default()
    }
}

#[test]
fn a_failed_move_to_the_default_set_says_how_to_keep_the_old_one() {
    let (to, from) = (vec!["linux-x86_64".to_string(), "macos-aarch64".to_string()], vec!["linux-x86_64".to_string()]);
    let hint = "set `lock: {systems: [linux-x86_64]}` in scpk-workspace.yaml (or scpk.yaml)";
    let e = with_moved_set(InstallError::Resolve("boom".into()), &to, &from).to_string();
    assert!(e.starts_with("boom\n  note: this install was moving the lock") && e.contains(hint), "{e}");
    // Also inside a notice about other tools' settings.
    let wrapped =
        InstallError::WithNotice { error: Box::new(InstallError::Resolve("boom".into())), notice: "n".into() };
    let InstallError::WithNotice { error, .. } = with_moved_set(wrapped, &to, &from) else { panic!() };
    assert!(error.to_string().contains(hint));
    // Other errors are left alone.
    let e = with_moved_set(InstallError::Stale(vec!["a@jvm".into()]), &to, &from);
    assert!(matches!(e, InstallError::Stale(_)));
}

#[test]
fn the_system_set_comes_from_config_then_the_header_then_the_default() {
    let (dir, ws, _) = workspace(&[("a", "{}\n")]);
    let ctx = |prev: &Lockfile, reset: bool, explicit: bool| {
        let chosen = lock_context(&ws, prev, reset, explicit);
        (chosen.ctx, chosen.note)
    };
    let standard = scpk_model::system::DEFAULT_SYSTEMS;
    // A new lock: the standard set (default set 1).
    let (c, note) = ctx(&Lockfile::default(), false, false);
    assert_eq!((c.default_systems, note), (Some(1), None));
    assert_eq!(c.systems, standard);
    // A header from a default set governs, even another version's (a newer binary's).
    let newer = header(&["macos-aarch64", "linux-x86_64"], Some(2));
    let (c, _) = ctx(&newer, false, true);
    assert_eq!(c.systems, ["linux-x86_64", "macos-aarch64"], "sorted");
    assert_eq!(c.default_systems, Some(2));
    // An older default set's header stays as it is, unless an explicit install upgrades it,
    // which says so.
    let old = header(&["linux-x86_64"], Some(0));
    let (c, note) = ctx(&old, false, false);
    assert_eq!((c.systems, c.default_systems, note), (vec!["linux-x86_64".to_string()], Some(0), None));
    let (c, note) = ctx(&old, false, true);
    assert_eq!((&c.systems, c.default_systems), (&standard.iter().map(|s| s.to_string()).collect::<Vec<_>>(), Some(1)));
    assert!(note.unwrap().starts_with("moved the lock from default system set 0 (linux-x86_64) to set 1 ("));
    // `--reset-systems`, and a header written from a since-removed `lock.systems`: the default.
    assert_eq!(ctx(&newer, true, false).0.systems, standard);
    assert_eq!(ctx(&header(&["macos-aarch64"], None), false, false).0.systems, standard);
    // `lock.systems` wins, and records no default version.
    std::fs::write(
        dir.path().join("scpk-workspace.yaml"),
        "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\nlock:\n  systems: [macos-aarch64, linux-aarch64, macos-aarch64]\n  jdk: 21\n",
    )
    .unwrap();
    let ws = scpk_model::workspace::load(dir.path()).unwrap();
    let ChosenSystems { ctx, note, .. } = lock_context(&ws, &newer, false, true);
    assert_eq!(note, None);
    assert_eq!(
        ctx,
        LockContext {
            systems: vec!["linux-aarch64".into(), "macos-aarch64".into()],
            default_systems: None,
            jdk: "21".into()
        }
    );
}

#[test]
fn native_classifiers_must_be_plain_names() {
    for bad in ["''", "'../x'", "'a/b'", "'a\\b'"] {
        let (dir, _, _) = workspace(&[("a", "{}\n")]);
        std::fs::write(
            dir.path().join("modules/a/scpk.yaml"),
            format!("dependencies:\n  g:x: {{version: '1', natives: {{linux-x86_64: {bad}}}}}\n"),
        )
        .unwrap();
        let err = scpk_model::workspace::load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("natives: invalid classifier"), "{bad}: {err}");
        std::fs::write(dir.path().join("modules/a/scpk.yaml"), "{}\n").unwrap();
        std::fs::write(
            dir.path().join("scpk-workspace.yaml"),
            format!(
                "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\nlock:\n  nativeClassifiers:\n    - {{module: 'g:x', natives: {{linux-x86_64: {bad}}}}}\n"
            ),
        )
        .unwrap();
        let err = scpk_model::workspace::load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("lock.nativeClassifiers[0].natives") && err.contains("invalid classifier"), "{err}");
    }
}

/// Systems a mapped module gets no native jar on are noted, whether no row maps them at the
/// version or the repository lacked the mapped jar.
#[test]
fn missing_native_jars_are_noted() {
    let art = |k: &str| ResolvedArtifact { key: k.into(), file: PathBuf::from(k), url: String::new() };
    let systems: Vec<String> = ["linux-aarch64", "linux-x86_64", "macos-aarch64"].map(String::from).to_vec();
    let epoll = "io.netty:netty-transport-native-epoll";
    let req = ResolveRequest {
        natives: scpk_model::natives::specs(&scpk_model::natives::BUILT_IN, &[]),
        ..Default::default()
    };
    // 4.1.30: no aarch64 jar exists, and macOS has no epoll at all.
    let old = Resolution::Merged(vec![
        (art(&format!("{epoll}:4.1.30.Final")), None),
        (art(&format!("{epoll}:4.1.30.Final:linux-x86_64")), Some(vec!["linux-x86_64".into()])),
    ]);
    let found = native_notes(&req, &old, &systems);
    assert_eq!(
        found.notes,
        [format!(
            "{epoll}:4.1.30.Final gets no native jar on linux-aarch64, macos-aarch64: no native mapping covers those systems at this version"
        )]
    );
    assert!(found.warnings.is_empty() && found.errors.is_empty());
    // 4.1.115 maps linux-aarch_64, which this repository didn't serve: a built-in row's warning.
    let new = Resolution::Merged(vec![
        (art(&format!("{epoll}:4.1.115.Final")), Some(vec!["linux-aarch64".into(), "linux-x86_64".into()])),
        (art(&format!("{epoll}:4.1.115.Final:linux-x86_64")), Some(vec!["linux-x86_64".into()])),
    ]);
    let found = native_notes(&req, &new, &systems[..2]);
    assert!(found.notes.is_empty() && found.errors.is_empty(), "{found:?}");
    assert_eq!(found.warnings.len(), 1);
    assert!(
        found.warnings[0]
            .starts_with(&format!("{epoll}:4.1.115.Final gets no native jar on linux-aarch64 (`linux-aarch_64`)"))
    );
    assert!(found.warnings[0].contains("404 or 403"), "{found:?}");
    // The same for a mapping the user wrote: an error.
    let mine = BTreeMap::from([("linux-aarch64".to_string(), "linux-aarch_64".to_string())]);
    let written = ResolveRequest {
        natives: scpk_model::natives::specs(&scpk_model::natives::BUILT_IN, &[(epoll.into(), mine)]),
        ..Default::default()
    };
    let found = native_notes(&written, &new, &systems[..2]);
    assert_eq!(found.errors.len(), 1, "{found:?}");
    assert!(found.errors[0].contains("natives:"), "{found:?}");
    // `natives: {}` turns mapping off: nothing to say.
    let off = ResolveRequest {
        natives: scpk_model::natives::specs(&scpk_model::natives::BUILT_IN, &[(epoll.into(), BTreeMap::new())]),
        ..Default::default()
    };
    assert_eq!(native_notes(&off, &old, &systems), NativeFindings::default());
    assert_eq!(native_notes(&ResolveRequest::default(), &new, &systems), NativeFindings::default());
}

#[test]
fn unknown_systems_are_config_errors() {
    let (dir, _, _) = workspace(&[("a", "{}\n")]);
    std::fs::write(
        dir.path().join("scpk-workspace.yaml"),
        "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\nlock:\n  systems: [linux-amd64]\n  jdk: temurin\n",
    )
    .unwrap();
    let err = scpk_model::workspace::load(dir.path()).unwrap_err().to_string();
    assert!(err.contains("unknown system `linux-amd64`") && err.contains("linux-x86_64"), "{err}");
    assert!(err.contains("`temurin` is not a JDK major version"), "{err}");
}

#[test]
fn a_system_outside_the_set_needs_a_lock_without_system_specific_entries() {
    let mut lock = header(&["linux-aarch64", "linux-x86_64"], None);
    lock.boot.insert("b".into(), boot_list(&["g:a:1"]));
    let (view, note) = projection(&lock, "linux-x86_64").unwrap();
    assert_eq!((view.boot("b"), note), (lock.boot.get("b"), None));
    let (view, note) = projection(&lock, "windows-x86_64").unwrap();
    assert_eq!(*view.boot("b").unwrap(), boot_list(&["g:a:1"]), "the common projection");
    assert!(note.unwrap().contains("windows-x86_64 is not one of the lock's systems (linux-aarch64, linux-x86_64)"));
    let Some(Classpath::List(l)) = lock.boot.get_mut("b") else { unreachable!() };
    l.push(LockEntry {
        entry: ClasspathEntry::Artifact("g:n:1:linux-x86_64".into()),
        systems: Some(vec!["linux-x86_64".into()]),
    });
    let err = projection(&lock, "windows-x86_64").unwrap_err().to_string();
    assert!(err.contains("add windows-x86_64 to `lock.systems`"), "{err}");
    // A system in the set gets exactly its own entries.
    assert_eq!(*projection(&lock, "linux-aarch64").unwrap().0.boot("b").unwrap(), boot_list(&["g:a:1"]));
    assert_eq!(
        *projection(&lock, "linux-x86_64").unwrap().0.boot("b").unwrap(),
        boot_list(&["g:a:1", "g:n:1:linux-x86_64"])
    );
}

#[test]
fn restores_download_only_the_host_systems_files() {
    let mut lock = header(&["linux-x86_64", "macos-aarch64"], None);
    let scoped =
        |k: &str, s: &str| LockEntry { entry: ClasspathEntry::Artifact(k.into()), systems: Some(vec![s.to_string()]) };
    let plain = |k: &str| LockEntry::plain(ClasspathEntry::Artifact(k.into()));
    lock.variants.insert(
        "a@jvm-3".into(),
        VariantLock {
            runtime_classpath: Classpath::List(vec![
                plain("g:a:1"),
                scoped("g:n:1:linux-x86_64", "linux-x86_64"),
                scoped("g:n:1:osx", "macos-aarch64"),
            ]),
            test_runtime_classpath: Classpath::BySystem(
                [
                    ("linux-x86_64".to_string(), vec![ClasspathEntry::Artifact("g:t:1".into())]),
                    ("macos-aarch64".to_string(), vec![ClasspathEntry::Artifact("g:t:2".into())]),
                ]
                .into(),
            ),
            ..Default::default()
        },
    );
    lock.boot.insert("b".into(), Classpath::List(vec![plain("g:c:1"), scoped("g:bn:1:linux-x86_64", "linux-x86_64")]));
    let keys = |host: &str, restore: RestoreSystems| -> Vec<String> {
        restore_plan(&lock, host, &restore, &mut Vec::new()).unwrap().keys.into_iter().collect()
    };
    assert_eq!(keys("macos-aarch64", RestoreSystems::Host), ["g:a:1", "g:c:1", "g:n:1:osx", "g:t:2"]);
    assert_eq!(
        keys("linux-x86_64", RestoreSystems::Host),
        ["g:a:1", "g:bn:1:linux-x86_64", "g:c:1", "g:n:1:linux-x86_64", "g:t:1"]
    );
    assert_eq!(keys("macos-aarch64", RestoreSystems::All).len(), 7);
    assert_eq!(keys("macos-aarch64", RestoreSystems::Also(vec!["linux-x86_64".into()])).len(), 7);
    // A host outside the set is refused before anything is downloaded.
    let err = restore_plan(&lock, "windows-x86_64", &RestoreSystems::Host, &mut Vec::new()).unwrap_err();
    assert!(err.to_string().contains("the lock has entries that differ by system"), "{err}");
    // Unless only another system is asked for (`classpath --system`, packaging for Linux).
    assert_eq!(
        keys("windows-x86_64", RestoreSystems::Only("linux-x86_64".into())),
        keys("linux-x86_64", RestoreSystems::Host)
    );
}

#[test]
fn selected_paths_preserve_order_and_exclude_other_systems_natives() {
    let (dir, ws, _) = workspace(&[("a", "scala: none\n")]);
    let linux = "linux-x86_64";
    let mac = "macos-aarch64";
    let mut lock = header(&[linux, mac], None);
    let entries = |keys: &[&str]| keys.iter().map(|k| ClasspathEntry::Artifact(k.to_string())).collect();
    let a = "g:a:1";
    let b = "g:b:1";
    let native = "g:n:1:linux-x86_64";
    lock.variants.insert(
        "a@jvm".into(),
        VariantLock {
            compile_classpath: Classpath::BySystem(
                [(linux.into(), entries(&[a, b, native])), (mac.into(), entries(&[b, a]))].into(),
            ),
            ..Default::default()
        },
    );
    for key in [a, b, native] {
        lock.artifacts.insert(key.into(), ArtifactLock { repo: "central".into(), sha256: "0".repeat(64), size: 0 });
    }
    for (target, expected) in [(linux, vec![a, b, native]), (mac, vec![b, a])] {
        let plan =
            restore_plan(&lock, "windows-x86_64", &RestoreSystems::Only(target.into()), &mut Vec::new()).unwrap();
        assert_eq!(plan.lock.system(), target);
        let paths = ArtifactPaths::new(&ws, &plan.lock, dir.path()).unwrap();
        let cp = paths.classpath("a@jvm", ClasspathKind::Compile).unwrap();
        let actual: Vec<_> = cp.iter().map(|(k, _)| k.as_deref().unwrap()).collect();
        assert_eq!(actual, expected);
        assert_eq!(paths.file(native).is_ok(), target == linux);
        assert!(matches!(paths.classpath("missing", ClasspathKind::Compile), Err(InstallError::Stale(_))));
    }
}

/// An up-to-date lock with several systems resolves nothing, so no resolver is asked and
/// the install only restores, frozen or not.
#[test]
fn an_up_to_date_lock_with_several_systems_only_restores() {
    let (dir, _, _) = workspace(&[("a", "scala: none\n")]);
    std::fs::write(
        dir.path().join("scpk-workspace.yaml"),
        "modules: ['modules/*']\nlock:\n  systems: [linux-x86_64, macos-aarch64]\n",
    )
    .unwrap();
    let ws = scpk_model::workspace::load(dir.path()).unwrap();
    let graph = Graph::build(&ws).unwrap();
    let (repos, _) = repositories(&ws).unwrap();
    let ctx = lock_context(&ws, &Lockfile::default(), false, false).ctx;
    assert_eq!(ctx.systems.len(), 2);
    let mut lock = header(&["linux-x86_64", "macos-aarch64"], None);
    lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
    let boot: Vec<BootSpec> = boot_roots(JAVA_ONLY_SCALA);
    for b in &boot {
        lock.boot.insert(b.name.clone(), Classpath::default());
    }
    let v = ws.variant("a@jvm").unwrap();
    lock.variants.insert(
        v.id.clone(),
        VariantLock { inputs_hash: inputs_hash(&ws, &graph, v, &repos, &ctx), ..Default::default() },
    );
    lock.write(dir.path()).unwrap();
    let before = std::fs::read_to_string(dir.path().join(scpk_model::lockfile::LOCK_FILE)).unwrap();
    let host = test_host();
    for frozen in [true, false] {
        let summary = install(&ws, &graph, &host, InstallOptions { frozen, ..Default::default() }).unwrap().summary;
        assert!(summary.relocked.is_empty() && summary.boot_relocked.is_empty(), "{summary:?}");
        assert_eq!(summary.fetch.downloaded, 0);
    }
    assert_eq!(std::fs::read_to_string(dir.path().join(scpk_model::lockfile::LOCK_FILE)).unwrap(), before);
}

/// A refused restore leaves the lock as it was: the checks run before it is written.
#[test]
fn a_refused_restore_writes_no_lock() {
    let (dir, ws2, graph) = workspace(&[("a", "scala: none\n")]);
    let (repos, _) = repositories(&ws2).unwrap();
    let ctx = lock_context(&ws2, &Lockfile::default(), false, false).ctx;
    // An up-to-date lock whose header differs from what this install writes (no
    // `defaultSystems`), with a system-specific boot entry for another system.
    let mut lock = header(&["linux-x86_64"], None);
    lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
    for b in boot_roots(JAVA_ONLY_SCALA) {
        lock.boot.insert(b.name, Classpath::default());
    }
    lock.boot.insert(
        "compiler-bridge@2.13.18+zinc-2.1.0".into(),
        Classpath::List(vec![LockEntry {
            entry: ClasspathEntry::Artifact("g:n:1".into()),
            systems: Some(vec!["linux-x86_64".into()]),
        }]),
    );
    lock.artifacts.insert("g:n:1".into(), ArtifactLock { repo: "central".into(), sha256: "0".into(), size: 1 });
    let v = ws2.variant("a@jvm").unwrap();
    lock.variants.insert(
        v.id.clone(),
        VariantLock { inputs_hash: inputs_hash(&ws2, &graph, v, &repos, &ctx), ..Default::default() },
    );
    lock.write(dir.path()).unwrap();
    let before = std::fs::read_to_string(dir.path().join(scpk_model::lockfile::LOCK_FILE)).unwrap();
    let opts = InstallOptions { restore: RestoreSystems::Also(vec!["windows-aarch64".into()]), ..Default::default() };
    let err = install(&ws2, &graph, &test_host(), opts).unwrap_err().to_string();
    assert!(err.contains("is not one of the lock's systems"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(scpk_model::lockfile::LOCK_FILE)).unwrap(),
        before,
        "not rewritten"
    );
}

#[test]
fn resolutions_become_locked_classpaths() {
    let art = |k: &str| ResolvedArtifact { key: k.into(), file: PathBuf::from(k), url: String::new() };
    let merged =
        Resolution::Merged(vec![(art("g:a:1"), None), (art("g:n:1:linux-x86_64"), Some(vec!["linux-x86_64".into()]))]);
    let u = |id: &str| UpstreamTarget { variant: id.into(), test: false };
    let cp = resolution_classpath(&merged, vec![u("util@jvm-3")]);
    assert_eq!(cp.project("linux-x86_64").len(), 3);
    assert_eq!(cp.project("linux-aarch64").len(), 2);
    assert_eq!(cp.common().len(), 2, "the module and g:a:1");
    let by = Resolution::BySystem(
        [("linux-x86_64".to_string(), vec![art("g:a:1")]), ("macos-aarch64".to_string(), vec![])].into(),
    );
    let cp = resolution_classpath(&by, vec![u("util@jvm-3")]);
    assert_eq!(cp.project("macos-aarch64"), [ClasspathEntry::Module { module: "util@jvm-3".into(), test: false }]);
    assert_eq!(by.artifacts().len(), 1);
}

#[test]
fn semanticdb_versions_are_published_ones() {
    assert_eq!(semanticdb_version("2.13.18"), Some("4.17.4"));
    assert_eq!(semanticdb_version("2.13.14"), Some("4.14.1"));
    assert_eq!(semanticdb_version("2.12.17"), Some("4.14.2"));
    assert_eq!(semanticdb_version("2.12.3"), None);
    assert_eq!(semanticdb_version("2.13.99"), None, "newer than the table");
    assert_eq!(semanticdb_version("3.9.0"), None);
}

#[test]
fn boot_roots_per_scala_version() {
    let s3 = boot_roots("3.9.0");
    assert_eq!(s3.len(), 3);
    assert_eq!(s3[0].roots[0], "org.scala-lang:scala3-compiler_3:3.9.0");
    assert_eq!(s3[1].roots[0], "org.scala-lang:scala3-sbt-bridge:3.9.0");
    assert_eq!(s3[1].name, "compiler-bridge@3.9.0");
    assert_eq!(s3[2].name, "scala-repl@3.9.0");
    assert_eq!(s3[2].roots, ["org.scala-lang:scala3-repl_3:3.9.0"]);
    assert!(s3[2].transitive);

    let s3_rc = boot_roots("3.8.0-RC1");
    assert_eq!(s3_rc.len(), 3);
    assert_eq!(s3_rc[2].name, "scala-repl@3.8.0-RC1");

    for older in ["3.7.4", "3.3.4", "2.13.18", "2.12.21"] {
        assert_eq!(boot_roots(older).len(), 2, "{older} bundles the REPL in scala-compiler");
    }

    let s2 = boot_roots("2.13.18");
    assert_eq!(s2[1].roots[0], format!("org.scala-sbt:compiler-bridge_2.13:{ZINC_VERSION}"));
    assert_eq!(s2[1].name, format!("compiler-bridge@2.13.18+zinc-{ZINC_VERSION}"), "a Zinc upgrade re-resolves it");
}

#[test]
fn scala3_repl_artifact_detection() {
    for v in ["3.9.0", "3.8.0", "3.8.0-RC1", "3.10.2-RC2"] {
        assert!(scala3_uses_repl_artifact(v), "{v} should use scala3-repl_3");
    }
    for v in ["3.7.4", "3.3.4", "2.13.18", "2.12.21", "3.foo.8"] {
        assert!(!scala3_uses_repl_artifact(v), "{v} should not use scala3-repl_3");
    }
}

#[test]
fn boot_inputs_track_repositories_and_context() {
    let ctx = LockContext { systems: vec!["linux-x86_64".into()], default_systems: Some(1), jdk: "25".into() };
    let central = vec![Repo {
        id: "central".into(),
        url: repo::CENTRAL_URL.into(),
        credentials: None,
        allow_insecure_credentials: false,
        ..Default::default()
    }];
    let other = vec![Repo {
        id: "apache".into(),
        url: "https://repo.maven.apache.org/maven2/".into(),
        credentials: None,
        allow_insecure_credentials: false,
        ..Default::default()
    }];
    let base = boot_inputs_hash(&central, &ctx);
    assert_eq!(base, boot_inputs_hash(&central, &ctx));
    assert_ne!(base, boot_inputs_hash(&other, &ctx));
    assert_ne!(base, boot_inputs_hash(&central, &LockContext { jdk: "21".into(), ..ctx.clone() }));
    assert_eq!(
        base,
        boot_inputs_hash(&central, &LockContext { default_systems: None, ..ctx.clone() }),
        "where the set came from is not an input"
    );
    // `exclusiveGroups` and `alsoServes` are inputs; without them the hash is unchanged.
    let grouped = vec![Repo { exclusive_groups: vec!["com.acme".into()], ..central[0].clone() }];
    let also = vec![Repo { also_serves: vec!["org.apache.kafka".into()], ..central[0].clone() }];
    assert_ne!(base, boot_inputs_hash(&grouped, &ctx));
    assert_ne!(base, boot_inputs_hash(&also, &ctx));
    assert_ne!(boot_inputs_hash(&grouped, &ctx), boot_inputs_hash(&also, &ctx));
}

/// Loads a workspace of `modules/<name>/scpk.yaml` files on Scala 3.9.0.
fn workspace(modules: &[(&str, &str)]) -> (tempfile::TempDir, Workspace, Graph) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("scpk-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n")
        .unwrap();
    for (name, manifest) in modules {
        let module = dir.path().join("modules").join(name);
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("scpk.yaml"), manifest).unwrap();
    }
    let ws = scpk_model::workspace::load(dir.path()).unwrap();
    let graph = Graph::build(&ws).unwrap();
    (dir, ws, graph)
}

fn hash_of(modules: &[(&str, &str)], id: &str) -> String {
    let (_dir, ws, graph) = workspace(modules);
    let ctx = lock_context(&ws, &Lockfile::default(), false, false).ctx;
    inputs_hash(&ws, &graph, ws.variant(id).unwrap(), &[], &ctx)
}

#[test]
fn upstream_edge_changes_reach_downstream_hashes() {
    // a compile-depends on b and runtime-depends on c; b then gains a compile edge to c,
    // which moves c into a's compile closure without changing the union of a's closures.
    let a = "dependencies:\n  b: workspace:*\nruntimeDependencies:\n  c: workspace:*\n";
    let c = "dependencies:\n  org.typelevel::cats-core: 2.13.0\n";
    let before = hash_of(&[("a", a), ("b", "dependencies:\n  g:x: '1.0'\n"), ("c", c)], "a@jvm-3");
    let after = hash_of(&[("a", a), ("b", "dependencies:\n  g:x: '1.0'\n  c: workspace:*\n"), ("c", c)], "a@jvm-3");
    assert_ne!(before, after);
    let runtime = hash_of(
        &[("a", a), ("b", "dependencies:\n  g:x: '1.0'\nruntimeDependencies:\n  c: workspace:*\n"), ("c", c)],
        "a@jvm-3",
    );
    assert_ne!(after, runtime, "an upstream edge changing scope re-locks downstream");
}

#[test]
fn moving_an_exact_version_to_a_catalog_keeps_inputs_hash() {
    let inline = "dependencies:\n  g:x: '1.0'\n";
    let via_catalog = "dependencies:\n  g:x: catalog\n";
    let (dir, _, _) = workspace(&[("a", inline)]);
    std::fs::write(
        dir.path().join("scpk-workspace.yaml"),
        "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\ncatalog:\n  g:x: '1.0'\n",
    )
    .unwrap();
    let hash = |manifest: &str| {
        std::fs::write(dir.path().join("modules/a/scpk.yaml"), manifest).unwrap();
        let ws = scpk_model::workspace::load(dir.path()).unwrap();
        let graph = Graph::build(&ws).unwrap();
        inputs_hash(
            &ws,
            &graph,
            ws.variant("a@jvm-3").unwrap(),
            &[],
            &lock_context(&ws, &Lockfile::default(), false, false).ctx,
        )
    };
    assert_eq!(hash(inline), hash(via_catalog));
}

#[test]
fn a_repository_move_keeps_integrity_only_for_identical_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("x-1.jar");
    std::fs::write(&file, b"bytes").unwrap();
    let repos = vec![
        Repo {
            id: "a".into(),
            url: "https://a.example/".into(),
            credentials: None,
            allow_insecure_credentials: false,
            ..Default::default()
        },
        Repo {
            id: "b".into(),
            url: "https://b.example/".into(),
            credentials: None,
            allow_insecure_credentials: false,
            ..Default::default()
        },
    ];
    let resolved = |repo: &str| ResolvedArtifact {
        key: "g:x:1".into(),
        file: file.clone(),
        url: format!("https://{repo}.example/g/x/1/x-1.jar"),
    };
    let mut lock = Lockfile::default();
    record_artifacts(&mut lock, &[resolved("a")], &repos).unwrap();
    let locked = lock.artifacts["g:x:1"].clone();
    record_artifacts(&mut lock, &[resolved("b")], &repos).unwrap();
    assert_eq!(lock.artifacts["g:x:1"], ArtifactLock { repo: "b".into(), ..locked.clone() });

    std::fs::write(&file, b"other").unwrap();
    let err = record_artifacts(&mut lock, &[resolved("a")], &repos).unwrap_err().to_string();
    assert!(err.contains("serves different bytes"), "{err}");
    assert_eq!(lock.artifacts["g:x:1"].repo, "b", "the lock entry is unchanged");

    // `b` now points at another URL serving other bytes: the same id is no excuse.
    let moved = vec![Repo { url: "https://a.example/".into(), ..repos[1].clone() }];
    let resolved_from_a = ResolvedArtifact { url: "https://a.example/g/x/1/x-1.jar".into(), ..resolved("a") };
    let err = record_artifacts(&mut lock, [&resolved_from_a], &moved).unwrap_err().to_string();
    assert!(err.contains("serves different bytes") && err.contains("repository `b`"), "{err}");
    std::fs::write(&file, b"bytes").unwrap();
    record_artifacts(&mut lock, &[resolved_from_a], &moved).unwrap();
    assert_eq!(lock.artifacts["g:x:1"], ArtifactLock { repo: "b".into(), ..locked });
}

#[test]
fn restores_try_the_hint_then_the_allowed_repositories() {
    let repo = |id: &str, groups: &[&str]| Repo {
        id: id.into(),
        url: format!("https://{id}.example/m/"),
        exclusive_groups: groups.iter().map(|g| g.to_string()).collect(),
        ..Default::default()
    };
    let repos = vec![repo("central", &[]), repo("other", &[]), repo("acme", &["com.acme"])];
    let mut lock = Lockfile::default();
    let entry = |repo: &str| ArtifactLock { repo: repo.into(), sha256: "0".into(), size: 1 };
    lock.boot.insert("x".into(), boot_list(&["g:x:1", "com.acme:y:1", "g:z:1"]));
    lock.artifacts.insert("g:x:1".into(), entry("other"));
    lock.artifacts.insert("com.acme:y:1".into(), entry("central"));
    lock.artifacts.insert("g:z:1".into(), entry("removed"));
    let dir = tempfile::tempdir().unwrap();
    let items = fetch_items(&lock, &repos, dir.path(), &mut Vec::new()).unwrap();
    let urls = |key: &str| -> Vec<String> {
        let item = items.iter().find(|i| i.key == key).unwrap();
        std::iter::once(item).chain(&item.fallbacks).map(|i| i.url.clone()).collect()
    };
    // The recorded repository first, then the others in declared order; never `acme`, whose
    // `groups` don't cover `g`.
    assert_eq!(urls("g:x:1"), ["https://other.example/m/g/x/1/x-1.jar", "https://central.example/m/g/x/1/x-1.jar"]);
    // An internal artifact is restored only from the repository its group belongs to, whatever
    // the hint says.
    assert_eq!(urls("com.acme:y:1"), ["https://acme.example/m/com/acme/y/1/y-1.jar"]);
    // A repository that is no longer configured is simply not asked.
    assert_eq!(urls("g:z:1"), ["https://central.example/m/g/z/1/z-1.jar", "https://other.example/m/g/z/1/z-1.jar"]);
    // Every repository restricted, none covering the group: an error.
    let err = fetch_items(&lock, &repos[2..], dir.path(), &mut Vec::new()).unwrap_err();
    assert!(err.to_string().contains("no repository serves group `g`"), "{err}");
}

#[test]
fn another_repositorys_cached_copy_is_used_only_if_its_sha256_matches() {
    let repos: Vec<Repo> = ["central", "other"]
        .iter()
        .map(|id| Repo { id: id.to_string(), url: format!("https://{id}.example/"), ..Default::default() })
        .collect();
    let cache = tempfile::tempdir().unwrap();
    let good = cache.path().join("good");
    std::fs::write(&good, b"right").unwrap();
    let mut lock = Lockfile::default();
    lock.boot.insert("x".into(), boot_list(&["g:x:1"]));
    lock.artifacts.insert(
        "g:x:1".into(),
        ArtifactLock { repo: "central".into(), sha256: fs_util::sha256_file(&good).unwrap(), size: 5 },
    );
    let other_copy = cache::cache_path(cache.path(), "https://other.example/g/x/1/x-1.jar", None).unwrap();
    std::fs::create_dir_all(other_copy.parent().unwrap()).unwrap();
    let first_url = |lock: &Lockfile| fetch_items(lock, &repos, cache.path(), &mut Vec::new()).unwrap()[0].url.clone();
    // Same size, other bytes: not used; the hint stays first (and is what a download asks).
    std::fs::write(&other_copy, b"wrong").unwrap();
    assert_eq!(first_url(&lock), "https://central.example/g/x/1/x-1.jar");
    std::fs::write(&other_copy, b"right").unwrap();
    assert_eq!(first_url(&lock), "https://other.example/g/x/1/x-1.jar");
}

#[test]
fn fallback_verdict_is_cached_and_invalidated_on_change_or_verify() {
    use std::cell::Cell;
    use std::time::Duration;

    let repos: Vec<Repo> = ["central", "other"]
        .iter()
        .map(|id| Repo { id: id.to_string(), url: format!("https://{id}.example/"), ..Default::default() })
        .collect();
    let cache = tempfile::tempdir().unwrap();
    let good = cache.path().join("good");
    std::fs::write(&good, b"right").unwrap();
    let expected_sha = fs_util::sha256_file(&good).unwrap();
    let mut lock = Lockfile::default();
    lock.boot.insert("x".into(), boot_list(&["g:x:1"]));
    lock.artifacts
        .insert("g:x:1".into(), ArtifactLock { repo: "central".into(), sha256: expected_sha.clone(), size: 5 });
    let other_copy = cache::cache_path(cache.path(), "https://other.example/g/x/1/x-1.jar", None).unwrap();
    std::fs::create_dir_all(other_copy.parent().unwrap()).unwrap();
    std::fs::write(&other_copy, b"right").unwrap();

    let keys: BTreeSet<String> = lock.referenced_artifacts().into_iter().map(str::to_string).collect();
    let probe = |verify: bool| -> (net_fetch::FetchItem, usize) {
        let calls = Cell::new(0usize);
        let items = fetch::fetch_items_with_hasher(
            |k| lock.artifacts.get(k),
            &keys,
            &repos,
            cache.path(),
            verify,
            &mut Vec::new(),
            |p| {
                calls.set(calls.get() + 1);
                fs_util::sha256_file(p)
            },
        )
        .unwrap();
        (items.into_iter().next().unwrap(), calls.get())
    };

    // First restore hashes the fallback copy once and persists the verdict.
    let (item, calls) = probe(false);
    assert_eq!(item.url, "https://other.example/g/x/1/x-1.jar");
    assert_eq!(calls, 1);
    assert!(fs_util::has_verdict(&other_copy));

    // Second restore skips hashing completely.
    let (item, calls) = probe(false);
    assert_eq!(item.url, "https://other.example/g/x/1/x-1.jar");
    assert_eq!(calls, 0);

    // Changing mtime with corrupt content invalidates the verdict, hashes once, rejects
    // promotion, marks the fallback copy for verification, and removes the stale verdict.
    let t0 = std::fs::metadata(&other_copy).unwrap().modified().unwrap();
    std::fs::write(&other_copy, b"wrong").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&other_copy)
        .unwrap()
        .set_modified(t0 + Duration::from_secs(2))
        .unwrap();
    let (item, calls) = probe(false);
    assert_eq!(item.url, "https://central.example/g/x/1/x-1.jar");
    assert_eq!(calls, 1);
    assert!(item.fallbacks[0].verify_cached);
    assert!(!fs_util::has_verdict(&other_copy));

    // Restore valid content and verify once; changing size invalidates and clears the verdict.
    std::fs::write(&other_copy, b"right").unwrap();
    let (item, calls) = probe(false);
    assert_eq!((item.url.as_str(), calls), ("https://other.example/g/x/1/x-1.jar", 1));
    assert!(fs_util::has_verdict(&other_copy));
    std::fs::write(&other_copy, b"tiny").unwrap();
    let (item, calls) = probe(false);
    assert_eq!((item.url.as_str(), calls), ("https://central.example/g/x/1/x-1.jar", 0));
    assert!(!fs_util::has_verdict(&other_copy));

    // Restore valid content, seed verdict, then simulate silent corruption keeping `(len, mtime)`.
    std::fs::write(&other_copy, b"right").unwrap();
    let (_, calls) = probe(false);
    assert_eq!(calls, 1);
    let stamp_time = std::fs::metadata(&other_copy).unwrap().modified().unwrap();
    std::fs::write(&other_copy, b"wrong").unwrap();
    std::fs::OpenOptions::new().write(true).open(&other_copy).unwrap().set_modified(stamp_time).unwrap();
    // `--verify` bypasses the cached verdict, detects corruption, and clears the verdict.
    let (item, calls) = probe(true);
    assert_eq!(item.url, "https://central.example/g/x/1/x-1.jar");
    assert_eq!(calls, 1);
    assert!(item.fallbacks[0].verify_cached);
    assert!(!fs_util::has_verdict(&other_copy));
}

#[test]
fn an_internal_artifact_found_elsewhere_is_refused() {
    let repos = vec![
        Repo { id: "public".into(), url: "https://public.example/".into(), ..Default::default() },
        Repo {
            id: "acme".into(),
            url: "https://acme.example/".into(),
            exclusive_groups: vec!["com.acme".into()],
            ..Default::default()
        },
    ];
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("x.jar");
    std::fs::write(&file, b"jar").unwrap();
    let from = |host: &str, key: &str, path: &str| ResolvedArtifact {
        key: key.into(),
        file: file.clone(),
        url: format!("https://{host}.example/{path}"),
    };
    let mut lock = Lockfile::default();
    // Resolver missed at acme and took com.acme:x from public: refused, not locked.
    let err = record_artifacts(&mut lock, &[from("public", "com.acme:x:1", "com/acme/x/1/x-1.jar")], &repos)
        .unwrap_err()
        .to_string();
    assert!(err.contains("com.acme:x:1 was found in repository `public`"), "{err}");
    assert!(err.contains("may only come from `acme`") && err.contains("dependency confusion"), "{err}");
    assert!(lock.artifacts.is_empty());
    // The other direction: an uncovered group served by a repository with `exclusiveGroups` (a
    // combined URL that also proxies Central) is refused too, not relabelled.
    let err =
        record_artifacts(&mut lock, &[from("acme", "org.x:y:1", "org/x/y/1/y-1.jar")], &repos).unwrap_err().to_string();
    assert!(err.contains("org.x:y:1 was served by repository `acme`"), "{err}");
    assert!(err.contains("may only come from `public`"), "{err}");
    assert!(err.contains("internal-only repository URL") && err.contains("mirror of `central`"), "{err}");
    assert!(lock.artifacts.is_empty());

    // The same through a user config mirror: the mirror, one machine's setting, is to blame,
    // not the repository's URL in the workspace.
    let mirror = |url: &str| {
        Some(repo::Mirror {
            url: url.into(),
            matched: "acme".into(),
            upstream_dates: None,
            allow_insecure_credentials: false,
        })
    };
    let mirrored = vec![repos[0].clone(), Repo { mirror: mirror("https://nexus.example/group/"), ..repos[1].clone() }];
    let err = record_artifacts(&mut lock, &[from("nexus", "org.x:y:1", "group/org/x/y/1/y-1.jar")], &mirrored)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("served by repository `acme` through the user config mirror https://nexus.example/group/"),
        "{err}"
    );
    assert!(err.contains("point the mirror at an internal-only URL") && err.contains("don't mirror `acme`"), "{err}");
    assert!(!err.contains("point `acme` at"), "the workspace URL is fine: {err}");
    let mirrored = vec![Repo { mirror: mirror("https://nexus.example/group/"), ..repos[0].clone() }, repos[1].clone()];
    let err = record_artifacts(&mut lock, &[from("nexus", "com.acme:x:1", "group/com/acme/x/1/x-1.jar")], &mirrored)
        .unwrap_err()
        .to_string();
    assert!(err.contains("found in repository `public` through the user config mirror"), "{err}");
    assert!(err.contains("dependency confusion") && err.contains("don't mirror `public` with it"), "{err}");
    assert!(lock.artifacts.is_empty());
}

#[test]
fn groups_pick_repositories_by_longest_prefix() {
    let repo = |id: &str, exclusive: &[&str], also: &[&str]| Repo {
        id: id.into(),
        url: format!("https://{id}.example/"),
        exclusive_groups: exclusive.iter().map(|g| g.to_string()).collect(),
        also_serves: also.iter().map(|g| g.to_string()).collect(),
        ..Default::default()
    };
    let repos = vec![
        repo("central", &[], &[]),
        repo("acme", &["com.acme"], &[]),
        repo("internal", &["com.acme.internal"], &[]),
        repo("mirror-of-internal", &["com.acme.internal", "org.x"], &[]),
        repo("confluent", &["io.confluent"], &["org.apache.kafka"]),
    ];
    let ids =
        |group: &str| -> Vec<String> { repo::allowed_repos(&repos, group).into_iter().map(|r| r.id.clone()).collect() };
    assert_eq!(ids("com.acme"), ["acme"]);
    assert_eq!(ids("com.acme.util"), ["acme"]);
    assert_eq!(ids("com.acme.internal.db"), ["internal", "mirror-of-internal"], "longest prefix; ties keep order");
    assert_eq!(ids("com.acmes"), ["central"], "prefixes end at a dot");
    assert_eq!(ids("org.x"), ["mirror-of-internal"]);
    assert_eq!(ids("org.typelevel"), ["central"]);
    assert_eq!(ids("io.confluent.kafka"), ["confluent"], "exclusiveGroups is exclusive");
    assert_eq!(ids("org.apache.kafka"), ["central", "confluent"], "alsoServes is non-exclusive in declared order");
    assert_eq!(ids("org.apache.kafka.clients"), ["central", "confluent"]);
}

#[test]
fn invalid_lock_keys_are_errors() {
    let mut lock = Lockfile::default();
    lock.boot.insert("x".into(), boot_list(&["g:..:1"]));
    lock.artifacts.insert("g:..:1".into(), ArtifactLock { repo: "central".into(), sha256: "0".into(), size: 1 });
    let repos = vec![Repo {
        id: "central".into(),
        url: repo::CENTRAL_URL.into(),
        credentials: None,
        allow_insecure_credentials: false,
        ..Default::default()
    }];
    let err = fetch_items(&lock, &repos, Path::new("/c"), &mut Vec::new()).unwrap_err();
    assert!(err.to_string().contains("invalid artifact key"), "{err}");
}

#[test]
fn repo_matching_prefers_longest_prefix() {
    let repos = vec![
        Repo {
            id: "a".into(),
            url: "https://h/".into(),
            credentials: None,
            allow_insecure_credentials: false,
            ..Default::default()
        },
        Repo {
            id: "b".into(),
            url: "https://h/maven/".into(),
            credentials: None,
            allow_insecure_credentials: false,
            ..Default::default()
        },
    ];
    assert_eq!(repo_for_url(&repos, "https://h/maven/x.jar").unwrap().id, "b");
    assert_eq!(repo_for_url(&repos, "https://h/other/x.jar").unwrap().id, "a");
    assert!(repo_for_url(&repos, "https://elsewhere/x.jar").is_none());
}

#[test]
fn mirror_urls_map_back_to_repository_ids() {
    let mirror = |url: &str| {
        Some(repo::Mirror {
            url: url.into(),
            matched: "*".into(),
            upstream_dates: None,
            allow_insecure_credentials: false,
        })
    };
    let repos = vec![
        Repo { id: "central".into(), url: "https://c/".into(), mirror: mirror("https://m/all/"), ..Default::default() },
        Repo { id: "acme".into(), url: "https://a/".into(), mirror: mirror("https://m/all/"), ..Default::default() },
        Repo { id: "own".into(), url: "https://o/".into(), mirror: mirror("https://m/all/own/"), ..Default::default() },
    ];
    assert_eq!(repo_for_url(&repos, "https://m/all/g/a/1/a-1.jar").unwrap().id, "central", "the first sharer");
    assert_eq!(repo_for_url(&repos, "https://m/all/own/g/a/1/a-1.jar").unwrap().id, "own");
    assert!(repo_for_url(&repos, "https://c/g/a/1/a-1.jar").is_none(), "not downloaded from the mirror");

    // The lock records the repository id, and the fetcher downloads from the mirror.
    let mut lock = Lockfile::default();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a-1.jar");
    std::fs::write(&file, b"jar").unwrap();
    let resolved = ResolvedArtifact { key: "g:a:1".into(), file, url: "https://m/all/own/g/a/1/a-1.jar".into() };
    record_artifacts(&mut lock, [&resolved], &repos).unwrap();
    assert_eq!(lock.artifacts["g:a:1"].repo, "own");
    lock.boot.insert("b".into(), boot_list(&["g:a:1"]));
    let items = fetch_items(&lock, &repos, Path::new("/c"), &mut Vec::new()).unwrap();
    assert_eq!(items[0].url, "https://m/all/own/g/a/1/a-1.jar");
    assert_eq!(items[0].dest, Path::new("/c/https/m/all/own/g/a/1/a-1.jar"));
}

#[test]
fn the_fetcher_sends_an_origins_credentials() {
    let token = repo::RepoCredentials::Bearer { token: repo::Secret::Literal("t0k".into()) };
    let repos = vec![
        Repo {
            id: "acme".into(),
            url: "https://acme.example/libs/".into(),
            credentials: Some(token),
            ..Default::default()
        },
        Repo {
            id: "central".into(),
            url: repo::CENTRAL_URL.into(),
            mirror: Some(repo::Mirror {
                url: "https://acme.example:443/remote/".into(),
                matched: "*".into(),
                upstream_dates: None,
                allow_insecure_credentials: false,
            }),
            ..Default::default()
        },
    ];
    let mut lock = Lockfile::default();
    lock.artifacts.insert("g:a:1".into(), ArtifactLock { repo: "central".into(), sha256: "0".into(), size: 1 });
    lock.boot.insert("b".into(), boot_list(&["g:a:1"]));
    let items = fetch_items(&lock, &repos, Path::new("/c"), &mut Vec::new()).unwrap();
    assert_eq!(items[0].auth, Ok(Some(Auth::Bearer("t0k".into()))));
    assert!(items[0].dest.starts_with("/c/https/token%40acme.example%3A443/remote/"), "{}", items[0].dest.display());
}

#[test]
fn a_notice_keeps_the_error_it_is_added_to() {
    let failure = net_fetch::FetchFailure {
        errors: vec![net_fetch::FetchError::Proxy("HTTPS_PROXY: bad".into())],
        attempted: BTreeMap::new(),
    };
    let e =
        InstallError::WithNotice { error: Box::new(InstallError::Fetch(failure)), notice: "settings.xml: …".into() };
    assert_eq!(e.to_string(), "HTTPS_PROXY: bad\n  note: settings.xml: …");
    let InstallError::WithNotice { error, .. } = e else { unreachable!() };
    assert!(matches!(*error, InstallError::Fetch(ref f) if f.errors.len() == 1));
}

#[test]
fn relocking_through_a_shared_mirror_keeps_existing_repository_ids() {
    let mirror = Some(repo::Mirror {
        url: "https://m/all/".into(),
        matched: "*".into(),
        upstream_dates: None,
        allow_insecure_credentials: false,
    });
    let repos = vec![
        Repo { id: "central".into(), url: "https://c/".into(), mirror: mirror.clone(), ..Default::default() },
        Repo { id: "acme".into(), url: "https://a/".into(), mirror, ..Default::default() },
    ];
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("x-1.jar");
    std::fs::write(&file, b"jar").unwrap();
    let (size, sha256) = (3, fs_util::sha256_file(&file).unwrap());
    // Locked without the mirror: `g:x:1` exists only in acme.
    let mut lock = Lockfile::default();
    lock.artifacts.insert("g:x:1".into(), ArtifactLock { repo: "acme".into(), sha256: sha256.clone(), size });
    lock.artifacts.insert("g:y:1".into(), ArtifactLock { repo: "central".into(), sha256: sha256.clone(), size });
    let via_mirror = |key: &str, path: &str| ResolvedArtifact {
        key: key.into(),
        file: file.clone(),
        url: format!("https://m/all/{path}"),
    };
    let resolved = [via_mirror("g:x:1", "g/x/1/x-1.jar"), via_mirror("g:y:1", "g/y/1/y-1.jar")];
    record_artifacts(&mut lock, &resolved, &repos).unwrap();
    assert_eq!(lock.artifacts["g:x:1"].repo, "acme", "a restore without the mirror still finds it");
    assert_eq!(lock.artifacts["g:y:1"].repo, "central");
    // A new artifact gets the first sharer: the id is a hint, and a restore without the
    // mirror that misses there asks the others (no lookup, no error).
    record_artifacts(&mut lock, &[via_mirror("g:z:1", "g/z/1/z-1.jar")], &repos).unwrap();
    assert_eq!(lock.artifacts["g:z:1"], ArtifactLock { repo: "central".into(), sha256: sha256.clone(), size });
    // `exclusiveGroups` decide among the sharers of one mirror.
    let grouped = vec![repos[0].clone(), Repo { exclusive_groups: vec!["com.acme".into()], ..repos[1].clone() }];
    record_artifacts(&mut lock, &[via_mirror("com.acme:w:1", "com/acme/w/1/w-1.jar")], &grouped).unwrap();
    assert_eq!(lock.artifacts["com.acme:w:1"].repo, "acme");
    record_artifacts(&mut lock, &[via_mirror("g:v:1", "g/v/1/v-1.jar")], &grouped).unwrap();
    assert_eq!(lock.artifacts["g:v:1"].repo, "central");
    let only_acme = vec![Repo { exclusive_groups: vec!["com.acme".into()], ..repos[1].clone() }];
    let err = record_artifacts(&mut lock, &[via_mirror("g:u:1", "g/u/1/u-1.jar")], &only_acme).unwrap_err();
    assert!(err.to_string().contains("no repository serves group `g`"), "{err}");
    // An id that no longer shares the mirror is re-derived.
    let unshared = vec![repos[0].clone(), Repo { mirror: None, ..repos[1].clone() }];
    record_artifacts(&mut lock, &[via_mirror("g:x:1", "g/x/1/x-1.jar")], &unshared).unwrap();
    assert_eq!(lock.artifacts["g:x:1"].repo, "central");
}

#[test]
fn inputs_hashes_are_deterministic_and_sensitive_to_context() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("scpk-workspace.yaml"),
        "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n  jdk: temurin:21\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("modules/a")).unwrap();
    std::fs::write(
        dir.path().join("modules/a/scpk.yaml"),
        "dependencies:\n  org.typelevel::cats-core: 2.13.0\n  g:x: '1.0'\n",
    )
    .unwrap();
    let ws = scpk_model::workspace::load(dir.path()).unwrap();
    let graph = Graph::build(&ws).unwrap();
    let repos = vec![Repo { id: "central".into(), url: repo::CENTRAL_URL.into(), ..Default::default() }];
    let ctx = LockContext { systems: vec!["linux-x86_64".into()], default_systems: Some(1), jdk: "21".into() };
    let v = ws.variant("a@jvm-3").unwrap();
    let h1 = inputs_hash(&ws, &graph, v, &repos, &ctx);
    assert_eq!(h1, inputs_hash(&ws, &graph, v, &repos, &ctx));
    let two = LockContext { systems: vec!["linux-x86_64".into(), "macos-aarch64".into()], ..ctx.clone() };
    assert_ne!(inputs_hash(&ws, &graph, v, &repos, &two), h1);
    assert_ne!(boot_inputs_hash(&repos, &two), boot_inputs_hash(&repos, &ctx));
}

#[test]
fn install_lock_serializes_same_process_threads() {
    let dir = tempfile::tempdir().unwrap();
    let guard = InstallGuard::acquire(dir.path(), None).unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
    let root = dir.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let _g = InstallGuard::acquire(&root, None).unwrap();
        acquired_tx.send(()).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(
        acquired_rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(),
        "second thread must wait while first thread holds the install lock"
    );
    drop(guard);
    acquired_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    handle.join().unwrap();
}

#[test]
fn frozen_install_does_not_take_or_block_on_install_lock() {
    let (dir, ws, graph) = workspace(&[("a", "scala: none\n")]);
    let (repos, _) = repositories(&ws).unwrap();
    let ctx = lock_context(&ws, &Lockfile::default(), false, false).ctx;
    let sys: Vec<&str> = ctx.systems.iter().map(String::as_str).collect();
    let mut lock = header(&sys, ctx.default_systems);
    lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
    for b in boot_roots(JAVA_ONLY_SCALA) {
        lock.boot.insert(b.name, Classpath::default());
    }
    let v = ws.variant("a@jvm").unwrap();
    lock.variants.insert(
        v.id.clone(),
        VariantLock { inputs_hash: inputs_hash(&ws, &graph, v, &repos, &ctx), ..Default::default() },
    );
    lock.write(dir.path()).unwrap();

    // A frozen install without an existing `.scpk` dir must not create `.scpk/install.lock`.
    let host = test_host();
    install(&ws, &graph, &host, InstallOptions { frozen: true, ..Default::default() }).unwrap();
    assert!(!dir.path().join(".scpk/install.lock").exists());

    // Even while a non-frozen install holds `.scpk/install.lock`, `--frozen` does not block.
    let _guard = InstallGuard::acquire(dir.path(), None).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let res = install(&ws, &graph, &test_host(), InstallOptions { frozen: true, ..Default::default() });
        done_tx.send(res).unwrap();
    });
    done_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
    handle.join().unwrap();
}

#[test]
fn install_rejects_an_old_selection_but_install_current_adopts_the_new_snapshot() {
    let (dir, ws_old, graph_old) = workspace(&[("a", "scala: none\n"), ("b", "scala: none\n")]);
    let (repos, _) = repositories(&ws_old).unwrap();
    let ctx = lock_context(&ws_old, &Lockfile::default(), false, false).ctx;
    let sys: Vec<&str> = ctx.systems.iter().map(String::as_str).collect();
    let mut lock = header(&sys, ctx.default_systems);
    lock.native_mappings = Some(scpk_model::natives::BUILT_IN.version);
    lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
    for b in boot_roots(JAVA_ONLY_SCALA) {
        lock.boot.insert(b.name, Classpath::default());
    }
    for id in ["a@jvm", "b@jvm"] {
        let v = ws_old.variant(id).unwrap();
        lock.variants.insert(
            id.into(),
            VariantLock { inputs_hash: inputs_hash(&ws_old, &graph_old, v, &repos, &ctx), ..Default::default() },
        );
    }
    lock.write(dir.path()).unwrap();

    // Reproduce the state after a writer publishes its manifest and lock. The CLI
    // transaction tests separately synchronize an actual caller on guard contention.
    let guard = InstallGuard::acquire(dir.path(), None).unwrap();
    std::fs::write(dir.path().join("modules/b/scpk.yaml"), "scala: none\ndependencies:\n  a: workspace:*\n").unwrap();
    let ws_new = scpk_model::workspace::load(dir.path()).unwrap();
    let graph_new = Graph::build(&ws_new).unwrap();
    let b_new = ws_new.variant("b@jvm").unwrap();
    let new_hash = inputs_hash(&ws_new, &graph_new, b_new, &repos, &ctx);
    lock.variants.insert(
        "b@jvm".into(),
        VariantLock {
            inputs_hash: new_hash.clone(),
            compile_classpath: Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into(), test: false }]),
            runtime_classpath: Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into(), test: false }]),
            test_compile_classpath: Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into(), test: false }]),
            test_runtime_classpath: Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into(), test: false }]),
            ..Default::default()
        },
    );
    lock.write(dir.path()).unwrap();

    let published = std::fs::read(dir.path().join(scpk_model::lockfile::LOCK_FILE)).unwrap();
    drop(guard);
    let err = install(&ws_old, &graph_old, &test_host(), InstallOptions::default()).unwrap_err();
    assert!(matches!(err, InstallError::Workspace(_)));
    assert!(err.to_string().contains("workspace changed while waiting"), "{err}");
    assert_eq!(std::fs::read(dir.path().join(scpk_model::lockfile::LOCK_FILE)).unwrap(), published);
    // An explicit install without selected targets can take the entire updated snapshot.
    let current = install_current(ws_old, graph_old, &test_host(), InstallOptions::default()).unwrap();
    assert_eq!(current.workspace, ws_new);
    assert_eq!(current.graph, graph_new);
    let installed = current.installed;
    assert!(installed.summary.relocked.is_empty());
    assert_eq!(
        ClasspathKind::Compile.entries(installed.lock.variant("b@jvm").unwrap()),
        [&ClasspathEntry::Module { module: "a@jvm".into(), test: false }]
    );
    let final_lock = Lockfile::read(dir.path()).unwrap().unwrap();
    assert_eq!(final_lock.variants["b@jvm"].inputs_hash, new_hash);
    assert_eq!(
        final_lock.variants["b@jvm"].compile_classpath,
        Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into(), test: false }])
    );
}

#[test]
fn rollback_lockfile_restores_only_when_unmodified_by_concurrent_install() {
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join(scpk_model::lockfile::LOCK_FILE);
    let prev = b"lockfileVersion: 1\n# previous\n";
    let newer = b"lockfileVersion: 1\n# newer\n";
    let write = || Lockfile::default().write_tracking(dir.path()).unwrap().unwrap();

    // When no previous lock existed and ours is still on disk, rollback removes it.
    rollback_lockfile(dir.path(), write()).unwrap();
    assert!(!lock_path.exists());

    std::fs::write(&lock_path, prev).unwrap();
    rollback_lockfile(dir.path(), write()).unwrap();
    assert_eq!(std::fs::read(&lock_path).unwrap(), prev);

    let ours = write();
    std::fs::write(&lock_path, newer).unwrap();
    let err = rollback_lockfile(dir.path(), ours).unwrap_err();
    assert!(err.0.contains("scpk-lock.yaml"));
    assert_eq!(std::fs::read(&lock_path).unwrap(), newer);
}

#[test]
fn upstream_targets_and_inputs_hash_follow_workspace_test_transitively() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("scpk-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n").unwrap();
    for (m, body) in [
        ("a", "testDependencies:\n  org.scalameta::munit: 1.2.1\n"),
        ("b", "testDependencies:\n  a: workspace:test\n"),
        ("c", "testDependencies:\n  b: workspace:test\n"),
        ("d", "dependencies:\n  a: workspace:*\n"),
    ] {
        let p = root.join("modules").join(m);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("scpk.yaml"), body).unwrap();
    }
    let ws = scpk_model::workspace::load(root).unwrap();
    let graph = Graph::build(&ws).unwrap();

    let ups_c = upstream_targets(&graph, "c@jvm-3", ClasspathKind::TestCompile);
    assert_eq!(
        ups_c,
        vec![
            UpstreamTarget { variant: "a@jvm-3".into(), test: true },
            UpstreamTarget { variant: "b@jvm-3".into(), test: true },
            UpstreamTarget { variant: "a@jvm-3".into(), test: false },
            UpstreamTarget { variant: "b@jvm-3".into(), test: false },
        ]
    );
    // Main classpaths remain unaffected by `workspace:test`.
    assert!(upstream_targets(&graph, "c@jvm-3", ClasspathKind::Compile).is_empty());

    let ctx = LockContext { systems: vec!["linux-x86_64".into()], default_systems: Some(1), jdk: "25".into() };
    let c_before = inputs_hash(&ws, &graph, ws.variant("c@jvm-3").unwrap(), &[], &ctx);
    let d_before = inputs_hash(&ws, &graph, ws.variant("d@jvm-3").unwrap(), &[], &ctx);

    // Changing `a`'s testDependencies must invalidate `c` (via `workspace:test`), NOT `d` (`workspace:*`).
    std::fs::write(root.join("modules/a/scpk.yaml"), "testDependencies:\n  org.scalameta::munit: 1.2.2\n").unwrap();
    let ws2 = scpk_model::workspace::load(root).unwrap();
    let graph2 = Graph::build(&ws2).unwrap();
    let c_after = inputs_hash(&ws2, &graph2, ws2.variant("c@jvm-3").unwrap(), &[], &ctx);
    let d_after = inputs_hash(&ws2, &graph2, ws2.variant("d@jvm-3").unwrap(), &[], &ctx);
    assert_ne!(c_before, c_after, "c should re-lock when upstream a testDependencies changes");
    assert_eq!(d_before, d_after, "d uses workspace:* so its inputsHash must not change");
}

#[test]
fn frozen_install_reports_caller_boot_spec_frozen_label() {
    let (dir, ws, graph) = workspace(&[("a", "scala: none\n")]);
    let (repos, _) = repositories(&ws).unwrap();
    let ctx = lock_context(&ws, &Lockfile::default(), false, false).ctx;
    let sys: Vec<&str> = ctx.systems.iter().map(String::as_str).collect();
    let mut lock = header(&sys, ctx.default_systems);
    lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
    for b in boot_roots(JAVA_ONLY_SCALA) {
        lock.boot.insert(b.name, Classpath::default());
    }
    let v = ws.variant("a@jvm").unwrap();
    lock.variants.insert(
        v.id.clone(),
        VariantLock { inputs_hash: inputs_hash(&ws, &graph, v, &repos, &ctx), ..Default::default() },
    );
    lock.write(dir.path()).unwrap();

    let opts = InstallOptions {
        frozen: true,
        boot_specs: vec![BootSpec {
            name: "worker@abc123".into(),
            roots: vec!["com.example:worker:1.0".into()],
            transitive: true,
            frozen_label: Some("the compile worker's dependencies (they change with scpk versions)".into()),
        }],
        ..Default::default()
    };
    let err = install(&ws, &graph, &test_host(), opts).unwrap_err();
    assert!(err.to_string().contains("the compile worker's dependencies (they change with scpk versions)"), "{err}");
}
