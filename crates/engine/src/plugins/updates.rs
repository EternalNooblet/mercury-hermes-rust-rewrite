//! Daily plugin updates. The catalog of reviewed pins ships inside the app; once a day the
//! gateway fetches the same file from the repository's main branch, so a pin reviewed there
//! reaches installed plugins without a new release. An update only ever moves a plugin to a
//! catalog pin, never to a repository's newest commit. Each update goes through `install`,
//! which keeps the working copy when anything fails and keeps a switched-off plugin off.
use super::{CatalogEntry, Installed, dir, installed, valid_name};
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::{Path, PathBuf}};

/// The bundled catalog's published copy on the main branch.
pub const CATALOG_URL: &str = "https://raw.githubusercontent.com/itsflownium/mercury-hermes-rust-rewrite/main/crates/engine/assets/catalog/plugins.json.gz";
/// The longest a fetched catalog may be; the bundled one is a few kilobytes.
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
/// How long after a run the next one is due.
pub const INTERVAL_SECS: i64 = 24 * 60 * 60;

/// One catalog row: what the plugin page shows plus the pin `install` reads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row { pub name: String, pub description: String, pub category: String, pub url: String, pub entry: CatalogEntry }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    Updated { name: String, from: String, to: String },
    Failed { name: String, error: String },
}

/// What the last daily run did, kept in the profile for the plugin page.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// Unix seconds of the last finished run.
    pub checked_at: Option<i64>,
    /// Set when the newest catalog could not be fetched and the cached or bundled one was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_error: Option<String>,
    #[serde(default)]
    pub outcomes: Vec<Outcome>,
}

fn cache(root: &Path) -> PathBuf { dir(root).join("catalog.json.gz") }
fn status_path(root: &Path) -> PathBuf { dir(root).join("auto-update.json") }

fn text(row: &[Value], i: usize) -> String { row.get(i).and_then(Value::as_str).unwrap_or_default().to_owned() }

/// Parse a gzipped catalog, keeping only rows `install` would accept.
pub fn parse(gz: &[u8]) -> Result<Vec<Row>> {
    let mut json = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(GzDecoder::new(gz), MAX_CATALOG_BYTES as u64 + 1), &mut json).context("The plugin catalog is not gzip")?;
    ensure!(json.len() <= MAX_CATALOG_BYTES, "The plugin catalog is too large");
    let rows: Vec<Vec<Value>> = serde_json::from_slice(&json).context("The plugin catalog is not a list of rows")?;
    let rows: Vec<Row> = rows.iter().map(|r| Row {
        name: text(r, 0), description: text(r, 1), category: text(r, 2), url: text(r, 3),
        entry: CatalogEntry { name: text(r, 0), title: text(r, 4), repo: text(r, 5), sha: text(r, 6), subdir: text(r, 7) },
    }).filter(|row| valid_name(&row.name) && pinned(&row.entry.sha) && row.entry.repo.starts_with("https://")).collect();
    ensure!(!rows.is_empty(), "The plugin catalog has no plugins");
    Ok(rows)
}

fn pinned(sha: &str) -> bool { sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) }

fn bundled() -> Vec<Row> { parse(include_bytes!("../../assets/catalog/plugins.json.gz")).unwrap_or_default() }

/// The newest catalog this profile has: the last fetched copy, else the bundled one.
pub fn catalog(root: &Path) -> Vec<Row> {
    fs::read(cache(root)).ok().and_then(|bytes| parse(&bytes).ok()).unwrap_or_else(bundled)
}

/// Keep a fetched catalog for `catalog`. Only a catalog that parses replaces the cached copy.
pub fn store_catalog(root: &Path, gz: &[u8]) -> Result<()> {
    parse(gz)?;
    fs::create_dir_all(dir(root))?;
    let staged = tempfile::NamedTempFile::new_in(dir(root))?;
    fs::write(staged.path(), gz)?;
    staged.persist(cache(root)).context("Could not save the plugin catalog")?;
    Ok(())
}

pub fn status(root: &Path) -> Status {
    fs::read(status_path(root)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

pub fn save_status(root: &Path, status: &Status) -> Result<()> {
    fs::create_dir_all(dir(root))?;
    let staged = tempfile::NamedTempFile::new_in(dir(root))?;
    fs::write(staged.path(), serde_json::to_vec_pretty(status)?)?;
    staged.persist(status_path(root)).context("Could not save the plugin update status")?;
    Ok(())
}

/// Whether a daily run is due at `now` (Unix seconds). A clock moved backwards counts as due.
pub fn due(status: &Status, now: i64) -> bool {
    status.checked_at.is_none_or(|at| now < at || now - at >= INTERVAL_SECS)
}

/// The installed plugins whose catalog pin moved.
pub fn pending(list: &[Installed], catalog: &[Row]) -> Vec<CatalogEntry> {
    list.iter().filter_map(|plugin| catalog.iter().find(|row| row.name == plugin.name && super::update_available(plugin, &row.entry.sha)))
        .map(|row| row.entry.clone()).collect()
}

/// Move every installed plugin whose pin changed to the catalog's pin. One failure does not
/// stop the others. Blocking (git): run off async threads.
pub fn update_all(root: &Path, catalog: &[Row], install: impl Fn(&Path, &CatalogEntry) -> Result<Installed>) -> Result<Vec<Outcome>> {
    let list = installed(root)?;
    Ok(pending(&list, catalog).into_iter().map(|entry| {
        let from = list.iter().find(|p| p.name == entry.name).map(|p| p.sha.clone()).unwrap_or_default();
        match install(root, &entry) {
            Ok(record) => Outcome::Updated { name: entry.name, from, to: record.sha },
            Err(error) => Outcome::Failed { name: entry.name, error: format!("{error:#}") },
        }
    }).collect())
}

async fn fetch() -> Result<Vec<u8>> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build()?;
    let response = client.get(CATALOG_URL).send().await?.error_for_status()?;
    ensure!(response.content_length().is_none_or(|n| n <= MAX_CATALOG_BYTES as u64), "The plugin catalog is too large");
    let bytes = response.bytes().await?;
    ensure!(bytes.len() <= MAX_CATALOG_BYTES, "The plugin catalog is too large");
    Ok(bytes.to_vec())
}

/// One update pass: refresh the catalog (keeping the last good one when that fails), update
/// every plugin whose pin moved, and record the result.
pub async fn run(root: &Path) -> Result<Status> {
    let catalog_error = match fetch().await {
        Ok(bytes) => store_catalog(root, &bytes).err(),
        Err(error) => Some(error),
    }.map(|error| format!("{error:#}"));
    let owned = root.to_owned();
    let outcomes = tokio::task::spawn_blocking(move || update_all(&owned, &catalog(&owned), super::install)).await??;
    let status = Status { checked_at: Some(chrono::Utc::now().timestamp()), catalog_error, outcomes };
    save_status(root, &status)?;
    Ok(status)
}

/// One plain sentence for a notification, or `None` when nothing changed.
pub fn summary(outcomes: &[Outcome]) -> Option<String> {
    let updated: Vec<&str> = outcomes.iter().filter_map(|o| match o { Outcome::Updated { name, .. } => Some(name.as_str()), _ => None }).collect();
    let failed: Vec<&str> = outcomes.iter().filter_map(|o| match o { Outcome::Failed { name, .. } => Some(name.as_str()), _ => None }).collect();
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    match (updated.is_empty(), failed.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("Updated {} plugin{}: {}", updated.len(), plural(updated.len()), updated.join(", "))),
        (true, false) => Some(format!("Could not update {}", failed.join(", "))),
        (false, false) => Some(format!("Updated {}; could not update {}", updated.join(", "), failed.join(", "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    fn gz(rows: Value) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(rows.to_string().as_bytes()).unwrap();
        encoder.finish().unwrap()
    }
    fn sha(c: char) -> String { std::iter::repeat_n(c, 40).collect() }
    fn record(name: &str, sha: &str, enabled: bool) -> Installed {
        Installed { name: name.into(), title: name.into(), sha: sha.into(), enabled, ..Default::default() }
    }
    fn write_installed(root: &Path, list: &[Installed]) {
        fs::create_dir_all(dir(root)).unwrap();
        fs::write(super::super::index(root), serde_json::to_vec(list).unwrap()).unwrap();
    }

    #[test]
    fn the_bundled_catalog_parses() {
        assert!(!bundled().is_empty());
    }

    #[test]
    fn rows_without_an_exact_pin_or_https_repository_are_dropped() {
        let rows = parse(&gz(serde_json::json!([
            ["good", "", "", "", "Good", "https://github.com/a/b", sha('a'), ""],
            ["branch", "", "", "", "", "https://github.com/a/b", "main", ""],
            ["plain", "", "", "", "", "http://github.com/a/b", sha('b'), ""],
            ["../escape", "", "", "", "", "https://github.com/a/b", sha('c'), ""],
        ]))).unwrap();
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["good"]);
        assert!(parse(b"not gzip").is_err());
        assert!(parse(&gz(serde_json::json!([]))).is_err(), "an empty catalog never replaces the cached one");
    }

    #[test]
    fn a_fetched_catalog_replaces_the_bundled_one_only_when_it_parses() {
        let home = tempfile::tempdir().unwrap();
        assert!(store_catalog(home.path(), b"broken").is_err());
        assert_eq!(catalog(home.path()), bundled());
        let fetched = gz(serde_json::json!([["notes", "", "", "", "Notes", "https://github.com/a/b", sha('d'), ""]]));
        store_catalog(home.path(), &fetched).unwrap();
        assert_eq!(catalog(home.path())[0].entry.sha, sha('d'));
    }

    #[test]
    fn only_installed_plugins_whose_pin_moved_are_updated_and_one_failure_does_not_stop_the_rest() {
        let home = tempfile::tempdir().unwrap();
        write_installed(home.path(), &[record("same", &sha('1'), true), record("moved", &sha('1'), false), record("broken", &sha('1'), true)]);
        let rows = parse(&gz(serde_json::json!([
            ["same", "", "", "", "", "https://github.com/a/b", sha('1'), ""],
            ["moved", "", "", "", "", "https://github.com/a/b", sha('2'), ""],
            ["broken", "", "", "", "", "https://github.com/a/b", sha('3'), ""],
            ["not-installed", "", "", "", "", "https://github.com/a/b", sha('4'), ""],
        ]))).unwrap();
        let outcomes = update_all(home.path(), &rows, |_, entry| {
            ensure!(entry.name != "broken", "clone failed");
            Ok(record(&entry.name, &entry.sha, false))
        }).unwrap();
        assert_eq!(outcomes, [
            Outcome::Updated { name: "moved".into(), from: sha('1'), to: sha('2') },
            Outcome::Failed { name: "broken".into(), error: "clone failed".into() },
        ]);
        assert_eq!(summary(&outcomes).unwrap(), "Updated moved; could not update broken");
        assert_eq!(summary(&[]), None);
    }

    #[test]
    fn a_run_is_due_once_a_day() {
        let now = 1_800_000_000;
        assert!(due(&Status::default(), now));
        let ran = Status { checked_at: Some(now), ..Default::default() };
        assert!(!due(&ran, now + INTERVAL_SECS - 1));
        assert!(due(&ran, now + INTERVAL_SECS));
        assert!(due(&ran, now - 60), "a clock set back does not stall updates");
    }
}
