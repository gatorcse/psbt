use scpm_api::{ErrorKind, ide, workspace};
use std::{fs, path::Path};

#[test]
fn init_and_bsp_setup_work_from_an_embedding_process() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let target = Path::new("example");
    let options = workspace::InitOptions { workspace: true, ..Default::default() };
    let report = workspace::init(&root, target, &options).unwrap();
    assert_eq!(report.kind, "workspace");
    assert!(report.root.join(workspace::WORKSPACE_FILE).is_file());
    let failure = workspace::init(&root, target, &options).unwrap_err();
    assert_eq!(failure.error.kind, ErrorKind::Usage);
    // The executable registered by an IDE is independent of the host binary.
    let exe = root.join("custom scpm");
    let setup = ide::setup_bsp(&report.root, &exe, false).unwrap();
    assert!(setup.setup.written);
    assert_eq!(setup.setup.argv[0], exe.to_string_lossy());
    assert!(!ide::setup_bsp(&report.root, &exe, false).unwrap().setup.written);
    assert!(!report.root.join("scpm-lock.yaml").exists());
}

#[test]
fn unmanaged_connection_files_are_protected_and_ide_errors_keep_their_kind() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("scpm.yaml"), "name: hello\nscala: none\n").unwrap();
    fs::create_dir(root.join(".bsp")).unwrap();
    let connection = root.join(".bsp/scpm.json");
    fs::write(&connection, "{}").unwrap();
    let exe = root.join("scpm");
    assert!(ide::setup_bsp(root, &exe, false).is_err());
    assert_eq!(fs::read_to_string(&connection).unwrap(), "{}");
    assert!(ide::setup_bsp(root, &exe, true).unwrap().setup.written);

    fs::write(root.join("scpm.yaml"), "name: [").unwrap();
    let failure = ide::idea(root, ide::IdeaRequest::default(), |_| panic!("unexpected install")).unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Config);
    assert!(failure.diagnostics.is_some());
}
