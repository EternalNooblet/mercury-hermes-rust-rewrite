//! Daily plugin updates. The catalog of reviewed pins ships inside the app; once a day the
//! gateway fetches the same file from the repository's main branch, so a pin reviewed there
//! reaches installed plugins without a new release. An update only ever moves a plugin to a
//! catalog pin, never to a repository's newest commit. Each update goes through `install`,
//! which keeps the working copy when anything fails and keeps a switched-off plugin off.
use super::{CatalogEntry, Installed, PluginSource, dir, installed, valid_name};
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
    /// Set when the catalog could not be refreshed, so automatic updates were deferred.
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
    }).filter(|row| valid_name(&row.name) && PluginSource::from_catalog(&row.entry).is_ok()).collect();
    ensure!(!rows.is_empty(), "The plugin catalog has no plugins");
    Ok(rows)
}

fn bundled() -> Vec<Row> { parse(include_bytes!("../../assets/catalog/plugins.json.gz")).unwrap_or_default() }

/// The newest catalog this profile has: the last fetched copy, else the bundled one.
pub fn catalog(root: &Path) -> Vec<Row> {
    fs::read(cache(root)).ok().and_then(|bytes| parse(&bytes).ok()).unwrap_or_else(bundled)
}

/// Keep a fetched catalog for `catalog`. Only a catalog that parses replaces the cached copy.
fn store_catalog(root: &Path, gz: &[u8]) -> Result<Vec<Row>> {
    let rows = parse(gz)?;
    fs::create_dir_all(dir(root))?;
    let staged = tempfile::NamedTempFile::new_in(dir(root))?;
    fs::write(staged.path(), gz)?;
    staged.persist(cache(root)).context("Could not save the plugin catalog")?;
    Ok(rows)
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

/// Match the catalog against the recorded source of an existing installation.
fn pending<'a, 'b>(list: &'a [Installed], catalog: &'b [Row]) -> impl Iterator<Item = (&'a PluginSource, &'b CatalogEntry)> {
    list.iter().filter_map(move |plugin| {
        let proof = plugin.provenance.as_ref().filter(|proof| proof.version == 1 && proof.source.commit == plugin.sha)?;
        catalog.iter().find_map(|row| {
            if row.name != plugin.name || !super::update_available(plugin, &row.entry.sha) {
                return None;
            }
            let pin = PluginSource::from_catalog(&row.entry).ok()?;
            proof.source.same_location(&pin).then_some((&proof.source, &row.entry))
        })
    })
}

/// A failed update leaves its existing installation in place and allows the next one to run.
fn update_all(
    root: &Path,
    catalog: &[Row],
    install: impl Fn(&Path, &CatalogEntry, &PluginSource) -> Result<Installed>,
) -> Result<Vec<Outcome>> {
    let list = installed(root)?;
    Ok(pending(&list, catalog).map(|(previous, entry)| match install(root, entry, previous) {
        Ok(record) => Outcome::Updated { name: entry.name.clone(), from: previous.commit.clone(), to: record.sha },
        Err(error) => Outcome::Failed { name: entry.name.clone(), error: format!("{error:#}") },
    }).collect())
}

async fn fetch() -> Result<Vec<u8>> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build()?;
    let mut response = client.get(CATALOG_URL).send().await?.error_for_status()?;
    ensure!(response.content_length().is_none_or(|n| n <= MAX_CATALOG_BYTES as u64), "The plugin catalog is too large");
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= MAX_CATALOG_BYTES - bytes.len(), "The plugin catalog is too large");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn apply_catalog(root: &Path, fetched: Result<Vec<u8>>) -> Result<Status> {
    let mut status = Status { checked_at: Some(chrono::Utc::now().timestamp()), ..Status::default() };
    match fetched.and_then(|bytes| store_catalog(root, &bytes)) {
        Ok(rows) => status.outcomes = update_all(root, &rows, |root, entry, previous| {
            super::install_checked(root, entry, Some(previous))
        })?,
        Err(error) => status.catalog_error = Some(format!("{error:#}")),
    }
    save_status(root, &status)?;
    Ok(status)
}

/// Apply reviewed pins from a fresh catalog. Cached pins remain available for browsing.
pub async fn run(root: &Path) -> Result<Status> {
    let fetched = fetch().await;
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || apply_catalog(&root, fetched)).await?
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
        let source = PluginSource { repository: "https://github.com/a/b".into(), commit: sha.into(), subdir: String::new() };
        let provenance = super::super::PluginProvenance {
            version: 1, source, checkout_sha256: String::new(), python_requirements: Vec::new(), python_packages_sha256: None,
        };
        Installed { name: name.into(), title: name.into(), sha: sha.into(), enabled, provenance: Some(provenance), ..Default::default() }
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
        let legacy = Installed { provenance: None, ..record("legacy", &sha('1'), true) };
        write_installed(home.path(), &[
            record("same", &sha('1'), true), record("moved", &sha('1'), false),
            record("broken", &sha('1'), true), record("different-repo", &sha('1'), true),
            record("different-folder", &sha('1'), true), legacy,
        ]);
        let rows = parse(&gz(serde_json::json!([
            ["same", "", "", "", "", "https://github.com/a/b", sha('1'), ""],
            ["moved", "", "", "", "", "https://github.com/a/b", sha('2'), ""],
            ["broken", "", "", "", "", "https://github.com/a/b", sha('3'), ""],
            ["not-installed", "", "", "", "", "https://github.com/a/b", sha('4'), ""],
            ["different-repo", "", "", "", "", "https://github.com/b/a", sha('4'), ""],
            ["different-folder", "", "", "", "", "https://github.com/a/b", sha('4'), "other"],
            ["legacy", "", "", "", "", "https://github.com/a/b", sha('4'), ""],
        ]))).unwrap();
        let outcomes = update_all(home.path(), &rows, |_, entry, previous| {
            assert_eq!(previous.commit, sha('1'));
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
    fn a_failed_catalog_refresh_preserves_the_cache_without_applying_its_pins() {
        let home = tempfile::tempdir().unwrap();
        let installed = record("notes", &sha('2'), true);
        write_installed(home.path(), std::slice::from_ref(&installed));
        let stale = gz(serde_json::json!([["notes", "", "", "", "Notes", "https://github.com/a/b", sha('1'), ""]]));
        store_catalog(home.path(), &stale).unwrap();

        let status = apply_catalog(home.path(), Ok(b"invalid latest catalog".to_vec())).unwrap();

        assert!(status.catalog_error.is_some());
        assert!(status.outcomes.is_empty());
        assert_eq!(super::installed(home.path()).unwrap(), [installed]);
        assert_eq!(catalog(home.path())[0].entry.sha, sha('1'));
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
