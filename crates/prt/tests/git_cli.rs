//! Testes end-to-end do contexto Git usado pelo comando `prt desc`.

use std::path::Path;
use std::process::{Command, Stdio};

fn git(directory: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(directory)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {} falhou", args.join(" "));
}

#[test]
fn nonexistent_source_branch_should_fail_instead_of_using_empty_context() {
    let repository = tempfile::tempdir().unwrap();
    git(repository.path(), &["init"]);
    git(
        repository.path(),
        &["config", "user.email", "audit@example.com"],
    );
    git(repository.path(), &["config", "user.name", "Audit"]);
    std::fs::write(repository.path().join("tracked.txt"), "baseline\n").unwrap();
    git(repository.path(), &["add", "tracked.txt"]);
    git(repository.path(), &["commit", "-m", "baseline"]);
    git(repository.path(), &["branch", "-M", "main"]);

    let output = Command::new(env!("CARGO_BIN_EXE_prt"))
        .args([
            "desc",
            "--source",
            "__audit_nonexistent_branch__",
            "--dry-run",
            "--no-copy",
        ])
        .current_dir(repository.path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr:\n{stderr}");
    assert!(stderr.contains("git"), "stderr:\n{stderr}");
}

#[test]
fn desc_uses_custom_target_as_base_and_allows_an_explicit_override() {
    let repository = tempfile::tempdir().unwrap();
    let path = repository.path();
    git(path, &["init", "-b", "feature/change"]);
    git(path, &["config", "user.email", "audit@example.com"]);
    git(path, &["config", "user.name", "Audit"]);
    git(path, &["commit", "--allow-empty", "-m", "baseline"]);
    git(path, &["branch", "release/earlier"]);
    std::fs::write(path.join("target.txt"), "already in release\n").unwrap();
    git(path, &["add", "target.txt"]);
    git(path, &["commit", "-m", "release baseline"]);
    git(
        path,
        &["update-ref", "refs/remotes/origin/release/qa", "HEAD"],
    );
    git(path, &["tag", "origin/release/qa", "release/earlier"]);
    std::fs::write(path.join("feature.txt"), "new feature change\n").unwrap();
    git(path, &["add", "feature.txt"]);
    git(path, &["commit", "-m", "feature commit"]);

    let dry_run = |extra: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_prt"))
            .args(["desc", "--target", "release/qa", "--dry-run", "--no-copy"])
            .args(extra)
            .current_dir(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };

    let target_base = dry_run(&[]);
    assert!(target_base.contains("Base do diff: origin/release/qa"));
    assert!(target_base.contains("Destinos do PR: release/qa"));
    assert!(target_base.contains("feature commit"));
    assert!(target_base.contains("+new feature change"));
    assert!(!target_base.contains("release baseline"));
    assert!(!target_base.contains("+already in release"));

    git(path, &["branch", "sprint/12", "release/earlier"]);
    assert_eq!(dry_run(&[]), target_base);

    let explicit_base = dry_run(&["--base", "sprint"]);
    assert!(explicit_base.contains("Base do diff: sprint/12"));
    assert!(explicit_base.contains("Destinos do PR: release/qa"));
    assert!(explicit_base.contains("release baseline"));
    assert!(explicit_base.contains("+already in release"));

    let missing_target = Command::new(env!("CARGO_BIN_EXE_prt"))
        .args([
            "desc",
            "--target",
            "release/qa",
            "--target",
            "missing",
            "--dry-run",
        ])
        .current_dir(path)
        .output()
        .unwrap();
    assert!(!missing_target.status.success());
    let error = String::from_utf8_lossy(&missing_target.stderr);
    assert!(error.contains("branch de destino missing"), "{error}");
    assert!(error.contains("git fetch origin"), "{error}");
}
