//! Portable path normalization and option-path hashing for cross-worktree compile fingerprints.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::CompileError;
use scpk_fs::fs_util;

/// Normalizes paths inside `root` to `${WS}`-prefixed `/` form for portable fingerprints.
pub(super) fn portable_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => "${WS}".to_string(),
        Ok(rel) => format!("${{WS}}/{}", rel.to_string_lossy().replace('\\', "/")),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

/// Normalizes workspace paths in scalac options (`-Xplugin:`, Scala 3 `-sourceroot` /
/// `-semanticdb-target`, and Scala 2 `-P:semanticdb:sourceroot:` / `targetroot:`) for portable
/// compile fingerprinting.
pub(super) fn portable_scalac_options(root: &Path, options: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(options.len());
    let mut normalize_next = false;
    for opt in options {
        if normalize_next {
            // The worker sees plain drive paths even when the canonical root is verbatim.
            let plain_root = fs_util::without_verbatim_prefix(root.to_owned());
            out.push(portable_path(&plain_root, &fs_util::without_verbatim_prefix(PathBuf::from(opt))));
            normalize_next = false;
            continue;
        }
        if opt == "-sourceroot" || opt == "-semanticdb-target" {
            out.push(opt.clone());
            normalize_next = true;
            continue;
        }
        if let Some(plugins) = opt.strip_prefix("-Xplugin:") {
            let normalized: Vec<String> = plugins
                .split(',')
                .map(|cp| {
                    if cp.is_empty() {
                        return String::new();
                    }
                    let entries: Vec<String> = std::env::split_paths(cp).map(|e| portable_path(root, &e)).collect();
                    entries.join(scpk_jvm::jdk::CLASSPATH_SEP)
                })
                .collect();
            out.push(format!("-Xplugin:{}", normalized.join(",")));
        } else if let Some(p) = opt.strip_prefix("-P:semanticdb:sourceroot:") {
            out.push(format!("-P:semanticdb:sourceroot:{}", portable_path(root, Path::new(p))));
        } else if let Some(p) = opt.strip_prefix("-P:semanticdb:targetroot:") {
            out.push(format!("-P:semanticdb:targetroot:{}", portable_path(root, Path::new(p))));
        } else {
            out.push(opt.clone());
        }
    }
    out
}

/// Normalizes workspace paths in javac options (`-cp`/`-classpath`/`--class-path`,
/// `-sourcepath`/`--source-path`, `-processorpath`/`--processor-path`, `-p`/`--module-path`,
/// `--processor-module-path`, `--upgrade-module-path`, `-endorseddirs`, `-extdirs`, `-d`, `-s`,
/// `-h`, `--system`, including `--flag=value` forms) for portable compile fingerprinting.
pub(super) fn portable_javac_options(root: &Path, options: &[String]) -> Vec<String> {
    enum NextKind {
        PathList,
        SinglePath,
    }
    let normalize_list = |cp: &str| -> String {
        if cp.is_empty() {
            return String::new();
        }
        let entries: Vec<String> = std::env::split_paths(cp).map(|e| portable_path(root, &e)).collect();
        entries.join(scpk_jvm::jdk::CLASSPATH_SEP)
    };
    let mut out = Vec::with_capacity(options.len());
    let mut next: Option<NextKind> = None;
    for opt in options {
        if let Some(kind) = next.take() {
            out.push(match kind {
                NextKind::PathList => normalize_list(opt),
                NextKind::SinglePath => portable_path(root, Path::new(opt)),
            });
            continue;
        }
        if matches!(
            opt.as_str(),
            "-cp"
                | "-classpath"
                | "--class-path"
                | "-sourcepath"
                | "--source-path"
                | "-processorpath"
                | "--processor-path"
                | "-p"
                | "--module-path"
                | "--processor-module-path"
                | "--upgrade-module-path"
                | "-endorseddirs"
                | "-extdirs"
        ) {
            out.push(opt.clone());
            next = Some(NextKind::PathList);
            continue;
        }
        if matches!(opt.as_str(), "-d" | "-s" | "-h" | "--system") {
            out.push(opt.clone());
            next = Some(NextKind::SinglePath);
            continue;
        }
        let mut handled_eq = false;
        for flag in [
            "--class-path=",
            "--source-path=",
            "--processor-path=",
            "--module-path=",
            "--processor-module-path=",
            "--upgrade-module-path=",
        ] {
            if let Some(val) = opt.strip_prefix(flag) {
                out.push(format!("{flag}{}", normalize_list(val)));
                handled_eq = true;
                break;
            }
        }
        if handled_eq {
            continue;
        }
        if let Some(val) = opt.strip_prefix("--system=") {
            out.push(format!("--system={}", portable_path(root, Path::new(val))));
            continue;
        }
        out.push(opt.clone());
    }
    out
}

/// Hashes workspace-local plugin (`-Xplugin:`) and javac classpath/processor/source-path entries
/// by file or directory contents so modifying a workspace-local plugin or annotation processor
/// invalidates seeded fingerprints even when its workspace-relative path stays identical.
pub(super) fn hash_workspace_option_paths(
    h: &mut Sha256,
    root: &Path,
    scalac_options: &[String],
    javac_options: &[String],
) -> Result<(), CompileError> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for opt in scalac_options {
        if let Some(plugins) = opt.strip_prefix("-Xplugin:") {
            for cp in plugins.split(',').filter(|s| !s.is_empty()) {
                entries.extend(std::env::split_paths(cp));
            }
        }
    }
    enum TakeNext {
        List,
        System,
    }
    let mut take_next: Option<TakeNext> = None;
    for opt in javac_options {
        match take_next.take() {
            Some(TakeNext::List) => {
                if !opt.is_empty() {
                    entries.extend(std::env::split_paths(opt));
                }
                continue;
            }
            Some(TakeNext::System) => {
                if !opt.is_empty() && opt != "none" {
                    entries.push(PathBuf::from(opt));
                }
                continue;
            }
            None => {}
        }
        if matches!(
            opt.as_str(),
            "-cp"
                | "-classpath"
                | "--class-path"
                | "-sourcepath"
                | "--source-path"
                | "-processorpath"
                | "--processor-path"
                | "-p"
                | "--module-path"
                | "--processor-module-path"
                | "--upgrade-module-path"
                | "-endorseddirs"
                | "-extdirs"
        ) {
            take_next = Some(TakeNext::List);
            continue;
        }
        if opt == "--system" {
            take_next = Some(TakeNext::System);
            continue;
        }
        if let Some(val) = opt.strip_prefix("--system=") {
            if !val.is_empty() && val != "none" {
                entries.push(PathBuf::from(val));
            }
            continue;
        }
        for flag in [
            "--class-path=",
            "--source-path=",
            "--processor-path=",
            "--module-path=",
            "--processor-module-path=",
            "--upgrade-module-path=",
        ] {
            if let Some(val) = opt.strip_prefix(flag)
                && !val.is_empty()
            {
                entries.extend(std::env::split_paths(val));
                break;
            }
        }
    }
    for entry in entries {
        let resolved = if entry.is_absolute() { entry } else { root.join(entry) };
        if resolved.file_name() == Some(std::ffi::OsStr::new("*"))
            && let Some(dir) = resolved.parent()
        {
            if !dir.starts_with(root) {
                continue;
            }
            let rel = portable_path(root, &resolved);
            match fs::read_dir(dir) {
                Ok(rd) => {
                    let mut jars = Vec::new();
                    for item in rd {
                        let item = item.map_err(|e| CompileError::Setup(format!("{}: {e}", dir.display())))?;
                        let path = item.path();
                        if path.is_file()
                            && path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("jar"))
                        {
                            jars.push(path);
                        }
                    }
                    jars.sort();
                    h.update(format!("optglob {rel} {}\n", jars.len()));
                    for jar in jars {
                        let len = fs::metadata(&jar)
                            .map_err(|e| CompileError::Setup(format!("{}: {e}", jar.display())))?
                            .len();
                        let digest = fs_util::sha256_file(&jar)
                            .map_err(|e| CompileError::Setup(format!("{}: {e}", jar.display())))?;
                        h.update(format!("optglobfile {} {len} {digest}\n", portable_path(root, &jar)));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    h.update(format!("optglobmissing {rel}\n"));
                }
                Err(e) => return Err(CompileError::Setup(format!("{}: {e}", dir.display()))),
            }
            continue;
        }
        if !resolved.starts_with(root) {
            continue;
        }
        let rel = portable_path(root, &resolved);
        match fs::metadata(&resolved) {
            Ok(meta) if meta.is_file() => {
                let digest = fs_util::sha256_file(&resolved)
                    .map_err(|e| CompileError::Setup(format!("{}: {e}", resolved.display())))?;
                h.update(format!("optfile {rel} {} {digest}\n", meta.len()));
            }
            Ok(meta) if meta.is_dir() => {
                let mut files = Vec::new();
                for walk in ignore::WalkBuilder::new(&resolved).standard_filters(false).hidden(false).build() {
                    let walk = walk.map_err(|e| CompileError::Setup(format!("{}: {e}", resolved.display())))?;
                    if walk.path().is_file() {
                        files.push(walk.into_path());
                    }
                }
                files.sort();
                h.update(format!("optdir {rel} {}\n", files.len()));
                for file in files {
                    let len =
                        fs::metadata(&file).map_err(|e| CompileError::Setup(format!("{}: {e}", file.display())))?.len();
                    let digest = fs_util::sha256_file(&file)
                        .map_err(|e| CompileError::Setup(format!("{}: {e}", file.display())))?;
                    h.update(format!("optdirfile {} {len} {digest}\n", portable_path(root, &file)));
                }
            }
            Ok(_) => {
                h.update(format!("optother {rel}\n"));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                h.update(format!("optmissing {rel}\n"));
            }
            Err(e) => return Err(CompileError::Setup(format!("{}: {e}", resolved.display()))),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_source_root_is_portable_against_a_canonical_workspace() {
        let root = std::env::current_dir().unwrap().canonicalize().unwrap();
        let opts = ["-sourceroot".into(), scpk_jvm::worker::java_path(&root)];
        assert_eq!(portable_scalac_options(&root, &opts), ["-sourceroot", "${WS}"]);
    }

    #[test]
    fn portable_paths_and_scalac_options_normalize_workspace_roots() {
        let root_a = Path::new("/tmp/wt-a");
        let root_b = Path::new("/tmp/wt-b");
        assert_eq!(portable_path(root_a, root_a), "${WS}");
        assert_eq!(portable_path(root_a, &root_a.join("src/Main.scala")), "${WS}/src/Main.scala");
        assert_eq!(portable_path(root_a, Path::new("/cache/lib.jar")), "/cache/lib.jar");

        let opts_a = vec![
            format!("-Xplugin:{}/tools/p.jar,/cache/ext.jar", root_a.display()),
            "-deprecation".to_string(),
            "-Xsemanticdb".to_string(),
            "-sourceroot".to_string(),
            root_a.display().to_string(),
            "-semanticdb-target".to_string(),
            format!("{}/.scpk/out/app@jvm-3/classes", root_a.display()),
            format!("-P:semanticdb:sourceroot:{}", root_a.display()),
            format!("-P:semanticdb:targetroot:{}/.scpk/out/app@jvm-2.13/classes", root_a.display()),
        ];
        let opts_b = vec![
            format!("-Xplugin:{}/tools/p.jar,/cache/ext.jar", root_b.display()),
            "-deprecation".to_string(),
            "-Xsemanticdb".to_string(),
            "-sourceroot".to_string(),
            root_b.display().to_string(),
            "-semanticdb-target".to_string(),
            format!("{}/.scpk/out/app@jvm-3/classes", root_b.display()),
            format!("-P:semanticdb:sourceroot:{}", root_b.display()),
            format!("-P:semanticdb:targetroot:{}/.scpk/out/app@jvm-2.13/classes", root_b.display()),
        ];

        assert_eq!(portable_scalac_options(root_a, &opts_a), portable_scalac_options(root_b, &opts_b));
        assert_eq!(
            portable_scalac_options(root_a, &opts_a),
            vec![
                "-Xplugin:${WS}/tools/p.jar,/cache/ext.jar",
                "-deprecation",
                "-Xsemanticdb",
                "-sourceroot",
                "${WS}",
                "-semanticdb-target",
                "${WS}/.scpk/out/app@jvm-3/classes",
                "-P:semanticdb:sourceroot:${WS}",
                "-P:semanticdb:targetroot:${WS}/.scpk/out/app@jvm-2.13/classes",
            ]
        );
    }

    #[test]
    fn portable_javac_options_and_workspace_plugin_hashes_detect_content_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("wt-a");
        let root_b = tmp.path().join("wt-b");
        fs::create_dir_all(root_a.join("tools")).unwrap();
        fs::create_dir_all(root_b.join("tools")).unwrap();

        let sep = scpk_jvm::jdk::CLASSPATH_SEP;
        let j_a = vec![
            "-processorpath".to_string(),
            format!("{}/tools/proc.jar{sep}/cache/ext.jar", root_a.display()),
            format!("--processor-path={}/tools/p2.jar", root_a.display()),
            "-s".to_string(),
            format!("{}/gen", root_a.display()),
            "-parameters".to_string(),
        ];
        let j_b = vec![
            "-processorpath".to_string(),
            format!("{}/tools/proc.jar{sep}/cache/ext.jar", root_b.display()),
            format!("--processor-path={}/tools/p2.jar", root_b.display()),
            "-s".to_string(),
            format!("{}/gen", root_b.display()),
            "-parameters".to_string(),
        ];
        assert_eq!(portable_javac_options(&root_a, &j_a), portable_javac_options(&root_b, &j_b));
        assert_eq!(
            portable_javac_options(&root_a, &j_a),
            vec![
                "-processorpath",
                "${WS}/tools/proc.jar:/cache/ext.jar".replace(':', sep).as_str(),
                "--processor-path=${WS}/tools/p2.jar",
                "-s",
                "${WS}/gen",
                "-parameters",
            ]
        );

        let plugin_a = root_a.join("tools/plugin.jar");
        let plugin_b = root_b.join("tools/plugin.jar");
        let proc_a = root_a.join("tools/proc.jar");
        let proc_b = root_b.join("tools/proc.jar");
        fs::write(&plugin_a, b"plugin-v1").unwrap();
        fs::write(&plugin_b, b"plugin-v1").unwrap();
        fs::write(&proc_a, b"proc-v1").unwrap();
        fs::write(&proc_b, b"proc-v1").unwrap();

        let hash_for = |root: &Path, plugin: &Path, proc_jar: &Path| -> String {
            let mut h = Sha256::new();
            let scalac = vec![format!("-Xplugin:{}", plugin.display())];
            let javac = vec!["-processorpath".to_string(), proc_jar.display().to_string()];
            hash_workspace_option_paths(&mut h, root, &scalac, &javac).unwrap();
            fs_util::hex(&h.finalize())
        };

        let h_a1 = hash_for(&root_a, &plugin_a, &proc_a);
        let h_b1 = hash_for(&root_b, &plugin_b, &proc_b);
        assert_eq!(h_a1, h_b1, "identical workspace-local plugin/processor jars must produce identical hashes");

        fs::write(&plugin_b, b"plugin-v2").unwrap();
        let h_b2 = hash_for(&root_b, &plugin_b, &proc_b);
        assert_ne!(h_a1, h_b2, "changing workspace-local plugin content must change the hash");

        fs::write(&plugin_b, b"plugin-v1").unwrap();
        fs::write(&proc_b, b"proc-v2").unwrap();
        let h_b3 = hash_for(&root_b, &plugin_b, &proc_b);
        assert_ne!(h_a1, h_b3, "changing workspace-local processor jar content must change the hash");
    }

    #[test]
    fn workspace_javac_wildcards_and_system_images_invalidate_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::create_dir_all(root.join("jdk/release_dir")).unwrap();
        fs::write(root.join("lib/a.jar"), b"jar-a-v1").unwrap();
        fs::write(root.join("lib/notes.txt"), b"ignored").unwrap();
        fs::write(root.join("jdk/release"), b"JAVA_VERSION=25\n").unwrap();

        let hash_opts = |javac: Vec<String>| -> String {
            let mut h = Sha256::new();
            hash_workspace_option_paths(&mut h, root, &[], &javac).unwrap();
            fs_util::hex(&h.finalize())
        };

        let cp_opts = || vec!["-cp".to_string(), format!("{}/lib/*", root.display())];
        let h1 = hash_opts(cp_opts());
        // Non-jar file changes in lib/ do not affect `lib/*`.
        fs::write(root.join("lib/notes.txt"), b"changed").unwrap();
        assert_eq!(hash_opts(cp_opts()), h1);
        // Modifying, adding, or removing a jar changes the hash.
        fs::write(root.join("lib/a.jar"), b"jar-a-v2").unwrap();
        let h2 = hash_opts(cp_opts());
        assert_ne!(h1, h2);
        fs::write(root.join("lib/b.JAR"), b"jar-b").unwrap();
        let h3 = hash_opts(cp_opts());
        assert_ne!(h2, h3);
        fs::remove_file(root.join("lib/b.JAR")).unwrap();
        assert_eq!(hash_opts(cp_opts()), h2);

        // `--system <dir>` and `--system=<dir>` hash the workspace-local JDK image contents.
        let sys_space = vec!["--system".to_string(), root.join("jdk").display().to_string()];
        let sys_eq = vec![format!("--system={}", root.join("jdk").display())];
        let s1 = hash_opts(sys_space.clone());
        assert_eq!(hash_opts(sys_eq.clone()), s1);
        fs::write(root.join("jdk/release"), b"JAVA_VERSION=25.0.1\n").unwrap();
        assert_ne!(hash_opts(sys_space), s1);
    }
}
