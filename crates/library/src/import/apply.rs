//! Applies a reviewed profile preview to a Mercury library: the projects and
//! conversations it keeps, its persona and notes, and its skills as reviews.
//! Other kept items are reported as still pending.
use super::stage::Staged;
use super::*;
use hermes_engine::managed_skills::ReviewSummary;

/// What one profile import brought into the library.
#[derive(Debug, Clone)]
pub struct ProfileImportReport {
    /// One native project per kept Hermes project folder, new or reused.
    pub projects: Vec<Project>,
    pub conversations: Vec<ImportReport>,
    /// The persona and note files now in the Mercury profile, and skills it
    /// already held unchanged.
    pub copied: Vec<PreviewItem>,
    /// Skills waiting in a managed-skill review. None is used until its review
    /// is accepted.
    pub reviews: Vec<(PreviewItem, ReviewSummary)>,
    /// Routines now in Mercury, paused, with their Mercury ids. The reason
    /// says what changed, such as a delivery target to choose again.
    pub routines: Vec<(PreviewItem, String)>,
    /// Kept items this import does not bring over, such as attachments,
    /// routines and files Mercury already has its own version of. Each reason
    /// says what to do. Callers show them so nothing is silently dropped.
    pub pending: Vec<PreviewItem>,
}

impl Library {
    /// Imports the projects and conversations of the Hermes profile at `root`
    /// as `reviewed` describes them.
    ///
    /// The profile is previewed again first and must still match what the
    /// operator reviewed. Running it again reuses the projects and conversations
    /// it created, so later Mercury turns are kept and nothing is duplicated.
    pub fn import_hermes_profile(
        &self,
        root: &Path,
        reviewed: &ImportPreview,
    ) -> Result<ProfileImportReport> {
        let current = preview_hermes_profile(root)?;
        ensure!(
            &current == reviewed,
            "The Hermes profile changed after it was previewed. Review the new preview before importing"
        );
        let mut projects = vec![];
        let mut by_folder = HashMap::new();
        for item in kept(&current, PreviewKind::Project) {
            for folder in &item.folders {
                let project = self.import_project_folder(item, folder)?;
                by_folder.insert(folder.clone(), project.id.clone());
                projects.push(project);
            }
        }
        let mut conversations = vec![];
        let sessions: Vec<&PreviewItem> = kept(&current, PreviewKind::Conversation).collect();
        if !sessions.is_empty() {
            let history = HermesHistory::open(&root.join("state.db"))?;
            for item in sessions {
                let id = item
                    .origin
                    .strip_prefix("hermes:session:")
                    .context("A conversation in the preview has no Hermes session id")?;
                let project = item
                    .workspace
                    .as_ref()
                    .and_then(|folder| by_folder.get(folder))
                    .map(String::as_str);
                conversations.push(self.import_hermes(&history, id, project)?);
            }
        }
        let (mut copied, mut reviews, mut routines, mut pending) = (vec![], vec![], vec![], vec![]);
        for staged in self.stage_profile_files(root, &current)? {
            match staged {
                Staged::Copied(item) => copied.push(item),
                Staged::Review(item, review) => reviews.push((item, review)),
                Staged::Routine(item, id) => routines.push((item, id)),
                Staged::Pending(item) => pending.push(item),
            }
        }
        pending.extend(current.items.into_iter().filter(|item| {
            item.disposition != Disposition::Skip
                && !matches!(
                    item.kind,
                    PreviewKind::Project
                        | PreviewKind::Conversation
                        | PreviewKind::Continuation
                        | PreviewKind::Persona
                        | PreviewKind::Memory
                        | PreviewKind::Skill
                        | PreviewKind::Routine
                        | PreviewKind::Settings
                )
        }));
        Ok(ProfileImportReport {
            projects,
            conversations,
            copied,
            reviews,
            routines,
            pending,
        })
    }

    /// The native project for one Hermes project folder. A folder already in
    /// the library keeps its project and the name the operator gave it.
    fn import_project_folder(&self, item: &PreviewItem, folder: &Path) -> Result<Project> {
        let canonical = fs::canonicalize(folder).with_context(|| {
            format!(
                "The project folder {} is no longer available",
                folder.display()
            )
        })?;
        if let Some(existing) = self
            .projects()?
            .into_iter()
            .find(|project| project.path == canonical)
        {
            return Ok(existing);
        }
        let name = if item.folders.len() == 1 {
            item.label.clone()
        } else {
            let leaf = folder
                .file_name()
                .unwrap_or(folder.as_os_str())
                .to_string_lossy();
            format!("{} · {leaf}", item.label)
        };
        self.create_project(folder, Some(&name), false)
            .or_else(|_| self.create_project(folder, None, false))
    }
}

/// The items of `kind` the plan brings into Mercury.
fn kept(preview: &ImportPreview, kind: PreviewKind) -> impl Iterator<Item = &PreviewItem> {
    preview
        .items
        .iter()
        .filter(move |item| item.kind == kind && item.disposition != Disposition::Skip)
}

#[cfg(test)]
mod tests;
