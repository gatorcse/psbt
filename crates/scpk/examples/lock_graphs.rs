//! Measure graph storage for an existing locked workspace without modifying it.
use scpk_model::{
    graph::Graph,
    lockfile::{ClasspathEntry, ClasspathKind, Lockfile},
    workspace,
};
use scpk_resolve::lock_graph::{Captures, Layout, decode, decode_for_lock, encode, encode_for_lock};
use scpk_resolve::{
    install,
    resolver::{Resolution, ResolveRequest, ResolverContext},
};

use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().ok_or("expected [--print-indexed] <workspace>")?;
    let print_only = first == "--print-indexed";
    let dir = if print_only { args.next().ok_or("expected a workspace")? } else { first };
    if args.next().is_some() {
        return Err("expected one workspace".into());
    }
    measure(Path::new(&dir), print_only)?;
    Ok(())
}

fn measure(dir: &Path, print_only: bool) -> Result<(), Box<dyn std::error::Error>> {
    let lock = Lockfile::read(dir)?.ok_or("expected a lockfile")?;
    let ws = workspace::load(dir)?;
    let graph = Graph::build(&ws)?;
    if !install::variant_inputs_current(&ws, &graph, &lock)? {
        return Err("stale variant lock".into());
    }
    let (repos, m) = install::repositories(&ws)?;
    m.check_proxies(&repos)?;
    let cache = scpk_fs::cache::cache_dir();
    let resolver = ResolverContext::new(m, &repos, &cache);
    let mut jobs = Vec::new();
    for v in ws.variants() {
        let vl = &lock.variants[&v.id];
        for k in ClasspathKind::ALL {
            jobs.push((
                format!("{}:{}", v.id, k.name()),
                install::classpath_request(&ws, &graph, v, k, &lock.jdk),
                k.classpath(vl),
            ));
        }
        if !v.compiler_plugins.is_empty() {
            jobs.push((format!("{}:plugins", v.id), install::plugin_request(&ws, v, &lock.jdk), &vl.compiler_plugins));
        }
    }
    let (specs, mut boot) = install::boot_requests(&ws, &scpk_jvm::worker::boot_specs())?;
    for spec in specs {
        boot.insert(spec.name, ResolveRequest::helpers(&spec.roots, spec.transitive)?);
    }
    if !boot.keys().eq(lock.boot.keys()) {
        return Err("different boot entries".into());
    }
    for (name, mut req) in boot {
        req.jdk_version = Some(lock.jdk.clone());
        jobs.push((format!("boot:{name}"), req, &lock.boot[&name]));
    }
    let requests = jobs.iter().map(|(_, r, _)| r).collect::<Vec<_>>();
    let mut captures = Captures::new();
    for ((key, _, cp), result) in
        jobs.iter().zip(resolver.resolve_with_evidence(&requests, &lock.systems, &lock.jdk)?)
    {
        let capture = result?;
        for (system, fetch) in capture.evidence {
            let files: Vec<_> = match &capture.resolution {
                Resolution::Merged(list) => list
                    .iter()
                    .filter(|(_, s)| s.as_ref().is_none_or(|s| s.contains(&system)))
                    .map(|(a, _)| a.key.clone())
                    .collect(),
                Resolution::BySystem(map) => map[&system].iter().map(|a| a.key.clone()).collect(),
            };
            let expected: Vec<_> = cp
                .project(&system)
                .into_iter()
                .filter_map(|e| if let ClasspathEntry::Artifact(a) = e { Some(a) } else { None })
                .collect();
            assert_eq!(files, expected, "{key} {system}");
            captures.entry(key.clone()).or_default().insert(system, fetch);
        }
    }
    if print_only {
        let yaml = encode_for_lock(&captures, &lock)?;
        assert!(captures == decode_for_lock(&yaml, &lock)?, "indexed round trip failed");
        print!("{yaml}");
        return Ok(());
    }
    println!(
        "{} {} contexts, {} v1 bytes",
        dir.display(),
        captures.values().map(|m| m.len()).sum::<usize>(),
        std::fs::metadata(dir.join("scpk-lock.yaml"))?.len()
    );
    for layout in [Layout::Duplicate, Layout::Whole, Layout::Shared] {
        let start = std::time::Instant::now();
        let yaml = encode(&captures, layout)?;
        let write = start.elapsed();
        let start = std::time::Instant::now();
        let read = decode(&yaml)?;
        let parse = start.elapsed();
        assert!(captures == read, "round trip failed");
        assert_eq!(encode(&read, layout)?, yaml);
        println!("{layout:?} {} bytes write {write:?} parse {parse:?}", yaml.len());
    }
    let start = std::time::Instant::now();
    let yaml = encode_for_lock(&captures, &lock)?;
    let write = start.elapsed();
    let start = std::time::Instant::now();
    let read = decode_for_lock(&yaml, &lock)?;
    let parse = start.elapsed();
    assert!(captures == read, "indexed round trip failed");
    assert_eq!(encode_for_lock(&read, &lock)?, yaml);
    println!("Indexed {} bytes write {write:?} parse {parse:?}", yaml.len());
    Ok(())
}
