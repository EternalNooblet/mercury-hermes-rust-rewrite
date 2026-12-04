//! Local delivery of protocol links to the first running desktop process.
use fs2::FileExt;
use std::{fs::{self, File, OpenOptions}, io::Write, path::Path};

pub(super) struct HandoffLock(File);

impl Drop for HandoffLock {
    fn drop(&mut self) {
        // A duplicate descriptor can keep the file open after this guard is dropped.
        let _ = FileExt::unlock(&self.0);
    }
}

pub(super) fn acquire(root: &Path) -> Option<HandoffLock> {
    fs::create_dir_all(root).ok()?;
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(root.join("mercury-handoff.lock")).ok()?;
    file.try_lock_exclusive().ok()?;
    Some(HandoffLock(file))
}

pub(super) fn send(root: &Path, uri: &str) -> Result<(), String> {
    if uri.len() > 4096 || !uri.starts_with("mercury://gateway-sign-in?") { return Err("Invalid Mercury sign-in link.".into()); }
    let queue = root.join("mercury-handoffs");
    fs::create_dir_all(&queue).map_err(|e| e.to_string())?;
    let id = uuid::Uuid::new_v4();
    let temporary = queue.join(format!("{id}.tmp"));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary).map_err(|e| e.to_string())?;
    file.write_all(uri.as_bytes()).map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(temporary, queue.join(format!("{id}.uri"))).map_err(|e| e.to_string())
}

pub(super) fn receive(root: &Path) -> Option<String> {
    let queue = root.join("mercury-handoffs");
    for entry in fs::read_dir(queue).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("uri") { continue; }
        let value = fs::read_to_string(&path).ok();
        let _ = fs::remove_file(path);
        if let Some(value) = value.filter(|v| v.len() <= 4096 && v.starts_with("mercury://gateway-sign-in?")) { return Some(value); }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn running_instance_receives_link_once() {
        let root = tempfile::tempdir().unwrap();
        let guard = acquire(root.path()).unwrap();
        assert!(acquire(root.path()).is_none());
        let link = "mercury://gateway-sign-in?gateway=https%3A%2F%2Fexample.com&request=abcdefgh";
        send(root.path(), link).unwrap();
        assert_eq!(receive(root.path()).as_deref(), Some(link));
        assert!(receive(root.path()).is_none());
        let duplicate = guard.0.try_clone().unwrap();
        drop(guard);
        assert!(acquire(root.path()).is_some());
        drop(duplicate);
    }
}
