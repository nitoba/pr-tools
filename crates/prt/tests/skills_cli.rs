//! Contrato de exportação da skill para agentes.

use std::process::Command;

#[test]
fn skills_should_export_the_embedded_markdown_outside_a_repository() {
    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_prt"))
        .arg("skills")
        .current_dir(directory.path())
        .env("PATH", "")
        .env("XDG_CONFIG_HOME", directory.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(output.stdout, include_bytes!("../skills/prt/SKILL.md"));
    assert!(directory.path().read_dir().unwrap().next().is_none());
}
