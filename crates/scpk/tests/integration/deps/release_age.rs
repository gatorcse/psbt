use super::*;
use serde_json::json;

const OLD: &str = "Wed, 01 Jul 2020 10:00:00 GMT";
const NEWER: &str = "Thu, 02 Jul 2020 10:00:00 GMT";
const FUTURE: &str = "Sat, 01 Jan 2050 00:00:00 GMT";

fn project(
    repo: Repo,
    manifest: &str,
    date: fn(&str) -> Option<&'static str>,
) -> (Server, tempfile::TempDir, tempfile::TempDir) {
    let server = Server::start(move |request, _| {
        let Some(bytes) = repo.files.get(&request.path) else { return Reply::Status(404, vec![]) };
        if request.method == "HEAD" && request.path.ends_with(".pom") {
            let headers = date(&request.path).map(|d| ("Last-Modified".to_owned(), d.to_owned()));
            Reply::Status(200, headers.into_iter().collect())
        } else {
            Reply::Ok(bytes.clone())
        }
    });
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpk.yaml"),
        format!("name: app\nrepositories:\n  - id: local\n    url: {}\n{manifest}", server.url("/maven")),
    )
    .unwrap();
    (server, ws, cache)
}

fn heads(server: &Server) -> Vec<String> {
    server
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "HEAD" && r.path.ends_with(".pom"))
        .map(|r| r.path.clone())
        .collect()
}

#[test]
fn shared_pin_checks_both_scala_versions_and_stops_at_first_eligible_release() {
    let mut repo = Repo::default();
    for suffix in ["2.13", "3"] {
        for v in ["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0-RC1", "2.0.0"] {
            repo.module(&format!("org.fix:lib_{suffix}:{v}"), &[], None);
        }
    }
    repo.module("org.fix:lib_3:1.6.0", &[], None);
    let (server, ws, cache) = project(
        repo,
        "scala: [2.13.16, 3.3.4]\ndependencies:\n  org.fix::lib: 1.0.0\npolicy:\n  minimumReleaseAge: 7d\n",
        |path| {
            if path.contains("/lib_3/1.4.0/") {
                Some(FUTURE)
            } else if path.contains("/lib_3/1.3.0/") {
                None
            } else if path.contains("/lib_3/") {
                Some(NEWER)
            } else {
                Some(OLD)
            }
        },
    );
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    let inventory = cli(&["deps"]);
    let id = inventory["dependencies"][0]["id"].as_str().unwrap();
    let report = cli(&["candidates", id, "--limit", "1"]);
    assert_eq!(report["candidates"], json!([{"version":"1.2.0","releasedAt":"2020-07-02T10:00:00Z"}]), "{report}");
    assert_eq!(report["warnings"].as_array().unwrap().len(), 2);
    let update = cli(&["update", "--dry-run"]);
    assert_eq!(update["changes"][0]["to"], "1.2.0", "{update}");
    let paths = heads(&server);
    assert!(paths.iter().all(|p| ["/1.4.0/", "/1.3.0/", "/1.2.0/"].iter().any(|v| p.contains(v))), "{paths:?}");
    let outdated = cli(&["outdated"]);
    assert_eq!(outdated["outdated"][0]["compatible"], "1.2.0");
    assert_eq!(outdated["outdated"][0]["latest"], "2.0.0");
    assert_eq!(cli(&["update", "--dry-run", "--latest"])["changes"][0]["to"], "2.0.0");
    // A bot ignores the newest remaining release after scpk enforces its age policy.
    let choices = cli(&["candidates", id, "--limit", "2"]);
    let target = choices["candidates"].as_array().unwrap().iter().find(|c| c["version"] != "1.2.0").unwrap()["version"]
        .as_str()
        .unwrap();
    assert_eq!(target, "1.1.0");
    let batch = ws.path().join("pins.json");
    fs::write(&batch, json!([{"id":id,"from":"1.0.0","to":target}]).to_string()).unwrap();
    assert_eq!(cli(&["update", "--batch", batch.to_str().unwrap(), "--no-install"])["changes"][0]["to"], target);
}

#[test]
fn no_probes_by_default_and_explicit_date_queries_keep_unknowns() {
    let mut repo = Repo::default();
    for v in ["1.0", "1.1", "1.2"] {
        repo.module(&format!("org.fix:lib:{v}"), &[], None);
    }
    let (server, ws, cache) =
        project(repo, "scala: none\ndependencies:\n  org.fix:lib: '1.0'\n", |p| p.contains("/1.1/").then_some(OLD));
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    let inventory = cli(&["deps"]);
    let id = inventory["dependencies"][0]["id"].as_str().unwrap();
    cli(&["outdated"]);
    cli(&["candidates", id]);
    cli(&["install"]);
    assert!(heads(&server).is_empty());
    let report = cli(&["candidates", id, "--release-dates"]);
    assert_eq!(
        report["candidates"],
        json!([{"version":"1.2","releasedAt":null},{"version":"1.1","releasedAt":"2020-07-01T10:00:00Z"}])
    );
}

#[test]
fn reject_transitive_relock_before_writes_and_restore_current_lock_without_probes() {
    let mut repo = Repo::default();
    repo.module("org.fix:app:1.0.0", &[], None).module("org.fix:app:1.1.0", &["org.fix:child:1.0.0"], None).module(
        "org.fix:child:1.0.0",
        &[],
        None,
    );
    let (server, ws, cache) =
        project(repo, "scala: none\ndependencies:\n  org.fix:app: 1.0.0\npolicy:\n  minimumReleaseAge: 1d\n", |p| {
            (!p.contains("/child/")).then_some(OLD)
        });
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    cli(&["install", "--lock-graphs"]);
    let file = ws.path().join("scpk.yaml");
    let lock = ws.path().join("scpk-lock.yaml");
    let initial = fs::read_to_string(&file).unwrap();
    let bytes = fs::read(&lock).unwrap();
    let result = scpk_cmd(ws.path(), cache.path()).args(["--json", "update", "org.fix:app:1.1.0"]).assert().failure();
    let msg = String::from_utf8_lossy(&result.get_output().stdout);
    assert!(msg.contains("org.fix:app:1.1.0 -> org.fix:child:1.0.0") && msg.contains("minimumReleaseAge"), "{msg}");
    assert_eq!(fs::read_to_string(&file).unwrap(), initial);
    assert_eq!(fs::read(&lock).unwrap(), bytes);
    fs::write(
        &file,
        format!("{initial}  minimumReleaseAgeExclude:\n    - coord: org.fix:child@1.0.0\n      expires: 2099-12-31\n"),
    )
    .unwrap();
    cli(&["update", "org.fix:app:1.1.0"]);
    let before = heads(&server);
    cli(&["install", "--frozen"]);
    cli(&["deps", "--locked"]);
    assert_eq!(heads(&server), before);
    fs::write(&file, fs::read_to_string(&file).unwrap().replace("2099-", "2000-")).unwrap();
    scpk_cmd(ws.path(), cache.path()).arg("install").assert().failure();
}

#[test]
fn invalid_policy_is_a_configuration_error() {
    for policy in [
        "minimumReleaseAge: 0d",
        "minimumReleaseAgeExclude: [{coord: 'foo:*@1'}]",
        "minimumReleaseAgeExclude: [{coord: 'foo:a@1', expires: 2026-02-29}]",
        "minimumReleaseAgeExclude: ['foo:a@latest']",
    ] {
        let (_server, ws, cache) = project(Repo::default(), &format!("scala: none\npolicy:\n  {policy}\n"), |_| None);
        let output = scpk_cmd(ws.path(), cache.path()).args(["--json", "deps"]).assert().code(2);
        let msg = String::from_utf8_lossy(&output.get_output().stdout);
        assert!(msg.contains("policy.minimumReleaseAge") && msg.contains("scpk.yaml"), "{msg}");
    }
}

fn managed_repo() -> Repo {
    let mut repo = Repo::default();
    repo.module("org.fix:managed:1.0.0", &[], None);
    repo.files.insert(
        "/maven/org/fix/platform/1/platform-1.pom".into(),
        br#"<project>
      <modelVersion>4.0.0</modelVersion><groupId>org.fix</groupId><artifactId>platform</artifactId>
      <version>1</version><packaging>pom</packaging>
      <dependencyManagement><dependencies><dependency>
      <groupId>org.fix</groupId><artifactId>managed</artifactId><version>1.0.0</version>
      </dependency></dependencies></dependencyManagement></project>"#
            .to_vec(),
    );
    repo
}

const MANAGED: &str =
    "scala: none\nboms: {org.fix:platform: 1}\ndependencies: {org.fix:managed: bom}\npolicy: {minimumReleaseAge: 1d}\n";

#[test]
fn imported_bom_checked_even_without_a_classpath_file() {
    let (_server, ws, cache) =
        project(managed_repo(), MANAGED, |p| Some(if p.contains("/platform/") { FUTURE } else { OLD }));
    let output = scpk_cmd(ws.path(), cache.path()).arg("install").assert().failure();
    let msg = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(msg.contains("org.fix:platform:1") && msg.contains("too recent"), "{msg}");
    assert!(!ws.path().join("scpk-lock.yaml").exists());
}

#[test]
fn repository_failures_abort_selection_instead_of_becoming_unknown_dates() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], None).module("org.fix:lib:1.1.0", &[], None);
    let server = Server::start(move |r, _| match repo.files.get(&r.path) {
        Some(_) if r.method == "HEAD" => Reply::Status(403, vec![]),
        Some(body) => Reply::Ok(body.clone()),
        None => Reply::Status(404, vec![]),
    });
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("scpk.yaml"),format!("name: app\nrepositories: [{{id: private, url: '{}'}}]\nscala: none\ndependencies: {{org.fix:lib: 1.0.0}}\npolicy: {{minimumReleaseAge: 1d}}\n",server.url("/maven"))).unwrap();
    let output = scpk_cmd(ws.path(), cache.path()).args(["--json", "outdated"]).assert().failure();
    let msg = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(
        msg.contains("could not check POM Last-Modified for org.fix:lib:1.1.0")
            && msg.contains("HTTP 403")
            && !msg.contains("127.0.0.1"),
        "{msg}"
    );
}

#[test]
fn bare_add_uses_stable_eligible_release_and_explicit_pattern_skips_private_checks() {
    let mut repo = Repo::default();
    for version in ["1.0.0", "1.1.0", "1.2.0-RC1"] {
        repo.module(&format!("org.fix:lib:{version}"), &[], None);
    }
    let (server, ws, cache) =
        project(repo, "scala: none\npolicy:\n  minimumReleaseAge: 1d\n", |p| p.contains("/1.0.0/").then_some(OLD));
    run(ws.path(), cache.path(), &["add", "org.fix:lib"]);
    let file = ws.path().join("scpk.yaml");
    let contents = fs::read_to_string(&file).unwrap();
    assert!(contents.contains("1.0.0"), "{contents}");
    fs::write(
        &file,
        contents.replace("minimumReleaseAge: 1d", "minimumReleaseAge: 1d\n  minimumReleaseAgeExclude: ['org.fix:*']"),
    )
    .unwrap();
    let before = heads(&server);
    let result = run(ws.path(), cache.path(), &["update"]);
    assert_eq!(result["changes"][0]["to"], "1.1.0");
    assert_eq!(heads(&server), before);
}

#[test]
fn missing_candidate_pom_cannot_borrow_another_repositorys_timestamp() {
    let mut first = Repo::default();
    first.module("org.fix:lib:1.0.0", &[], None).module("org.fix:lib:1.1.0", &[], None);
    first.files.remove("/maven/org/fix/lib/1.1.0/lib-1.1.0.pom");
    let first = Server::maven(first.files, None);
    let mut second = Repo::default();
    second.module("org.fix:lib:1.1.0", &[], None);
    let second = Server::start(move |r, _| match second.files.get(&r.path) {
        Some(_) if r.method == "HEAD" => Reply::Status(200, vec![("Last-Modified".into(), OLD.into())]),
        Some(body) => Reply::Ok(body.clone()),
        None => Reply::Status(404, vec![]),
    });
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("scpk.yaml"),format!("name: app\nrepositories:\n  - id: first\n    url: {}\n  - id: second\n    url: {}\nscala: none\ndependencies: {{org.fix:lib: 1.0.0}}\npolicy: {{minimumReleaseAge: 1d}}\n",first.url("/maven"),second.url("/maven"))).unwrap();
    let result = run(ws.path(), cache.path(), &["outdated"]);
    assert_eq!(result["outdated"], json!([]), "{result}");
    assert!(result["warnings"].to_string().contains("no usable POM"), "{result}");
    assert_eq!(heads(&first).len(), 1);
    assert!(heads(&second).is_empty());
}

#[test]
fn upstream_dates_follow_logical_source_at_a_shared_mirror() {
    let mut repo = Repo::default();
    for version in ["1.0.0", "1.1.0"] {
        repo.module(&format!("org.fix:lib:{version}"), &["org.fix:transitive:1"], None).module(
            &format!("com.acme.team:private:{version}"),
            &[],
            None,
        );
    }
    repo.module("org.fix:transitive:1", &[], None);
    let mirror = Server::start(move |r, _| match repo.files.get(&r.path) {
        Some(_) if r.method == "HEAD" => {
            let date = if r.path.contains("/com/acme/") { OLD } else { FUTURE };
            Reply::Status(200, vec![("Last-Modified".into(), date.into())])
        }
        Some(body) => Reply::Ok(body.clone()),
        None => Reply::Status(404, vec![]),
    });
    let upstream = Server::start(|_, _| Reply::Status(200, vec![("Last-Modified".into(), OLD.into())]));
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let user = ws.path().join(".user-config.yaml");
    let config = format!(
        "credentials:\n  - {{url: '{0}', user: alice, password: mirror-only}}\nmirrors:\n  - url: '{0}'\n    mirrorOf: [central]\n    allowInsecureCredentials: true\n",
        mirror.url("/maven"),
    );
    fs::write(ws.path().join("scpk.yaml"),format!(
        "name: app\nscala: none\nrepositories:\n  - {{id: central, url: '{}'}}\n  - {{id: internal, url: '{}', exclusiveGroups: [com.acme], allowInsecureCredentials: true}}\ndependencies:\n  org.fix:lib: 1.0.0\n  com.acme.team:private: 1.0.0\npolicy: {{minimumReleaseAge: 1d}}\n",
        upstream.url("/central"), mirror.url("/maven"),
    )).unwrap();
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    for option in ["", "    releaseDatesFrom: mirror\n"] {
        fs::write(&user, format!("{config}{option}")).unwrap();
        let report = cli(&["outdated"]);
        assert_eq!(report["outdated"].as_array().unwrap().len(), 1, "{report}");
        assert!(report["warnings"].to_string().contains("org.fix:lib:1.1.0"), "{report}");
    }
    assert!(upstream.requests.lock().unwrap().is_empty());
    fs::write(&user, format!("{config}    releaseDatesFrom: upstream\n")).unwrap();
    let explain = cli(&["config", "explain"]);
    assert_eq!(explain["repositories"][0]["mirror"]["releaseDatesFrom"], "upstream", "{explain}");
    let report = cli(&["outdated"]);
    assert_eq!(report["outdated"].as_array().unwrap().len(), 2, "{report}");
    cli(&["install"]);
    let probes = heads(&upstream);
    for path in ["lib/1.1.0/lib-1.1.0.pom", "lib/1.0.0/lib-1.0.0.pom", "transitive/1/transitive-1.pom"] {
        assert!(probes.iter().any(|p| p.ends_with(path)), "{probes:?}");
    }
    assert!(heads(&mirror).iter().any(|p| p.contains("/com/acme/team/private/1.0.0/")));
    assert!(mirror.requests.lock().unwrap().iter().any(|r| r.authorization.is_some()));
    assert!(upstream.requests.lock().unwrap().iter().all(|r| r.method == "HEAD"
        && r.path.starts_with("/central/org/fix/")
        && r.path.ends_with(".pom")
        && r.authorization.is_none()));
    fs::write(&user, config).unwrap();
    cli(&["install", "--frozen"]);
    assert_eq!(heads(&upstream), probes);
}

#[test]
fn missing_upstream_evidence_never_falls_back_to_the_mirror() {
    let mut repo = Repo::default();
    for version in ["1.0.0", "1.1.0"] {
        repo.module(&format!("org.fix:lib:{version}"), &[], None);
    }
    let (upstream, ws, cache) = project(
        Repo::default(),
        "scala: none\ndependencies: {org.fix:lib: 1.0.0}\npolicy: {minimumReleaseAge: 1d}\n",
        |_| None,
    );
    let mirror = Server::start(move |r, _| match repo.files.get(&r.path) {
        Some(_) if r.method == "HEAD" => Reply::Status(200, vec![("Last-Modified".into(), OLD.into())]),
        Some(body) => Reply::Ok(body.clone()),
        None => Reply::Status(404, vec![]),
    });
    fs::write(
        ws.path().join(".user-config.yaml"),
        format!("mirrors:\n  - {{url: '{}', mirrorOf: ['*'], releaseDatesFrom: upstream}}\n", mirror.url("/maven")),
    )
    .unwrap();
    let report = run(ws.path(), cache.path(), &["outdated"]);
    assert_eq!(report["outdated"], json!([]), "{report}");
    let err = scpk_cmd(ws.path(), cache.path()).arg("install").assert().failure();
    let message = String::from_utf8_lossy(&err.get_output().stderr);
    assert!(message.contains("no usable POM"), "{message}");
    assert!(heads(&mirror).is_empty());
    assert!(heads(&upstream).len() >= 2);
}

#[test]
fn upstream_dates_cover_imported_boms_and_propagate_access_failures() {
    let (mirror, ws, cache) = project(managed_repo(), MANAGED, |_| Some(OLD));
    let upstream = Server::start(|r, _| {
        if r.path.contains("/platform/") {
            Reply::Status(403, vec![])
        } else {
            Reply::Status(200, vec![("Last-Modified".into(), OLD.into())])
        }
    });
    let workspace = ws.path().join("scpk.yaml");
    let manifest = fs::read_to_string(&workspace).unwrap().replace(&mirror.url("/maven"), &upstream.url("/maven"));
    fs::write(workspace, manifest).unwrap();
    fs::write(
        ws.path().join(".user-config.yaml"),
        format!("mirrors:\n  - {{url: '{}', mirrorOf: [local], releaseDatesFrom: upstream}}\n", mirror.url("/maven")),
    )
    .unwrap();
    let err = scpk_cmd(ws.path(), cache.path()).arg("install").assert().failure();
    let message = String::from_utf8_lossy(&err.get_output().stderr);
    assert!(message.contains("org.fix:platform:1") && message.contains("HTTP 403"), "{message}");
    assert!(heads(&mirror).is_empty());
    assert!(!ws.path().join("scpk-lock.yaml").exists());
}

#[test]
fn upstream_dates_are_lazy_without_a_workspace_policy() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], None).module("org.fix:lib:1.1.0", &[], None);
    let mirror = Server::maven(repo.files, None);
    let mut releases = Repo::default();
    releases.module("org.fix:lib:1.1.0", &[], None);
    let (upstream, ws, cache) = project(releases, "scala: none\ndependencies: {org.fix:lib: 1.0.0}\n", |_| Some(OLD));
    fs::write(
        ws.path().join(".user-config.yaml"),
        format!("mirrors:\n  - {{url: '{}', mirrorOf: [local], releaseDatesFrom: upstream}}\n", mirror.url("/maven")),
    )
    .unwrap();
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    let inventory = cli(&["deps"]);
    let id = inventory["dependencies"][0]["id"].as_str().unwrap();
    cli(&["install"]);
    cli(&["outdated"]);
    cli(&["candidates", id]);
    assert!(upstream.requests.lock().unwrap().is_empty());
    let report = cli(&["candidates", id, "--release-dates"]);
    assert_eq!(report["candidates"], json!([{"version":"1.1.0","releasedAt":"2020-07-01T10:00:00Z"}]));
    assert_eq!(heads(&upstream), ["/maven/org/fix/lib/1.1.0/lib-1.1.0.pom"]);
}

#[test]
fn bom_date_stays_with_its_source_even_without_a_mirror() {
    let repo = managed_repo();
    let first = Server::start(move |r, _| match repo.files.get(&r.path) {
        Some(_) if r.method == "HEAD" && r.path.contains("/platform/") => Reply::Status(404, vec![]),
        Some(_) if r.method == "HEAD" => Reply::Status(200, vec![("Last-Modified".into(), OLD.into())]),
        Some(body) => Reply::Ok(body.clone()),
        None => Reply::Status(404, vec![]),
    });
    let second = Server::start(|_, _| Reply::Status(200, vec![("Last-Modified".into(), OLD.into())]));
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpk.yaml"),
        format!(
            "name: app\nrepositories:\n  - {{id: first, url: '{}'}}\n  - {{id: second, url: '{}'}}\n{MANAGED}",
            first.url("/maven"),
            second.url("/maven")
        ),
    )
    .unwrap();
    let err = scpk_cmd(ws.path(), cache.path()).arg("install").assert().failure();
    let message = String::from_utf8_lossy(&err.get_output().stderr);
    assert!(message.contains("org.fix:platform:1") && message.contains("no usable POM"), "{message}");
    assert!(heads(&second).is_empty());
}

#[test]
fn upstream_date_diagnostics_distinguish_the_original_repository_from_the_mirror() {
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], None).module("org.fix:lib:1.1.0", &[], None);
    let mirror = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpk.yaml"),
        "name: app\nscala: none\nrepositories: [central]\ndependencies: {org.fix:lib: 1.0.0}\n",
    )
    .unwrap();
    fs::write(
        ws.path().join(".user-config.yaml"),
        format!("mirrors:\n  - {{url: '{}', mirrorOf: [central], releaseDatesFrom: upstream}}\ncredentials:\n  - {{url: 'https://repo1.maven.org/maven2', token: env:TEST_CENTRAL_TOKEN}}\n", mirror.url("/maven")),
    ).unwrap();
    let cli = |args: &[&str]| {
        let mut cmd = scpk_cmd(ws.path(), cache.path());
        cmd.env("TEST_CENTRAL_TOKEN", "redact-this-value")
            .env("HTTPS_PROXY", "socks5://127.0.0.1:1080")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .args(args);
        cmd
    };
    let out = cli(&["config", "explain"]).assert().success();
    let text = String::from_utf8_lossy(&out.get_output().stdout);
    assert!(text.contains("upstream release date credentials: user config") && text.contains("HTTPS_PROXY"), "{text}");
    assert!(!text.contains("redact-this-value"));
    cli(&["outdated"]).assert().success();
    let inventory = run(ws.path(), cache.path(), &["deps"]);
    let id = inventory["dependencies"][0]["id"].as_str().unwrap();
    let out = cli(&["candidates", id, "--release-dates"]).assert().failure();
    let err = String::from_utf8_lossy(&out.get_output().stderr);
    assert!(err.contains("HTTPS_PROXY") && !err.contains("redact-this-value"), "{err}");
}
