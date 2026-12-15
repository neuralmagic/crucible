#[cfg(test)]
mod tests {
    use std::process::Command;

    #[test]
    fn edition_one_cli_migration_warns_in_preview_check_and_write_modes() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("crucible.toml");
        let workflow = dir.path().join("workflow.star");
        let source = r#"a = command("a", run = "true", emits = {"items": "list"})
b = command("b", run = "true")
c = command("c", run = "true", depends_on = [a, b], over = each(a.items, max = 2))
workflow(type = "playbook", tasks = [a, b, c])
"#;
        let config = "[agent]\nbackend = \"command\"\nagent_cmd = \"true\"\ngoal = \"test\"\n[workflow]\ntype = \"playbook\"\nfile = \"workflow.star\"\n";
        std::fs::write(&manifest, config).unwrap();
        std::fs::write(&workflow, source).unwrap();
        let compile = || {
            Command::new(env!("CARGO_BIN_EXE_crucible"))
                .args(["plan", "compile-workflow", "--file"])
                .arg(&workflow)
                .output()
                .unwrap()
        };
        let before = compile();
        assert!(before.status.success());
        for mode in [None, Some("--check"), Some("--write")] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_crucible"));
            command
                .args(["plan", "migrate", "--edition", "3", "--file"])
                .arg(&workflow)
                .env("MIGRATION_PRIVATE_VALUE", "must-not-be-disclosed");
            if let Some(mode) = mode {
                command.arg(mode);
            }
            let output = command.output().unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(output.status.success(), mode != Some("--check"), "{stderr}");
            assert!(stderr.contains("undeclared host environment"), "{stderr}");
            assert!(stderr.contains("[workflow].env"), "{stderr}");
            assert!(!stderr.contains("must-not-be-disclosed"));
            if mode != Some("--write") {
                assert_eq!(std::fs::read_to_string(&manifest).unwrap(), config);
                assert_eq!(std::fs::read_to_string(&workflow).unwrap(), source);
            }
        }
        assert!(
            std::fs::read_to_string(&manifest)
                .unwrap()
                .contains("edition = 3")
        );
        let after = compile();
        assert!(
            after.status.success(),
            "{}",
            String::from_utf8_lossy(&after.stderr)
        );
        assert_eq!(before.stdout, after.stdout);
        let checked = Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args(["plan", "migrate", "--edition", "3", "--check", "--file"])
            .arg(&workflow)
            .output()
            .unwrap();
        assert!(
            checked.status.success(),
            "{}",
            String::from_utf8_lossy(&checked.stderr)
        );
        assert!(!String::from_utf8_lossy(&checked.stderr).contains("edition migration warning"));
    }
}
