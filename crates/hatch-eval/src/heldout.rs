//! Shared independence checks for private evaluation packs.

use crate::markers;
use crate::scorecard::{applies, check_matches, Metadata};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub fn repository_root(repo_worlds: &Path) -> Option<PathBuf> {
    let worlds = repo_worlds.canonicalize().ok()?;
    if !worlds.is_dir() {
        return None;
    }
    Some(worlds.parent()?.parent()?.to_owned())
}

/// Messages contain only fixed descriptions and counts. In particular, a
/// rejected pack must not reveal its directory or reused identifiers.
pub fn source_problems(
    pack: &Path,
    repo_worlds: &Path,
    persona_email: Option<&str>,
) -> Vec<String> {
    let Some(root) = repository_root(repo_worlds) else {
        return vec!["无法定位开发集，不能检查独立性".into()];
    };
    let Ok(pack) = pack.canonicalize() else {
        return vec!["无法读取留出集目录".into()];
    };
    if pack.starts_with(root) {
        return vec!["留出集必须放到仓库之外".into()];
    }

    if !readable_tree(&pack) {
        return vec!["留出集包含无法读取的目录、符号链接或特殊文件".into()];
    }

    let identifiers = |dir| -> BTreeSet<_> {
        markers::markers_under(dir)
            .into_iter()
            .map(|marker| marker.to_ascii_lowercase())
            .collect()
    };
    let bundled = identifiers(repo_worlds);
    let shared = identifiers(&pack)
        .intersection(&bundled)
        .filter(|id| !persona_email.is_some_and(|email| id.eq_ignore_ascii_case(email)))
        .count();
    if shared == 0 {
        Vec::new()
    } else {
        vec![format!(
            "和仓库里的评估世界共用了 {shared} 个标识（邮箱或编号）"
        )]
    }
}

pub fn readable_tree(path: &Path) -> bool {
    fn read(path: &Path) -> std::io::Result<bool> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if !read(&entry.path())? {
                    return Ok(false);
                }
            } else if kind.is_file() {
                std::fs::File::open(entry.path())?;
            } else {
                return Ok(false);
            }
        }
        Ok(true)
    }
    matches!(read(path), Ok(true))
}

pub fn normalize_request(text: &str) -> String {
    text.split_whitespace().collect()
}

pub fn shares_domain(metadata: &Metadata, public_worlds: &[PathBuf]) -> bool {
    public_worlds.iter().any(|path| {
        Metadata::load(path).ok().flatten().is_some_and(|public| {
            public
                .domain
                .trim()
                .eq_ignore_ascii_case(metadata.domain.trim())
        })
    })
}

/// Every live check must match exactly one rule with its evaluator-defined
/// abilities. Every live rule must also match at least one real check.
pub fn matches_targets<'a>(
    metadata: &Metadata,
    task: &str,
    checks: impl IntoIterator<Item = (String, &'a [u8])>,
) -> bool {
    let Some(rules) = metadata.tasks.get(task) else {
        return false;
    };
    let rules: Vec<_> = rules.iter().filter(|rule| applies(rule, "live")).collect();
    let checks: Vec<_> = checks.into_iter().collect();
    checks.iter().all(|(name, expected)| {
        let mut matches = rules.iter().filter(|rule| check_matches(&rule.check, name));
        matches.next().is_some_and(|rule| {
            rule.abilities.len() == expected.len()
                && expected.iter().all(|id| rule.abilities.contains(id))
        }) && matches.next().is_none()
    }) && rules.iter().all(|rule| {
        checks
            .iter()
            .any(|(name, _)| check_matches(&rule.check, name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pack_without_a_persona_has_no_email_exemption() {
        let checkout = tempfile::tempdir().unwrap();
        let worlds = checkout.path().join("eval/worlds");
        std::fs::create_dir_all(&worlds).unwrap();
        std::fs::write(worlds.join("public.txt"), "sam@example.invalid RC-3594").unwrap();
        let pack = tempfile::tempdir().unwrap();
        std::fs::write(
            pack.path().join("private.txt"),
            "SAM@example.invalid rc-3594",
        )
        .unwrap();

        let problems = source_problems(pack.path(), &worlds, None).join(" ");
        assert!(problems.contains("2 个标识"));
        assert!(!problems.contains("example.invalid"));
        let problems = source_problems(pack.path(), &worlds, Some("sam@example.invalid")).join(" ");
        assert!(problems.contains("1 个标识"));
    }
}
