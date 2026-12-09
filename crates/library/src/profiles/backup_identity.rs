#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO, FileIdInfo, FileStandardInfo,
    GetFileInformationByHandleEx,
};
#[cfg(windows)]
use std::mem::size_of;
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::Path,
};

#[cfg(unix)]
pub(super) type FileIdentity = (u64, u64);

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct FileIdentity {
    volume: u64,
    id: [u8; 16],
}

#[cfg(windows)]
impl From<FILE_ID_INFO> for FileIdentity {
    fn from(info: FILE_ID_INFO) -> Self {
        Self { volume: info.VolumeSerialNumber, id: info.FileId.Identifier }
    }
}

struct ProtectedFile {
    identity: FileIdentity,
    // On Windows, keep the handle alive for as long as we depend on the ID.
    #[cfg(windows)]
    _file: File,
}

/// A name is used only to find each protected file, never to identify another name for it.
pub(super) struct ProtectedFiles(Vec<ProtectedFile>);

pub(super) struct Candidate {
    file: File,
    #[cfg(windows)]
    identity: FileIdentity,
}

impl Candidate {
    pub(super) fn as_file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub(super) fn hardlink_key(&self, metadata: &fs::Metadata) -> io::Result<Option<FileIdentity>> {
        #[cfg(unix)]
        {
            Ok((metadata.nlink() > 1).then(|| unix_identity(metadata)))
        }
        #[cfg(windows)]
        {
            let _ = metadata; // Stable std metadata does not expose the Windows link count.
            let mut info = FILE_STANDARD_INFO::default();
            // SAFETY: the live file handle and the writable buffer match FileStandardInfo.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    self.file.as_raw_handle(), FileStandardInfo,
                    (&raw mut info).cast(), size_of::<FILE_STANDARD_INFO>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((info.NumberOfLinks > 1).then_some(self.identity))
        }
    }
}

impl ProtectedFiles {
    pub(super) fn load(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> io::Result<Self> {
        let paths = paths.into_iter();
        let mut protected = Vec::with_capacity(paths.size_hint().0);
        for path in paths {
            let path = path.as_ref();
            match protected_file(path) {
                Ok(Some(file)) => protected.push(file),
                // SQLite companions need not exist, and may just have been removed.
                Ok(None) => (),
                Err(error) => {
                    return Err(io::Error::new(error.kind(), format!("{}: {error}", path.display())));
                }
            }
        }
        Ok(Self(protected))
    }

    fn contains(&self, identity: FileIdentity) -> bool {
        self.0.iter().any(|file| file.identity == identity)
    }

    /// Return the same open regular file that was compared, so the writer need not reopen its path.
    pub(super) fn open_candidate(&self, path: &Path) -> io::Result<Option<Candidate>> {
        #[cfg(unix)]
        {
            // Do not open and close a protected inode on Unix: that can drop this process's
            // POSIX locks on the file, including locks held by a live SQLite connection.
            if self.contains(unix_identity(&fs::metadata(path)?)) {
                return Ok(None);
            }
            let file = File::open(path)?;
            Ok((!self.contains(unix_identity(&file.metadata()?))).then_some(Candidate { file }))
        }
        #[cfg(windows)]
        {
            let file = File::open(path)?;
            let identity = windows_identity(&file)?;
            Ok((!self.contains(identity)).then_some(Candidate { file, identity }))
        }
    }

    /// A symlink itself has no protected contents. If it resolves to a known protected file,
    /// omit it too; an unresolvable link can still be stored as a link, without reading its target.
    pub(super) fn matches_symlink_target(&self, path: &Path) -> bool {
        !self.0.is_empty()
            && protected_file(path).is_ok_and(|file| file.is_some_and(|file| self.contains(file.identity)))
    }
}

fn optional_path<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn protected_file(path: &Path) -> io::Result<Option<ProtectedFile>> {
    #[cfg(unix)]
    let Some(metadata) = optional_path(fs::metadata(path))? else { return Ok(None) };
    #[cfg(windows)]
    let Some(file) = optional_path(File::options().access_mode(FILE_READ_ATTRIBUTES).open(path))?
        else { return Ok(None) };
    #[cfg(windows)]
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidData, "not a regular file"));
    }
    #[cfg(unix)]
    let protected = ProtectedFile { identity: unix_identity(&metadata) };
    #[cfg(windows)]
    let protected = ProtectedFile { identity: windows_identity(&file)?, _file: file };
    Ok(Some(protected))
}

#[cfg(windows)]
fn windows_identity(file: &File) -> io::Result<FileIdentity> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the live file handle and the writable buffer match FileIdInfo.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(), FileIdInfo, (&raw mut info).cast(), size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        // The legacy 64-bit index cannot distinguish all ReFS files. If a filesystem cannot
        // supply a full ID, fail rather than guess whether the file should be archived.
        return Err(io::Error::last_os_error());
    }
    Ok(FileIdentity::from(info))
}

#[cfg(unix)]
fn unix_identity(metadata: &fs::Metadata) -> FileIdentity {
    (metadata.dev(), metadata.ino())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_paths_only_omit_missing_files() {
        assert_eq!(optional_path(Ok(42)).unwrap(), Some(42));
        assert_eq!(optional_path::<()>(Err(ErrorKind::NotFound.into())).unwrap(), None);
        let error = optional_path::<()>(Err(ErrorKind::PermissionDenied.into())).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    }

    #[test]
    fn keeps_independent_files_and_skips_protected_identity() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let sentinel = root.join("sentinel.txt");
        let user_dir = root.join("notes");
        let alias_dir = root.join("reference");
        fs::create_dir(&user_dir).unwrap();
        fs::create_dir(&alias_dir).unwrap();
        fs::write(&sentinel, "inert sentinel text").unwrap();
        fs::write(user_dir.join("sentinel.txt"), "ordinary same-named text").unwrap();
        fs::write(user_dir.join("sentinel.txt.notes"), "ordinary near-named text").unwrap();
        fs::hard_link(&sentinel, alias_dir.join("sentinel.txt.notes")).unwrap();
        let ordinary_link = user_dir.join("linked-note.txt");
        fs::hard_link(user_dir.join("sentinel.txt"), &ordinary_link).unwrap();

        let protected = ProtectedFiles::load([sentinel.clone(), root.join("absent.txt")]).unwrap();
        assert!(protected.open_candidate(&sentinel).unwrap().is_none());
        let ordinary_key = |path: &Path| {
            let mut candidate = protected.open_candidate(path).unwrap().expect("independent file");
            let metadata = candidate.as_file_mut().metadata().unwrap();
            candidate.hardlink_key(&metadata).unwrap()
        };
        let key = ordinary_key(&user_dir.join("sentinel.txt")).expect("multiply linked ordinary file");
        assert_eq!(ordinary_key(&ordinary_link), Some(key));
        assert_eq!(ordinary_key(&user_dir.join("sentinel.txt.notes")), None);
        assert!(protected.open_candidate(&alias_dir.join("sentinel.txt.notes")).unwrap().is_none());

        let case_variant = root.join("SENTINEL.TXT");
        match File::create_new(&case_variant) {
            Ok(_) => assert!(protected.open_candidate(&case_variant).unwrap().is_some()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                assert!(protected.open_candidate(&case_variant).unwrap().is_none());
            }
            Err(error) => panic!("could not create the case-variant fixture: {error}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_file_identity_uses_all_file_id_and_volume_bits() {
        let mut base = FILE_ID_INFO { VolumeSerialNumber: 7, ..Default::default() };
        base.FileId.Identifier[0] = 42;
        let mut other_file = base;
        other_file.FileId.Identifier[15] = 1;
        let mut other_volume = base;
        other_volume.VolumeSerialNumber ^= 1 << 63;

        assert_ne!(FileIdentity::from(base), FileIdentity::from(other_file));
        assert_ne!(FileIdentity::from(base), FileIdentity::from(other_volume));
    }

    #[cfg(windows)]
    #[test]
    fn windows_protected_files_and_hardlinks_are_identified_by_file_id() {
        let root = tempfile::tempdir().unwrap();
        let protected_path = root.path().join("protected.txt");
        let protected_alias = root.path().join("protected-alias.txt");
        let ordinary_path = root.path().join("ordinary.txt");
        let ordinary_alias = root.path().join("ordinary-alias.txt");
        let single_path = root.path().join("single.txt");

        fs::write(&protected_path, b"live database").unwrap();
        fs::hard_link(&protected_path, &protected_alias).unwrap();
        fs::write(&ordinary_path, b"user data").unwrap();
        fs::hard_link(&ordinary_path, &ordinary_alias).unwrap();
        fs::write(&single_path, b"single link").unwrap();

        let protected = ProtectedFiles::load([protected_path.clone()]).unwrap();
        assert!(protected.open_candidate(&protected_path).unwrap().is_none());
        assert!(protected.open_candidate(&protected_alias).unwrap().is_none());

        let mut linked = protected.open_candidate(&ordinary_alias).unwrap()
            .expect("an unrelated hard link must remain eligible for the archive");
        let linked_metadata = linked.as_file_mut().metadata().unwrap();
        assert_eq!(
            linked.hardlink_key(&linked_metadata).unwrap(),
            Some(linked.identity),
            "an ordinary file with multiple links must expose its file identity",
        );

        let mut single = protected.open_candidate(&single_path).unwrap()
            .expect("an independent file must remain eligible for the archive");
        let single_metadata = single.as_file_mut().metadata().unwrap();
        assert_eq!(single.hardlink_key(&single_metadata).unwrap(), None);

        let identity = windows_identity(&File::open(&protected_path).unwrap()).unwrap();
        let alias_identity = windows_identity(&File::open(&protected_alias).unwrap()).unwrap();
        let ordinary_identity = windows_identity(&File::open(&ordinary_path).unwrap()).unwrap();
        assert_ne!(identity, FileIdentity::default());
        assert_eq!(identity, alias_identity, "hard links share the same Windows file ID");
        assert_ne!(identity, ordinary_identity, "independent files have different Windows file IDs");
    }

}
