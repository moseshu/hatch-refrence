use super::*;

/// What the configuration forbids `hatch connectors call` does not start
/// either, whether or not the user adds `--approve`.
#[test]
fn a_forbidden_operation_is_not_called_directly() {
    for read_only in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let called = home.path().join("called");
        let dir = home.path().join("connectors");
        std::fs::create_dir_all(&dir).unwrap();
        let script = format!("cat >/dev/null; touch '{}'; echo '{{\"ok\":true,\"data\":{{}}}}'", called.display());
        // A JSON string is a TOML string too.
        let script = serde_json::to_string(&script).unwrap();
        let manifest = format!(
            "name = \"demo\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", {script}]\n[[ops]]\nname = \"submit\"\nread_only = {read_only}\n"
        );
        std::fs::write(dir.join("demo.toml"), manifest).unwrap();
        let config = home.path().join("config.toml");
        let call = |approve| {
            let (name, op, args) = ("demo".into(), "submit".into(), "{}".into());
            run(Some(home.path()), ConnectorsCmd::Call { name, op, args, approve })
        };

        std::fs::write(&config, "[tools]\nforbidden = [\"connector_demo_submit\"]\n").unwrap();
        for approve in [false, true] {
            let refused = call(approve).unwrap_err().to_string();
            assert!(refused.contains("forbidden"), "{refused}");
            assert!(!called.exists(), "read_only={read_only} approve={approve}: it was started");
        }

        std::fs::write(&config, "[tools]\nforbidden = [\"connector_demo_other\"]\n").unwrap();
        call(true).unwrap();
        assert!(called.exists());
    }
}
