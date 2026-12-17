use super::*;

fn write_manifest(dir: &Path, name: &str, text: &str) {
    std::fs::write(dir.join(format!("{name}.toml")), text).unwrap();
}

#[test]
fn load_dir_reads_and_skips_bad_files() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(
        dir.path(),
        "good",
        "name = \"good\"\ncommand = \"true\"\n[[ops]]\nname = \"status\"\n",
    );
    write_manifest(dir.path(), "bad", "name = \nbroken toml [[[\n");
    let (manifests, warnings) = load_dir(dir.path());
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].name, "good");
    assert_eq!(warnings.len(), 1);
}

#[test]
fn load_dir_missing_is_empty() {
    let (m, w) = load_dir(Path::new("/nonexistent/definitely-not-a-dir"));
    assert!(m.is_empty());
    assert!(w.is_empty());
}

#[test]
fn find_missing_name_errors() {
    let dir = tempfile::tempdir().unwrap();
    assert!(find(dir.path(), "nope").is_err());
}
