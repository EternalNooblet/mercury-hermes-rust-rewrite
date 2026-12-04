//! Candidate selection and revision guards for model-assisted consolidation reviews.
use super::{
    CommandRequest, Library, Operation, ProposalOrigin, ProposalSource, ReviewSummary, Skill,
    SkillAction, SkillConflict, SkillSnapshot, Store, curation, pending_skills, summary,
    validate_command_hashes, validate_name,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

impl Store {
    /// Read the target and member files in request order, from one library and policy snapshot.
    pub fn consolidation_inputs(
        &self,
        target: &str,
        members: &[String],
    ) -> Result<Vec<SkillSnapshot>> {
        let selected: Vec<_> = std::iter::once(target)
            .chain(members.iter().map(String::as_str))
            .map(|name| (name, None))
            .collect();
        self.read_library(|library, db| {
            Ok(candidates(library, db, &selected, None)?
                .into_iter()
                .map(|(name, skill, state)| SkillSnapshot {
                    skill: summary(name, skill, Some(&state)),
                    files: skill.files.clone(),
                })
                .collect())
        })
    }

    /// Stage a target edit and any selected archives against the input snapshot.
    pub fn propose_consolidation(
        &self,
        target: &str,
        revisions: &[(String, u64)],
        operations: Vec<Operation>,
        request: Option<(&str, &str)>,
    ) -> Result<ReviewSummary> {
        let command = if let Some((key, fingerprint)) = request {
            validate_command_hashes(key, fingerprint)?;
            Some(CommandRequest {
                key: key.into(),
                fingerprint: fingerprint.into(),
            })
        } else {
            None
        };
        self.propose_review(
            command,
            operations,
            Some(ProposalSource {
                origin: ProposalOrigin::Consolidation,
                session_id: None,
            }),
            Some(Scope {
                target: target.into(),
                revisions: revisions.to_vec(),
            }),
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Scope {
    target: String,
    pub(super) revisions: Vec<(String, u64)>,
}

impl Scope {
    pub(super) fn bind_operations(&self, operations: &mut [Operation]) -> Result<()> {
        let mut target_edits = 0;
        for operation in operations {
            let is_target = operation.name == self.target;
            match (operation.action, is_target) {
                (SkillAction::Edit, true) => target_edits += 1,
                (SkillAction::Archive, false) => (),
                _ => bail!("Consolidation may edit the target and archive selected members"),
            }
            let (_, revision) = self
                .revisions
                .iter()
                .find(|(name, _)| name == &operation.name)
                .context("Consolidation operation references an unselected skill")?;
            operation.expected_revision = Some(*revision);
        }
        ensure!(target_edits == 1, "Consolidation requires one target edit");
        Ok(())
    }

    pub(super) fn check_current(
        &self,
        library: &Library,
        db: &Connection,
        except_review: Option<&str>,
    ) -> Result<()> {
        let selected: Vec<_> = self
            .revisions
            .iter()
            .map(|(name, revision)| (name.as_str(), Some(*revision)))
            .collect();
        candidates(library, Some(db), &selected, except_review)?;
        Ok(())
    }
}

fn candidates<'a, 'b>(
    library: &'a Library,
    db: Option<&Connection>,
    selected: &[(&'b str, Option<u64>)],
    except_review: Option<&str>,
) -> Result<Vec<(&'b str, &'a Skill, curation::State)>> {
    ensure!(
        (2..=8).contains(&selected.len()),
        "Consolidation needs one target and one to seven members"
    );
    let mut distinct = BTreeSet::new();
    for &(name, _) in selected {
        validate_name(name)?;
        ensure!(
            distinct.insert(name),
            "Consolidation selection must be distinct"
        );
    }
    let pending = pending_skills(&library.reviews, except_review);
    let mut states = curation::load_states(db, None)?;
    selected
        .iter()
        .map(|&(name, revision)| {
            let skill = library
                .skills
                .get(name)
                .with_context(|| format!("Managed skill {name} not found"))?;
            if revision.is_some_and(|revision| revision != skill.revision) {
                return Err(SkillConflict::StaleRevision.into());
            }
            if skill.protected {
                return Err(SkillConflict::Protected.into());
            }
            ensure!(!skill.archived, "Managed skill {name} is archived");
            let state = states
                .remove(name)
                .filter(|state| state.origin == ProposalOrigin::AgentAuthored.as_str())
                .with_context(|| {
                    format!("Managed skill {name} must be agent-authored for consolidation")
                })?;
            ensure!(!state.pinned, "Managed skill {name} is pinned");
            ensure!(
                !pending.contains(name),
                "Managed skill {name} has a pending review"
            );
            Ok((name, skill, state))
        })
        .collect()
}
