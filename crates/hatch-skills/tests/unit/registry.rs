use super::*;
use std::fs;
use tempfile::TempDir;

fn write_skill(dir: &Path, name: &str, description: &str, body: &str) {
    let skill_dir = dir.join(name);
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    )
    .unwrap();
}

fn fixture() -> (TempDir, TempDir) {
    let first = TempDir::new().unwrap();
    let second = TempDir::new().unwrap();
    // "beta" only in second dir; "alpha" in both (first wins).
    write_skill(first.path(), "alpha", "First alpha.", "Alpha body, first.");
    write_skill(
        second.path(),
        "alpha",
        "Second alpha.",
        "Alpha body, second.",
    );
    write_skill(second.path(), "beta", "Beta skill.", "Beta body.");
    // Malformed and unreadable entries must be skipped, not fail scan.
    let bad = second.path().join("broken");
    fs::create_dir_all(&bad).unwrap();
    fs::write(bad.join("SKILL.md"), "no frontmatter here\n").unwrap();
    fs::create_dir_all(second.path().join("empty-dir")).unwrap();
    (first, second)
}

#[test]
fn scan_lists_metadata_sorted() {
    let (first, second) = fixture();
    let reg = SkillRegistry::new(vec![
        first.path().to_path_buf(),
        second.path().to_path_buf(),
    ]);
    let metas = reg.scan().unwrap();
    assert_eq!(metas.len(), 2);
    assert_eq!(metas[0].name, "alpha");
    assert_eq!(metas[0].description, "First alpha.");
    assert_eq!(metas[1].name, "beta");
    assert_eq!(metas[1].description, "Beta skill.");
}

#[test]
fn scan_skips_broken_and_empty_dirs() {
    let (_first, second) = fixture();
    let reg = SkillRegistry::new(vec![second.path().to_path_buf()]);
    let metas = reg.scan().unwrap();
    // "broken" (malformed) and "empty-dir" (no SKILL.md) are skipped.
    assert_eq!(metas.len(), 2);
    assert!(metas.iter().any(|m| m.name == "alpha"));
    assert!(metas.iter().any(|m| m.name == "beta"));
}

#[test]
fn scan_skips_missing_dirs() {
    let reg = SkillRegistry::new(vec![PathBuf::from("/nonexistent/skills-xyz")]);
    assert!(reg.scan().unwrap().is_empty());
}

#[test]
fn first_dir_wins_dedupe() {
    let (first, second) = fixture();
    let reg = SkillRegistry::new(vec![
        first.path().to_path_buf(),
        second.path().to_path_buf(),
    ]);
    let skill = reg.load("alpha").unwrap();
    assert_eq!(skill.description, "First alpha.");
    assert!(skill.body.contains("first"));
}

#[test]
fn load_returns_body() {
    let (first, _second) = fixture();
    let reg = SkillRegistry::new(vec![first.path().to_path_buf()]);
    let skill = reg.load("alpha").unwrap();
    assert_eq!(skill.name, "alpha");
    assert!(skill.body.contains("Alpha body, first."));
    assert!(skill.path.ends_with("alpha/SKILL.md"));
}

#[test]
fn load_unknown_skill_errors() {
    let (first, _second) = fixture();
    let reg = SkillRegistry::new(vec![first.path().to_path_buf()]);
    let err = reg.load("nope").unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
    assert!(err.to_string().contains("unknown skill"));
}

#[test]
fn load_rejects_path_traversal_names() {
    let (first, _second) = fixture();
    let reg = SkillRegistry::new(vec![first.path().to_path_buf()]);
    assert!(reg.load("../alpha").is_err());
    assert!(reg.load("a/b").is_err());
}

#[test]
fn skill_dirs_order() {
    let home = Path::new("/home/moses");
    assert_eq!(
        skill_dirs(home),
        vec![
            PathBuf::from("/home/moses/skills"),
            PathBuf::from("./skills")
        ]
    );
}

#[test]
fn from_home_uses_skill_dirs() {
    let home = TempDir::new().unwrap();
    let skills = home.path().join("skills");
    write_skill(&skills, "home-skill", "From home.", "Home body.");
    let reg = SkillRegistry::from_home(home.path());
    assert_eq!(reg.load("home-skill").unwrap().name, "home-skill");
}
