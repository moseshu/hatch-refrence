//! Shared independence checks for private evaluation packs.

use crate::markers;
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
pub fn source_problems(pack: &Path, repo_worlds: &Path, persona_email: &str) -> Vec<String> {
    let Some(root) = repository_root(repo_worlds) else {
        return vec!["无法定位开发集，不能检查独立性".into()];
    };
    let Ok(pack) = pack.canonicalize() else {
        return vec!["无法读取留出集目录".into()];
    };
    if pack.starts_with(root) {
        return vec!["留出集必须放到仓库之外".into()];
    }

    fn read_tree(path: &Path) -> std::io::Result<bool> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() || (!kind.is_file() && !kind.is_dir()) {
                return Ok(false);
            }
            if kind.is_dir() {
                if !read_tree(&entry.path())? {
                    return Ok(false);
                }
            } else {
                std::fs::File::open(entry.path())?;
            }
        }
        Ok(true)
    }

    if !matches!(read_tree(&pack), Ok(true)) {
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
        .filter(|id| !id.eq_ignore_ascii_case(persona_email))
        .count();
    if shared == 0 {
        Vec::new()
    } else {
        vec![format!(
            "和仓库里的评估世界共用了 {shared} 个标识（邮箱或编号）"
        )]
    }
}

pub fn normalize_request(text: &str) -> String {
    text.split_whitespace().collect()
}
