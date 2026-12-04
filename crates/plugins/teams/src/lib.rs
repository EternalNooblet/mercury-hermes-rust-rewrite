//! The stock Teams plugin stores human authorization in the shared Reliquary policy catalog.
use anyhow::{Context, Result, ensure};
use reliquary_governance::{
    MemberId, PolicyCatalog, PolicyChange, PolicyMutation, PolicyRevision, ProfileConfig,
    ProfileId, RequestId, ScopeDefinition, ScopeId, ScopeKind, VerifiedIdentity,
};
use std::{collections::BTreeSet, fs, path::Path};

pub fn load(path: &Path) -> Result<Option<PolicyCatalog>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_file(),
                "The Teams catalog must be a regular file"
            );
            Ok(Some(PolicyCatalog::open(
                path,
                PolicyCatalog::profile_at(path)?,
            )?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Could not open the Teams policy catalog"),
    }
}

/// Provision the local profile once a trusted gateway owner has been verified.
pub fn initialize(
    path: &Path,
    issuer: &str,
    owner: VerifiedIdentity,
    profile: ProfileId,
    general: ScopeId,
) -> Result<PolicyCatalog> {
    let directory = path
        .parent()
        .context("The Teams catalog path needs a parent")?;
    let install = tempfile::tempdir_in(directory)?;
    let staged = install.path().join("governance.sqlite3");
    let policy = PolicyCatalog::create(
        &staged,
        ProfileConfig {
            id: profile,
            owner: MemberId::new(),
            owner_identity: owner,
            trusted_issuers: BTreeSet::from([issuer.to_owned()]),
            teams_enabled: false,
        },
    )?;
    let recovery = policy.trusted_recovery_actor()?;
    policy.apply(
        &recovery,
        &PolicyMutation {
            request_id: RequestId::new(),
            expected_revision: PolicyRevision(0),
            changes: vec![PolicyChange::SetScope {
                scope: general,
                definition: ScopeDefinition {
                    name: "General".to_owned(),
                    kind: ScopeKind::General,
                    rels: BTreeSet::new(),
                },
            }],
        },
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
    }
    ensure!(!path.exists(), "A Teams policy catalog is already present");
    fs::rename(staged, path)?;
    Ok(PolicyCatalog::open(path, profile)?)
}
