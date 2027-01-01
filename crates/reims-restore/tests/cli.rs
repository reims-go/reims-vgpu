//! The `reims-restore` program's command line.

use std::process::Command;

/// Without `--ecid` the program picks one; it mustn't read another option's value as the ECID.
#[test]
fn restore_without_an_ecid_gets_as_far_as_the_ipsw() {
    let dir = std::env::temp_dir().join(format!("reims-restore-cli-{}", std::process::id()));
    let out = Command::new(env!("CARGO_BIN_EXE_reims-restore"))
        .args(["restore", "--ipsw"])
        .arg(dir.join("missing.ipsw"))
        .arg("--dir")
        .arg(&dir)
        .args(["--disk-gib", "64", "--json"])
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("missing.ipsw"), "{err}");
}
