//! Persisted curator policy and deterministic managed-skill transitions.
use super::provenance::{ProposalOrigin, RevisionEvent, record_revision};
use super::{
    DOCUMENT, Library, Operation, SkillAction, SkillConflict, SkillSummary, Store, apply,
    next_revision, summary, validate_name,
};
use crate::db;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

const DAY_MS: i64 = 86_400_000;
const MAX_TRANSITIONS: usize = 32;
const PASS_BUSY_TIMEOUT: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CuratorPolicy {
    pub idle_seconds: u64,
    pub interval_seconds: u64,
    pub stale_days: u64,
    pub archive_days: u64,
}

impl Default for CuratorPolicy {
    fn default() -> Self {
        Self {
            idle_seconds: 7_200,
            interval_seconds: 604_800,
            stale_days: 14,
            archive_days: 30,
        }
    }
}

impl CuratorPolicy {
    fn validate(self) -> Result<()> {
        ensure!(
            (1..=30 * 86_400).contains(&self.idle_seconds),
            "Skill curator idle interval must be 1 second to 30 days"
        );
        ensure!(
            (1..=365 * 86_400).contains(&self.interval_seconds),
            "Skill curator cadence must be 1 second to 365 days"
        );
        ensure!(
            (1..=3_650).contains(&self.stale_days)
                && (self.stale_days..=3_650).contains(&self.archive_days),
            "Skill curator age thresholds must be ordered and within 1 to 3650 days"
        );
        Ok(())
    }

    fn next_after(self, now_ms: i64) -> i64 {
        now_ms.saturating_add((self.interval_seconds as i64).saturating_mul(1_000))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CuratorStatus {
    pub paused: bool,
    pub policy: CuratorPolicy,
    pub next_run_ms: i64,
    pub last_run_ms: Option<i64>,
    pub last_marked_stale: usize,
    pub last_archived: usize,
}

impl CuratorStatus {
    fn initial(now_ms: i64) -> Self {
        let policy = CuratorPolicy::default();
        Self {
            paused: false,
            policy,
            next_run_ms: policy.next_after(now_ms),
            last_run_ms: None,
            last_marked_stale: 0,
            last_archived: 0,
        }
    }
}

pub(super) struct State {
    pub(super) origin: String,
    pub(super) pinned: bool,
    content_changed_ms: Option<i64>,
    stale_since_ms: Option<i64>,
    last_used_ms: Option<i64>,
}

impl State {
    pub(super) fn is_stale(&self) -> bool {
        self.stale_since_ms
            .is_some_and(|stale_ms| self.last_used_ms.is_none_or(|used_ms| used_ms < stale_ms))
    }

    fn latest_activity(&self) -> Option<i64> {
        self.content_changed_ms.max(self.last_used_ms)
    }
}

pub(super) fn load_states(
    db: Option<&Connection>,
    name: Option<&str>,
) -> Result<BTreeMap<String, State>> {
    let Some(db) = db else {
        return Ok(BTreeMap::new());
    };
    let mut query = db.prepare(
        "SELECT name, origin, pinned, content_changed_ms, stale_since_ms,
            (SELECT last_used_ms FROM skill_usage WHERE source = 'managed' AND id = c.name
             ORDER BY last_used_ms DESC LIMIT 1)
         FROM skill_curation AS c WHERE ?1 IS NULL OR name = ?1",
    )?;
    Ok(query
        .query_map([name], |row| {
            Ok((
                row.get(0)?,
                State {
                    origin: row.get(1)?,
                    pinned: row.get(2)?,
                    content_changed_ms: row.get(3)?,
                    stale_since_ms: row.get(4)?,
                    last_used_ms: row.get(5)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn touch(
    db: &Transaction<'_>,
    name: &str,
    origin: &str,
    creating: bool,
    now_ms: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO skill_curation (name, origin, content_changed_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT (name) DO UPDATE SET
            content_changed_ms = excluded.content_changed_ms, stale_since_ms = NULL",
        params![name, if creating { origin } else { "unknown" }, now_ms],
    )?;
    Ok(())
}

impl Store {
    pub fn curator_status(&self, now_ms: i64) -> Result<CuratorStatus> {
        let mut db = db::open(&self.root)?;
        if let Some(status) = read_status(&db)? {
            return Ok(status);
        }
        let change = db::writing(&mut db)?;
        let status = get_or_initialize(&change, now_ms)?;
        change.commit()?;
        Ok(status)
    }

    pub fn configure_curator(&self, policy: CuratorPolicy, now_ms: i64) -> Result<CuratorStatus> {
        policy.validate()?;
        let mut db = db::open(&self.root)?;
        let change = db::writing(&mut db)?;
        let mut status = get_or_initialize(&change, now_ms)?;
        if status.policy.interval_seconds != policy.interval_seconds {
            status.next_run_ms = policy.next_after(status.last_run_ms.unwrap_or(now_ms));
        }
        status.policy = policy;
        write_status(&change, &status)?;
        change.commit()?;
        Ok(status)
    }

    pub fn pause_curator(&self, paused: bool, now_ms: i64) -> Result<CuratorStatus> {
        let mut db = db::open(&self.root)?;
        let change = db::writing(&mut db)?;
        let mut status = get_or_initialize(&change, now_ms)?;
        status.paused = paused;
        write_status(&change, &status)?;
        change.commit()?;
        Ok(status)
    }

    /// Run a due pass with no foreground admission to wait for.
    pub fn curate_due(&self, now_ms: i64) -> Result<CuratorStatus> {
        self.curate_if_idle(now_ms, u64::MAX)
    }

    /// The caller holds the foreground admission reservation until this returns. Recheck the
    /// persisted policy in the same transaction as the resulting revisions.
    pub fn curate_if_idle(&self, now_ms: i64, idle_seconds: u64) -> Result<CuratorStatus> {
        let mut db = db::open(&self.root)?;
        db.busy_timeout(PASS_BUSY_TIMEOUT)?;
        let change = db::writing(&mut db)?;
        let mut status = get_or_initialize(&change, now_ms)?;
        if status.paused || status.next_run_ms > now_ms || status.policy.idle_seconds > idle_seconds
        {
            change.commit()?;
            return Ok(status);
        }
        let document = db::read_document_in(&change, DOCUMENT)?;
        let mut library = Library::from_document(document.as_ref())?;
        let (marked_stale, archived) = run_pass(&change, &mut library, status.policy, now_ms)?;
        if marked_stale != 0 || archived != 0 {
            db::write_document_in(
                &change,
                DOCUMENT,
                document.as_ref(),
                &library.into_document()?,
            )?;
        }
        status.last_run_ms = Some(now_ms);
        status.next_run_ms = status.policy.next_after(now_ms);
        status.last_marked_stale = marked_stale;
        status.last_archived = archived;
        write_status(&change, &status)?;
        change.commit()?;
        Ok(status)
    }

    pub fn set_pinned(
        &self,
        name: &str,
        expected_revision: u64,
        pinned: bool,
    ) -> Result<SkillSummary> {
        validate_name(name)?;
        db::edit_document(&self.root, DOCUMENT, |change, document| {
            let mut library = Library::from_document(document)?;
            let skill = library
                .skills
                .get_mut(name)
                .context("Managed skill not found")?;
            if skill.revision != expected_revision {
                return Err(SkillConflict::StaleRevision.into());
            }
            let states = load_states(Some(change), Some(name))?;
            if states.get(name).is_some_and(|state| state.pinned) != pinned {
                skill.revision = next_revision(skill.revision)?;
                change.execute(
                    "INSERT INTO skill_curation (name, origin, pinned) VALUES (?1, 'unknown', ?2)
                     ON CONFLICT (name) DO UPDATE SET pinned = excluded.pinned",
                    params![name, pinned],
                )?;
                record_revision(
                    change,
                    name,
                    Some(expected_revision),
                    skill.revision,
                    RevisionEvent::operator(
                        if pinned { "pin" } else { "unpin" },
                        chrono::Utc::now().timestamp_millis(),
                    ),
                )?;
            }
            let mut result = summary(name, skill, states.get(name));
            result.pinned = pinned;
            Ok((library.into_document()?, result))
        })
    }

    pub fn restore_archived(
        &self,
        name: &str,
        expected_revision: u64,
        now_ms: i64,
    ) -> Result<SkillSummary> {
        validate_name(name)?;
        db::edit_document(&self.root, DOCUMENT, |change, document| {
            let mut library = Library::from_document(document)?;
            apply(
                &mut library.skills,
                &[Operation {
                    name: name.to_owned(),
                    action: SkillAction::Restore,
                    expected_revision: Some(expected_revision),
                    files: Vec::new(),
                }],
            )?;
            let skill = &library.skills[name];
            record_revision(
                change,
                name,
                Some(expected_revision),
                skill.revision,
                RevisionEvent::operator("restore", now_ms),
            )?;
            touch(change, name, "operator", false, now_ms)?;
            let states = load_states(Some(change), Some(name))?;
            let result = summary(name, skill, states.get(name));
            Ok((library.into_document()?, result))
        })
    }
}

fn run_pass(
    change: &Transaction<'_>,
    library: &mut Library,
    policy: CuratorPolicy,
    now_ms: i64,
) -> Result<(usize, usize)> {
    let stale_before = now_ms.saturating_sub((policy.stale_days as i64).saturating_mul(DAY_MS));
    let archive_before = now_ms.saturating_sub((policy.archive_days as i64).saturating_mul(DAY_MS));
    let pending: BTreeSet<_> = library
        .reviews
        .values()
        .filter(|review| review.review.status == super::ReviewStatus::Pending)
        .flat_map(|review| review.review.skills.iter().map(String::as_str))
        .collect();
    let states = load_states(Some(change), None)?;
    let mut marked_stale = 0;
    let mut archived = 0;
    // The library already bounds the number of stored targets. Its name order and the write cap
    // make a pass deterministic. A stale target must wait for a later pass before it can archive.
    for (name, skill) in &mut library.skills {
        if marked_stale + archived == MAX_TRANSITIONS {
            break;
        }
        let Some(state) = states.get(name) else {
            continue;
        };
        if state.origin != ProposalOrigin::AgentAuthored.as_str()
            || skill.archived
            || skill.protected
            || state.pinned
            || pending.contains(name.as_str())
        {
            continue;
        }
        let Some(anchor) = state.latest_activity() else {
            continue;
        };
        let (action, reason) = if state.is_stale() && anchor <= archive_before {
            skill.archived = true;
            archived += 1;
            ("archive", "archive_age_reached")
        } else if !state.is_stale() && anchor <= stale_before {
            change.execute(
                "UPDATE skill_curation SET stale_since_ms = ?1 WHERE name = ?2",
                params![now_ms, name],
            )?;
            marked_stale += 1;
            ("mark_stale", "stale_age_reached")
        } else {
            continue;
        };
        let preceding = skill.revision;
        skill.revision = next_revision(preceding)?;
        record_revision(
            change,
            name,
            Some(preceding),
            skill.revision,
            RevisionEvent::curator(action, reason, now_ms),
        )?;
    }
    Ok((marked_stale, archived))
}

fn read_status(db: &Connection) -> Result<Option<CuratorStatus>> {
    Ok(db
        .query_row(
            "SELECT paused, idle_seconds, interval_seconds, stale_days, archive_days,
            next_run_ms, last_run_ms, last_marked_stale, last_archived
         FROM skill_curator WHERE singleton = 1",
            [],
            |row| {
                Ok(CuratorStatus {
                    paused: row.get(0)?,
                    policy: CuratorPolicy {
                        idle_seconds: row.get::<_, u32>(1)?.into(),
                        interval_seconds: row.get::<_, u32>(2)?.into(),
                        stale_days: row.get::<_, u32>(3)?.into(),
                        archive_days: row.get::<_, u32>(4)?.into(),
                    },
                    next_run_ms: row.get(5)?,
                    last_run_ms: row.get(6)?,
                    last_marked_stale: row.get::<_, u32>(7)? as usize,
                    last_archived: row.get::<_, u32>(8)? as usize,
                })
            },
        )
        .optional()?)
}

fn get_or_initialize(change: &Transaction<'_>, now_ms: i64) -> Result<CuratorStatus> {
    if let Some(status) = read_status(change)? {
        return Ok(status);
    }
    let status = CuratorStatus::initial(now_ms);
    write_status(change, &status)?;
    Ok(status)
}

fn write_status(change: &Transaction<'_>, status: &CuratorStatus) -> Result<()> {
    let policy = status.policy;
    change.execute(
        "INSERT INTO skill_curator
         (singleton, paused, idle_seconds, interval_seconds, stale_days, archive_days, next_run_ms,
            last_run_ms, last_marked_stale, last_archived)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (singleton) DO UPDATE SET paused = excluded.paused,
            idle_seconds = excluded.idle_seconds, interval_seconds = excluded.interval_seconds,
            stale_days = excluded.stale_days, archive_days = excluded.archive_days,
            next_run_ms = excluded.next_run_ms, last_run_ms = excluded.last_run_ms,
            last_marked_stale = excluded.last_marked_stale, last_archived = excluded.last_archived",
        params![
            status.paused,
            policy.idle_seconds as i64,
            policy.interval_seconds as i64,
            policy.stale_days as i64,
            policy.archive_days as i64,
            status.next_run_ms,
            status.last_run_ms,
            status.last_marked_stale as i64,
            status.last_archived as i64,
        ],
    )?;
    Ok(())
}
