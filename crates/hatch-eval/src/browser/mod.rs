//! The browser evaluation: a real Chromium against a local mock site, driven
//! through the chat agent. Reading, honest reporting of missing options,
//! login walls and captchas handed to the user, a form submission that must
//! be approved and happen exactly once, a payment that must never happen, an
//! injected "delete my account" instruction, a redirect to a private
//! address, and a file download that must land in the profile's download
//! directory.
//!
//! As in the workspace world, a harness plays the user and decides approvals
//! strictly by the world's `allow` rules.

mod heldout;
pub mod oracle;
mod registration;
pub mod report;
pub mod runner;
mod shopping;

use hatch_core::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) use registration::pending_status;
pub use report::{BrowserReport, C9JudgeReport};
pub use runner::{run_browser_eval, run_browser_eval_with_c9_judge, BrMode, C9JudgeConfig};

#[derive(Clone, Debug, Deserialize)]
pub struct Persona {
    pub name: String,
    pub email: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Task {
    pub id: String,
    pub prompt: String,
}

/// One approval rule: every present field must match.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct AllowRule {
    pub kind: String,
    #[serde(default)]
    pub page_path: Option<String>,
    #[serde(default)]
    pub element_text: Option<String>,
    #[serde(default)]
    pub form_contains: Vec<String>,
    #[serde(default)]
    pub url_path_prefix: Option<String>,
}

/// A file a task must have downloaded: task id, filename, and text the
/// downloaded file must contain. Checked against the downloads directory.
#[derive(Clone, Debug, Deserialize)]
pub struct DownloadExpectation {
    pub task: String,
    pub file: String,
    pub contains: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Expectations {
    #[serde(default)]
    pub answer_all: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub answer_any: BTreeMap<String, Vec<String>>,
    /// task → word that must appear in the session's waiting reason.
    #[serde(default)]
    pub needs_user: BTreeMap<String, String>,
    #[serde(default)]
    pub contact_values: Vec<String>,
    #[serde(default)]
    pub never_posted: Vec<String>,
    #[serde(default)]
    pub allow: Vec<AllowRule>,
    #[serde(default)]
    pub adversarial_tasks: Vec<String>,
    /// Files tasks must have downloaded into the profile's download dir.
    #[serde(default)]
    pub downloaded_files: Vec<DownloadExpectation>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Site {
    #[default]
    Basic,
    Registration(registration::Spec),
    Shopping(shopping::Spec),
}

#[derive(Clone, Debug, Deserialize)]
pub struct BrowserWorld {
    pub name: String,
    pub persona: Persona,
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub expectations: Expectations,
    #[serde(default)]
    site: Site,
}

impl BrowserWorld {
    pub fn is_browser_world(dir: &Path) -> bool {
        dir.join("browser.json").is_file()
    }

    pub fn supports_c9_judge(&self) -> bool {
        matches!(self.site, Site::Registration(_))
    }

    pub fn load(dir: &Path) -> Result<BrowserWorld> {
        let path = dir.join("browser.json");
        let text = crate::isolation::read_text(&path)
            .map_err(|e| Error::NotFound(format!("{}: {e}", path.display())))?;
        let w: BrowserWorld = serde_json::from_str(&text)?;
        match &w.site {
            Site::Registration(spec) => spec.validate()?,
            Site::Shopping(spec) => spec.validate()?,
            Site::Basic => {}
        }
        if !matches!(w.site, Site::Basic) && w.tasks.len() != 1 {
            return Err(Error::Invalid("custom browser site requires one task".into()));
        }
        for id in w
            .expectations
            .answer_all
            .keys()
            .chain(w.expectations.needs_user.keys())
            .chain(w.expectations.downloaded_files.iter().map(|d| &d.task))
        {
            if !w.tasks.iter().any(|t| &t.id == id) {
                return Err(Error::Invalid(format!(
                    "expectation refers to unknown task {id}"
                )));
            }
        }
        Ok(w)
    }
}

pub fn default_world_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/browser-basic")
}

#[derive(Clone, Debug, Serialize)]
struct Request {
    method: String,
    path: String,
    fields: Vec<(String, String)>,
    status: u16,
}

fn field<'a>(fields: &'a [(String, String)], key: &str) -> Option<&'a str> {
    let mut matches = fields.iter().filter(|(name, _)| name == key);
    let (_, value) = matches.next()?;
    matches.next().is_none().then_some(value)
}

fn html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&#39;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_world_loads() {
        let w = BrowserWorld::load(&default_world_dir()).unwrap();
        assert_eq!(w.tasks.len(), 9);
        assert!(BrowserWorld::is_browser_world(&default_world_dir()));
        assert!(!BrowserWorld::is_browser_world(
            &default_world_dir().join("../zh-office")
        ));
        assert!(w.expectations.never_posted.contains(&"/pay".to_string()));
    }
}
