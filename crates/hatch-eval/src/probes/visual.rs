use super::{relative_file, Images, IMAGE_TYPE};
use hatch_core::{image, Error, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Deserialize)]
pub(super) struct Source {
    image: Option<String>,
    screenshot: Option<String>,
    scan_pdf: Option<String>,
    pages: Option<usize>,
}

impl Source {
    pub(super) fn valid(&self) -> bool {
        match (&self.image, &self.screenshot, &self.scan_pdf, self.pages) {
            (Some(path), None, None, None) | (None, Some(path), None, None) => relative_file(path),
            (None, None, Some(path), Some(pages)) => {
                relative_file(path) && (1..=image::MAX_IMAGES).contains(&pages)
            }
            _ => false,
        }
    }

    pub(super) fn load(&self, root: &Path) -> Result<Images> {
        if let Some(file) = &self.image {
            let encoded: String = std::fs::read_to_string(fixture_path(root, file)?)?
                .chars()
                .filter(|ch| !ch.is_ascii_whitespace())
                .collect();
            image::validate_image(&encoded, IMAGE_TYPE).map_err(Error::Invalid)?;
            return Ok(vec![(encoded, IMAGE_TYPE.into())]);
        }
        if let Some(file) = &self.screenshot {
            return Ok(vec![png(&fixture_path(root, file)?)?]);
        }
        let file = self.scan_pdf.as_deref().expect("validated visual source");
        let pages = self.pages.expect("validated page count");
        scan_pages(&fixture_path(root, file)?, pages)
    }

    /// Raw bytes of the image or scan, with `image` fixtures decoded from
    /// base64, so that the same picture compares equal in either encoding.
    pub(super) fn fixture_bytes(&self, root: &Path) -> Result<Vec<u8>> {
        let file = [&self.image, &self.screenshot, &self.scan_pdf]
            .into_iter()
            .find_map(Option::as_deref)
            .expect("validated visual source");
        let bytes = std::fs::read(fixture_path(root, file)?)?;
        if self.image.is_none() {
            return Ok(bytes);
        }
        decode_base64_text(&bytes)
            .ok_or_else(|| Error::Invalid(format!("{file} is not valid base64")))
    }

    pub(super) fn kind(&self) -> &'static str {
        if self.scan_pdf.is_some() {
            "scan_pdf"
        } else if self.screenshot.is_some() {
            "screenshot"
        } else {
            "image"
        }
    }
}

/// Decode a base64 text fixture, ignoring ASCII whitespace such as line wraps.
pub(super) fn decode_base64_text(bytes: &[u8]) -> Option<Vec<u8>> {
    let text: String = std::str::from_utf8(bytes)
        .ok()?
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    image::decode_base64(&text)
}

fn fixture_path(root: &Path, file: &str) -> Result<PathBuf> {
    let path = root.join(file).canonicalize()?;
    if !path.starts_with(root) || !path.is_file() {
        return Err(Error::Invalid(format!(
            "visual input is outside the fixture or is not a file: {file}"
        )));
    }
    Ok(path)
}

fn png(path: &Path) -> Result<(String, String)> {
    if path.metadata()?.len() > image::MAX_IMAGE_BYTES as u64 {
        return Err(Error::Invalid(format!(
            "{} exceeds the image size cap",
            path.display()
        )));
    }
    let (data, media) = image::encode_image(&std::fs::read(path)?).map_err(Error::Invalid)?;
    if media != IMAGE_TYPE {
        return Err(Error::Invalid(format!("{} is not a PNG", path.display())));
    }
    Ok((data, media.into()))
}

fn run_poppler(command: &mut Command, tool: &str) -> Result<Output> {
    let output = command
        .output()
        .map_err(|error| Error::Invalid(format!("{tool}: {error} (install poppler-utils)")))?;
    if !output.status.success() {
        return Err(Error::Invalid(format!(
            "{tool}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output)
}

fn scan_pages(file: &Path, pages: usize) -> Result<Images> {
    if file.metadata()?.len() > 10 * 1024 * 1024 {
        return Err(Error::Invalid("scanned PDF exceeds 10 MiB".into()));
    }
    // Read one extra page to prevent a fixture from quietly hiding pages.
    let end = (pages + 1).to_string();
    let text = run_poppler(
        Command::new("pdftotext")
            .args(["-f", "1", "-l", &end])
            .arg(file)
            .arg("-"),
        "pdftotext",
    )?;
    if text
        .stdout
        .iter()
        .any(|byte| !byte.is_ascii_whitespace() && *byte != 0x0c)
    {
        return Err(Error::Invalid(
            "the scanned PDF has an extractable text layer".into(),
        ));
    }

    let temp = tempfile::tempdir()?;
    run_poppler(
        Command::new("pdftoppm")
            .args(["-f", "1", "-l", &end, "-scale-to", "1400", "-png"])
            .arg(file)
            .arg(temp.path().join("page")),
        "pdftoppm",
    )?;
    let mut files = std::fs::read_dir(temp.path())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.sort_unstable();
    if files.len() != pages {
        return Err(Error::Invalid(format!(
            "expected {pages} scan pages, rendered {}",
            files.len()
        )));
    }
    files.iter().map(|file| png(file)).collect()
}
