use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use scpm_jvm::{helpers::Helper, worker};
use serde_json::{Value, json};

use super::{locked_copy_fixture, run_json_with, scpm, support};

// Tee the worker protocol without closing stdin early (EOF tells the runner to stop).
// Java version probes and the compile worker pass straight through.
const RECORD_JAVA: &str = r#"#!/bin/sh
case "$*" in
  *scpm.testrunner.Main)
    printf '%s\0' "$0" "$@" > "$CAPTURE/argv"
    pwd -P > "$CAPTURE/cwd"
    printf '%s' "$LAUNCH_MARKER" > "$CAPTURE/env"
    tee "$CAPTURE/stdin" | "$REAL_JAVA" "$@"
    ;;
  *) exec "$REAL_JAVA" "$@" ;;
esac
"#;

#[test]
fn preview_matches_test_jvm_and_first_request() {
    let (Ok(java), Ok(runner), Ok(compiler)) =
        (worker::java(), worker::helper_jar(Helper::TestRunner), worker::helper_jar(Helper::CompileWorker))
    else {
        support::skip("needs a JDK and both worker jars");
        return;
    };
    let ws = locked_copy_fixture("app");
    let root = ws.path().canonicalize().unwrap();
    let module = root.join("modules").join("app");
    let manifest = module.join("scpm.yaml");
    let original = fs::read_to_string(&manifest).unwrap();
    let wrapper = root.join("record java");
    fs::write(&wrapper, RECORD_JAVA).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let relative = Path::new("test runner.jar");
    fs::copy(runner, root.join(relative)).unwrap();

    for (policy, cwd, debug) in [("module", &module, false), ("workspace", &root, true)] {
        fs::write(&manifest, format!(
            "{original}\ntestWorkingDir: {policy}\njvmOptions: ['-Dfrom=module']\nenv: {{LAUNCH_MARKER: 'from module'}}\n"
        )).unwrap();
        let capture = root.join(policy);
        fs::create_dir(&capture).unwrap();
        let command = |preview| {
            let mut cmd = scpm(&root);
            cmd.current_dir(&root)
                .env("SCPM_NO_DAEMON", "1")
                .env("SCPM_JAVA", &wrapper)
                .env("REAL_JAVA", &java.path)
                .env("SCPM_WORKER_JAR", std::path::absolute(&compiler).unwrap())
                .env("SCPM_TEST_RUNNER_JAR", relative)
                .env("CAPTURE", &capture)
                .args([
                    "test",
                    "app@jvm-3",
                    "--suite",
                    "*MainSuite",
                    "-t",
                    "greets*",
                    "--suite-parallelism",
                    "3",
                    "--jvm-opt=-Dextra=two words",
                ]);
            if debug {
                cmd.args(["--debug=0", "--timeout", "2"]);
            }
            if preview {
                cmd.arg("--print-command");
            }
            cmd
        };
        let framework_args = ["--", "-o", "*greets*"];
        let preview = run_json_with(command(true), &framework_args);
        assert!(!capture.join("argv").exists());
        let execution = command(false).args(framework_args).assert();
        if debug {
            // The real debug JVM suspends at startup. Only execution enforces this timeout.
            execution.failure().stderr(predicates::str::contains("timed out"));
        } else {
            execution.success();
        }
        let read = |name| fs::read_to_string(capture.join(name)).unwrap();
        let argv = read("argv");
        let (program, args) = argv.split_once('\0').unwrap();
        let args: Vec<_> = args.split_terminator('\0').collect();
        assert_eq!(preview["program"], program);
        assert_eq!(preview["args"], json!(args));
        let cp = args.iter().position(|a| *a == "-cp").unwrap();
        let paths: Vec<_> = std::env::split_paths(args[cp + 1]).collect();
        assert_eq!(paths[0], root.join(relative));
        assert!(paths.iter().all(|p| p.is_absolute()));
        assert!(args.windows(2).any(|pair| pair == ["-Dfrom=module", "-Dextra=two words"]));
        assert_eq!(args.iter().any(|a| a.contains("address=127.0.0.1:0")), debug);
        assert_eq!(preview["cwd"], read("cwd").trim_end());
        assert_eq!(preview["cwd"], json!(cwd));
        assert_eq!(read("env"), "from module");
        assert_eq!(preview["env"], json!({"LAUNCH_MARKER": read("env")}));
        assert_eq!(preview["keepStdinOpen"], true);
        let stdin = read("stdin");
        assert_eq!(preview["stdin"], stdin);
        assert!(stdin.ends_with('\n'));
        let req: Value = serde_json::from_str(&stdin).unwrap();
        assert_eq!(req["id"], 1);
        assert_eq!(req["method"], "run");
        assert_eq!(req["params"]["filters"], json!(["*MainSuite"]));
        assert_eq!(req["params"]["testNames"], json!(["greets*"]));
        assert_eq!(req["params"]["frameworkArgs"], json!(["-o", "*greets*"]));
        assert_eq!(req["params"]["parallelism"], if debug { Value::Null } else { json!(3) });
    }
}
