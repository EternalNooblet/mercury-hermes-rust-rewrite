use super::*;
use std::collections::HashSet;

const MAX_PATHS: usize = 32;
const MAX_TOTAL: usize = 8 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct Item {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
    mode: Option<u32>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Group {
    id: String,
    created_at: String,
    workspace: PathBuf,
    identity: String,
    session_id: String,
    turn_index: usize,
    tool_call_id: String,
    state: String,
    items: Vec<Item>,
    restored_files: Vec<PathBuf>,
}
#[derive(Default, Serialize, Deserialize)]
struct Index {
    groups: Vec<Group>,
}
#[derive(Clone, Debug, Serialize)]
pub struct TerminalSummary {
    pub id: String,
    pub created_at: String,
    pub paths: Vec<PathBuf>,
    pub session_id: String,
    pub turn_index: usize,
    pub tool_call_id: String,
    pub state: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct TerminalPlan {
    pub summary: TerminalSummary,
    pub preview: String,
    pub confirmation: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct TerminalRestore {
    pub restored_files: Vec<PathBuf>,
    pub undo_checkpoint_id: Option<String>,
    pub error: Option<String>,
}
#[derive(Debug)]
pub struct TerminalToken {
    pub id: String,
    lease: Option<File>,
    store: Store,
}
impl Drop for TerminalToken {
    fn drop(&mut self) {
        drop(self.lease.take());
        if let Ok(_lock) = self.store.terminal_lock() {
            if let Ok(index) = self.store.terminal_index() {
                if !index
                    .groups
                    .iter()
                    .any(|g| g.id == self.id && g.state == "pending")
                {
                    let _ = fs::remove_file(self.store.root.join(format!("{}.lock", self.id)));
                }
            }
        }
    }
}
impl Group {
    fn summary(&self) -> TerminalSummary {
        TerminalSummary {
            id: self.id.clone(),
            created_at: self.created_at.clone(),
            paths: self.items.iter().map(|i| i.path.clone()).collect(),
            session_id: self.session_id.clone(),
            turn_index: self.turn_index,
            tool_call_id: self.tool_call_id.clone(),
            state: self.state.clone(),
        }
    }
}
fn workspace_identity(dir: &Dir) -> Result<String> {
    let (volume, file) = identity(dir)?.context("Workspace identity unavailable")?;
    Ok(format!("{volume}:{file}"))
}
fn open_identified(path: &Path, expected: &str) -> Result<Dir> {
    let dir = Dir::open_ambient_dir(path, ambient_authority())?;
    ensure!(
        workspace_identity(&dir)? == expected,
        "Workspace was replaced"
    );
    Ok(dir)
}
fn check_target(dir: &Dir, path: &Path) -> Result<()> {
    check_links(dir, path)?;
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        let mut prefix = PathBuf::new();
        for component in path.components() {
            prefix.push(component.as_os_str());
            match dir.symlink_metadata(&prefix) {
                Ok(meta) => ensure!(
                    meta.file_attributes() & 0x400 == 0,
                    "Reparse points are not supported"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    #[cfg(unix)]
    if let Ok(meta) = dir.symlink_metadata(path) {
        use cap_std::fs::MetadataExt;
        ensure!(meta.nlink() == 1, "Hard-linked files are not supported");
    }
    #[cfg(windows)]
    if let Ok(file) = dir.open(path) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
        }
        ensure!(
            info.nNumberOfLinks == 1,
            "Hard-linked files are not supported"
        );
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure!(
        dir.metadata(parent)?.is_dir(),
        "Checkpoint parent must already exist"
    );
    Ok(())
}
impl Store {
    fn terminal_lock(&self) -> Result<File> {
        let path = self.root.join("terminal.lock");
        if let Ok(m) = fs::symlink_metadata(&path) {
            ensure!(m.file_type().is_file(), "Invalid terminal checkpoint lock");
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.lock_exclusive()?;
        Ok(file)
    }
    fn terminal_index(&self) -> Result<Index> {
        let path = self.root.join("terminal.json");
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Index::default()),
            Err(e) => return Err(e.into()),
            Ok(m) => ensure!(
                m.file_type().is_file() && m.len() <= MAX_STORE as u64,
                "Invalid terminal checkpoint index"
            ),
        }
        let bytes = fs::read(path)?;
        ensure!(
            bytes.len() <= MAX_STORE,
            "Terminal checkpoint index is too large"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }
    fn save_terminal(&self, index: &Index) -> Result<()> {
        let bytes = serde_json::to_vec(index)?;
        ensure!(
            bytes.len() <= MAX_STORE,
            "Terminal checkpoint storage is full"
        );
        let mut tmp = NamedTempFile::new_in(&self.root)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.root.join("terminal.json"))?;
        #[cfg(unix)]
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }
    fn terminal_lease(&self, id: &str, create: bool) -> Result<File> {
        ensure!(
            id.starts_with("terminal-")
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "Invalid checkpoint ID"
        );
        let path = self.root.join(format!("{id}.lock"));
        if let Ok(m) = fs::symlink_metadata(&path) {
            ensure!(m.file_type().is_file(), "Invalid checkpoint lease");
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true);
        if create {
            opts.create_new(true);
        } else {
            opts.create(true).truncate(false);
        }
        Ok(opts.open(path)?)
    }
    fn reconcile_terminal(&self, index: &mut Index) -> Result<()> {
        for g in &mut index.groups {
            if g.state == "pending" {
                let lease = self.terminal_lease(&g.id, false)?;
                match lease.try_lock_exclusive() {
                    Ok(()) => {
                        g.state = "uncertain".into();
                        drop(lease);
                        let _ = fs::remove_file(self.root.join(format!("{}.lock", g.id)));
                    }
                    Err(e) if e.kind() == fs2::lock_contended_error().kind() => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }
    pub fn validate_terminal_paths(
        &self,
        workspace: &Path,
        paths: &[PathBuf],
    ) -> Result<Vec<PathBuf>> {
        ensure!(
            !paths.is_empty() && paths.len() <= MAX_PATHS,
            "Select between 1 and 32 files"
        );
        let root = workspace.canonicalize()?;
        ensure!(root.is_dir(), "Workspace unavailable");
        let dir = Dir::open_ambient_dir(&root, ambient_authority())?;
        let _ = workspace_identity(&dir)?;
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut total = 0usize;
        for p in paths {
            let p = relative(p)?;
            ensure!(p.to_str().is_some(), "Checkpoint paths must be UTF-8");
            ensure!(
                !p.components()
                    .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git")),
                "Git metadata is protected"
            );
            let full = root.join(&p);
            let profile = self.root.parent().context("Invalid checkpoint store")?;
            ensure!(
                !full.starts_with(&self.root),
                "Checkpoint storage is protected"
            );
            if full.starts_with(profile) {
                ensure!(
                    root.strip_prefix(profile).ok().is_some_and(|suffix| suffix
                        .components()
                        .any(|c| c.as_os_str() == "workspace")),
                    "Profile state is protected"
                );
            }
            #[cfg(windows)]
            for component in p.components() {
                let name = component.as_os_str().to_string_lossy();
                ensure!(
                    !name.contains(':') && !name.ends_with('.') && !name.ends_with(' '),
                    "Unsupported Windows path"
                );
            }
            let key = p.to_string_lossy().replace('\\', "/").to_lowercase();
            ensure!(seen.insert(key), "Duplicate checkpoint path");
            check_links(&dir, &p)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                let mut prefix = root.clone();
                for component in p.components() {
                    prefix.push(component.as_os_str());
                    match fs::symlink_metadata(&prefix) {
                        Ok(m) => ensure!(
                            m.file_attributes() & 0x400 == 0,
                            "Reparse points are not supported"
                        ),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            let parent = p.parent().unwrap_or(Path::new("."));
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            ensure!(
                dir.metadata(parent)?.is_dir(),
                "Checkpoint parent must already exist"
            );
            #[cfg(unix)]
            if let Ok(meta) = dir.symlink_metadata(&p) {
                use cap_std::fs::MetadataExt;
                ensure!(meta.nlink() == 1, "Hard-linked files are not supported");
            }
            #[cfg(windows)]
            if let Ok(file) = dir.open(&p) {
                use std::os::windows::io::AsRawHandle;
                use windows::Win32::{
                    Foundation::HANDLE,
                    Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
                };
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                unsafe {
                    GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
                }
                ensure!(
                    info.nNumberOfLinks == 1,
                    "Hard-linked files are not supported"
                );
            }
            let current = read_current(&dir, &p)?;
            total += current.as_ref().map_or(0, String::len);
            ensure!(total <= MAX_TOTAL, "Checkpoint selection is too large");
            out.push(p);
        }
        Ok(out)
    }
    pub fn begin_terminal(
        &self,
        workspace: &Path,
        session_id: &str,
        turn_index: usize,
        tool_call_id: &str,
        paths: &[PathBuf],
    ) -> Result<TerminalToken> {
        ensure!(
            !session_id.is_empty() && !tool_call_id.is_empty(),
            "Missing checkpoint scope"
        );
        let workspace = workspace.canonicalize()?;
        let paths = self.validate_terminal_paths(&workspace, paths)?;

        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        self.reconcile_terminal(&mut index)?;
        ensure!(
            !index.groups.iter().any(|g| g.workspace == workspace
                && g.state == "pending"
                && g.items.iter().any(|i| paths.contains(&i.path))),
            "A checkpoint for this file is already in progress"
        );
        let dir = Dir::open_ambient_dir(&workspace, ambient_authority())?;
        let identity = workspace_identity(&dir)?;
        let mut items = Vec::new();
        for path in paths {
            check_target(&dir, &path)?;
            let before = read_current(&dir, &path)?;
            #[cfg(unix)]
            let mode = {
                use cap_std::fs::MetadataExt;
                dir.symlink_metadata(&path).ok().map(|m| m.mode())
            };
            #[cfg(not(unix))]
            let mode = None;
            items.push(Item {
                path,
                before,
                after: None,
                mode,
            });
        }
        ensure!(
            index
                .groups
                .iter()
                .filter(|g| matches!(g.state.as_str(), "uncertain" | "partial"))
                .count()
                < self.max,
            "Checkpoint retention is full of uncertain recovery records"
        );
        ensure!(
            index.groups.iter().filter(|g| g.state == "pending").count() < self.max,
            "Checkpoint retention is full of pending writes"
        );
        let id = format!("terminal-{}", identifier());
        let lease = self.terminal_lease(&id, true)?;
        lease.lock_exclusive()?;
        index.groups.push(Group {
            id: id.clone(),
            created_at: stamp(),
            workspace,
            identity,
            session_id: session_id.into(),
            turn_index,
            tool_call_id: tool_call_id.into(),
            state: "pending".into(),
            items,
            restored_files: Vec::new(),
        });
        if let Err(error) = self.save_terminal(&index) {
            drop(lease);
            let _ = fs::remove_file(self.root.join(format!("{id}.lock")));
            return Err(error);
        }
        Ok(TerminalToken {
            id,
            lease: Some(lease),
            store: self.clone(),
        })
    }
    pub fn finish_terminal(&self, token: &TerminalToken) -> Result<Option<TerminalSummary>> {
        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        let pos = index
            .groups
            .iter()
            .position(|g| g.id == token.id)
            .context("Checkpoint not found")?;
        let g = &mut index.groups[pos];
        ensure!(g.state == "pending", "Checkpoint is not pending");
        let dir = open_identified(&g.workspace, &g.identity)?;
        let mut total = 0;
        for item in &mut g.items {
            check_target(&dir, &item.path)?;
            let after = read_current(&dir, &item.path)?;
            total += after.as_ref().map_or(0, String::len);
            ensure!(total <= MAX_TOTAL, "Checkpoint result is too large");
            item.after = after;
        }
        g.items.retain(|i| i.before != i.after);
        if g.items.is_empty() {
            index.groups.remove(pos);
            self.save_terminal(&index)?;
            return Ok(None);
        }
        g.state = "ready".into();
        let result = g.summary();
        while index
            .groups
            .iter()
            .filter(|g| g.state == "ready" || g.state == "restored")
            .count()
            > self.max
        {
            if let Some(i) = index
                .groups
                .iter()
                .position(|g| (g.state == "ready" || g.state == "restored") && g.id != token.id)
            {
                index.groups.remove(i);
            } else {
                break;
            }
        }
        self.save_terminal(&index)?;
        Ok(Some(result))
    }
    pub fn terminal_list(
        &self,
        workspace: &Path,
        session_id: &str,
    ) -> Result<Vec<TerminalSummary>> {
        let workspace = workspace.canonicalize()?;
        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        self.reconcile_terminal(&mut index)?;
        self.save_terminal(&index)?;
        Ok(index
            .groups
            .iter()
            .rev()
            .filter(|g| g.workspace == workspace && g.session_id == session_id)
            .map(Group::summary)
            .collect())
    }
    pub fn prepare_terminal_restore(
        &self,
        workspace: &Path,
        session_id: &str,
        id: &str,
    ) -> Result<TerminalPlan> {
        let workspace = workspace.canonicalize()?;
        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        self.reconcile_terminal(&mut index)?;
        self.save_terminal(&index)?;
        let g = index
            .groups
            .iter()
            .find(|g| g.id == id && g.workspace == workspace && g.session_id == session_id)
            .context("Checkpoint not found")?;
        let confirmation = if g.state == "ready" {
            self.validate_terminal_paths(
                &workspace,
                &g.items.iter().map(|i| i.path.clone()).collect::<Vec<_>>(),
            )?;
            let dir = open_identified(&workspace, &g.identity)?;
            for item in &g.items {
                check_target(&dir, &item.path)?;
                ensure!(
                    read_current(&dir, &item.path)? == item.after,
                    "File changed after checkpoint"
                );
            }
            Some(hash(&serde_json::to_vec(g)?))
        } else {
            None
        };
        // Bound the complete preview while giving every selected file a share.
        let per_content = 16_000 / (g.items.len().max(1) * 2);
        let show = |content: &Option<String>| -> String {
            match content {
                None => "[missing file]".into(),
                Some(text) if text.is_empty() => "[empty file]".into(),
                Some(text) => {
                    let mut chars = text.chars();
                    let mut shown: String = chars.by_ref().take(per_content).collect();
                    if chars.next().is_some() {
                        shown.push_str("\n[truncated]");
                    }
                    shown
                }
            }
        };
        let mut preview = format!("Checkpoint state: {}\n", g.state);
        if g.state == "partial" {
            preview.push_str(
                "Recorded restored files may be incomplete if recovery was interrupted.\n",
            );
        }
        for item in &g.items {
            preview.push_str(&format!(
                "\n--- {} ---\nCaptured before:\n{}\n",
                item.path.display(),
                show(&item.before)
            ));
            if matches!(g.state.as_str(), "ready" | "restored") {
                preview.push_str(&format!("Captured after:\n{}\n", show(&item.after)));
            } else {
                preview
                    .push_str("After: outcome uncertain; no restore confirmation is available.\n");
            }
        }
        Ok(TerminalPlan {
            summary: g.summary(),
            preview,
            confirmation,
        })
    }
    pub fn restore_terminal(
        &self,
        workspace: &Path,
        session_id: &str,
        id: &str,
        confirmation: &str,
    ) -> Result<TerminalRestore> {
        let workspace = workspace.canonicalize()?;
        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        self.reconcile_terminal(&mut index)?;
        let pos = index
            .groups
            .iter()
            .position(|g| g.id == id && g.workspace == workspace && g.session_id == session_id)
            .context("Checkpoint not found")?;
        let g = index.groups[pos].clone();
        ensure!(
            !index.groups.iter().any(|other| other.workspace == workspace
                && other.state == "pending"
                && other
                    .items
                    .iter()
                    .any(|i| g.items.iter().any(|j| j.path == i.path))),
            "A checkpoint for this file is already in progress"
        );
        ensure!(
            g.state == "ready" && hash(&serde_json::to_vec(&g)?) == confirmation,
            "Checkpoint changed; review again"
        );

        self.validate_terminal_paths(
            &workspace,
            &g.items.iter().map(|i| i.path.clone()).collect::<Vec<_>>(),
        )?;
        let dir = open_identified(&workspace, &g.identity)?;
        for item in &g.items {
            check_target(&dir, &item.path)?;
            ensure!(
                read_current(&dir, &item.path)? == item.after,
                "File changed after checkpoint"
            );
        }
        ensure!(
            index
                .groups
                .iter()
                .filter(|g| matches!(g.state.as_str(), "uncertain" | "partial"))
                .count()
                < self.max,
            "Checkpoint retention is full of uncertain recovery records"
        );
        while index
            .groups
            .iter()
            .filter(|g| matches!(g.state.as_str(), "ready" | "restored"))
            .count()
            > self.max
        {
            if let Some(i) = index.groups.iter().position(|item| {
                item.id != id && matches!(item.state.as_str(), "ready" | "restored")
            }) {
                index.groups.remove(i);
            } else {
                break;
            }
        }
        // Re-find after pruning, as earlier entries may have shifted.
        let pos = index
            .groups
            .iter()
            .position(|item| item.id == id)
            .context("Checkpoint not found")?;
        let undo_id = format!("terminal-{}", identifier());
        let mut undo = g.clone();
        undo.id = undo_id.clone();
        undo.created_at = stamp();
        undo.state = "uncertain".into();
        undo.restored_files.clear();
        for item in &mut undo.items {
            std::mem::swap(&mut item.before, &mut item.after);
        }
        index.groups[pos].state = "partial".into();
        index.groups.push(undo);
        self.save_terminal(&index)?;
        let mut restored = Vec::new();
        let mut error = None;
        for item in &g.items {
            let expected = item.after.as_ref().map(|s| hash(s.as_bytes()));
            let result = (|| -> Result<()> {
                match &item.before {
                    Some(before) => {
                        // Preserve a later chmod when replacing an existing file.
                        #[cfg(unix)]
                        let mode = {
                            use cap_std::fs::MetadataExt;
                            dir.symlink_metadata(&item.path)
                                .ok()
                                .map(|m| m.mode())
                                .or(item.mode)
                        };
                        #[cfg(not(unix))]
                        let mode = item.mode;
                        atomic_write(&dir, &item.path, before, mode, expected.as_deref())?
                    }
                    None => {
                        let parent = open_parent(&dir, &item.path)?;
                        let name = item.path.file_name().context("Invalid path")?;
                        verify_current(&parent, Path::new(name), expected.as_deref())?;
                        parent.remove_file(name)?;
                    }
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    restored.push(item.path.clone());
                    index.groups[pos].restored_files = restored.clone();
                    if let Err(e) = self.save_terminal(&index) {
                        error = Some(format!("Could not record restore progress: {e:#}"));
                        break;
                    }
                }
                Err(e) => {
                    error = Some(format!("{e:#}"));
                    break;
                }
            }
        }
        if error.is_some() && !restored.is_empty() {
            let verified = g
                .items
                .iter()
                .filter(|item| restored.contains(&item.path))
                .all(|item| {
                    read_current(&dir, &item.path).is_ok_and(|current| current == item.before)
                });
            if verified {
                if let Some(undo) = index.groups.iter_mut().find(|u| u.id == undo_id) {
                    undo.items.retain(|item| restored.contains(&item.path));
                    undo.state = "ready".into();
                }
                if let Err(e) = self.save_terminal(&index) {
                    error = Some(format!(
                        "{}; could not record partial undo: {e:#}",
                        error.unwrap_or_default()
                    ));
                }
            }
        }
        if error.is_none() {
            index.groups[pos].state = "restored".into();
            if let Some(undo) = index.groups.iter_mut().find(|u| u.id == undo_id) {
                undo.state = "ready".into();
            }
            while index
                .groups
                .iter()
                .filter(|g| matches!(g.state.as_str(), "ready" | "restored"))
                .count()
                > self.max
            {
                if let Some(i) = index.groups.iter().position(|g| {
                    g.id != undo_id && matches!(g.state.as_str(), "ready" | "restored")
                }) {
                    index.groups.remove(i);
                } else {
                    break;
                }
            }
            if let Err(e) = self.save_terminal(&index) {
                error = Some(format!("Could not finalize restore: {e:#}"));
            }
        }
        Ok(TerminalRestore {
            restored_files: restored,
            undo_checkpoint_id: Some(undo_id),
            error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grouped_restore_conflict_and_interruption() -> Result<()> {
        let base = tempfile::tempdir()?;
        let profile = base.path().join("profile");
        let workspace = base.path().join("workspace");
        fs::create_dir(&profile)?;
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("one"), "old")?;
        fs::write(workspace.join("two"), "delete")?;
        let store = Store::open(&profile, 10)?;
        let paths = vec![PathBuf::from("one"), PathBuf::from("two")];
        let token = store.begin_terminal(&workspace, "session", 2, "call", &paths)?;
        fs::write(workspace.join("one"), "new")?;
        fs::remove_file(workspace.join("two"))?;
        let summary = store.finish_terminal(&token)?.unwrap();
        assert_eq!(summary.paths.len(), 2);
        let plan = store.prepare_terminal_restore(&workspace, "session", &summary.id)?;
        assert!(plan.preview.contains("old") && plan.preview.contains("new"));
        assert!(plan.preview.contains("[missing file]"));
        fs::write(workspace.join("one"), "later")?;
        assert!(
            store
                .restore_terminal(
                    &workspace,
                    "session",
                    &summary.id,
                    plan.confirmation.as_deref().unwrap()
                )
                .is_err()
        );
        fs::write(workspace.join("one"), "new")?;
        let result = store.restore_terminal(
            &workspace,
            "session",
            &summary.id,
            plan.confirmation.as_deref().unwrap(),
        )?;
        assert_eq!(result.restored_files.len(), 2);
        assert!(result.error.is_none());
        assert_eq!(fs::read_to_string(workspace.join("one"))?, "old");
        assert_eq!(fs::read_to_string(workspace.join("two"))?, "delete");
        let token = store.begin_terminal(&workspace, "session", 3, "call2", &paths)?;
        let interrupted_id = token.id.clone();
        drop(token);
        let uncertain = store.prepare_terminal_restore(&workspace, "session", &interrupted_id)?;
        assert!(uncertain.confirmation.is_none());
        assert!(uncertain.preview.contains("old"));
        assert_eq!(
            store.terminal_list(&workspace, "session")?[0].state,
            "uncertain"
        );
        Ok(())
    }
}
