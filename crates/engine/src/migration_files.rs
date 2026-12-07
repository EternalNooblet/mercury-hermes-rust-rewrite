//! Host-local files left by a stock dashboard migration.
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub(crate) struct ProfileHomes(Vec<PathBuf>);

impl ProfileHomes {
    pub(crate) fn configured() -> Self {
        let mut homes = Self::default();
        let stock = std::env::var_os("HERMES_HOME")
            .map(PathBuf::from)
            .or_else(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".hermes")));
        for root in stock
            .into_iter()
            .chain(crate::history::Store::default_dir().ok())
        {
            homes.include(&root);
        }
        homes
    }

    pub(crate) fn include(&mut self, home: &Path) {
        let home = home.canonicalize().unwrap_or_else(|_| home.to_owned());
        let registry = home
            .parent()
            .filter(|parent| parent.ends_with("profiles"))
            .and_then(Path::parent)
            .unwrap_or(&home);
        if !self.0.iter().any(|known| known == registry) {
            self.0.push(registry.to_owned());
        }
    }

    pub(crate) fn contains_migration_file(&self, path: &Path) -> bool {
        self.0.iter().any(|home| {
            let mut parts = path.iter();
            // A workspace can sit above the registry. On a case-insensitive
            // volume callers may spell any component of that path differently.
            if !home.iter().all(|expected| {
                parts
                    .next()
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
            }) {
                return false;
            }
            let Some(mut store) = parts.next() else {
                return false;
            };
            if store.eq_ignore_ascii_case("profiles") {
                let Some(name) = parts.nth(1) else {
                    return false;
                };
                store = name;
            }
            store.eq_ignore_ascii_case("backend_migration")
                || store.eq_ignore_ascii_case("backend_migration.json")
        })
    }
}
