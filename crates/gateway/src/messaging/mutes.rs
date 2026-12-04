//! Per-chat `/mute`: while a chat is muted, intake refuses a person's ordinary messages there,
//! so they start no turn, spend no tokens and get no reply. Commands, controls and wakes pierce
//! it, so a second `/mute` (and every other command) keeps working. A message is judged when it
//! arrives, so a message sent before `/mute` still runs. A mute survives gateway restarts.

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{InvocationOutcome, Room, store::Route};
use anyhow::Result;

pub(super) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS messaging_route_mutes (
    connection TEXT NOT NULL, room TEXT NOT NULL, until INTEGER,
    PRIMARY KEY(connection,room)
);
";

/// The longest timed mute; a longer one is almost certainly a typo, and `/mute` is indefinite.
const MAX_SECONDS: u64 = 365 * 86_400;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MuteChange {
    /// A bare `/mute`: unmute a muted chat, otherwise mute it until the next `/mute`.
    Toggle,
    /// `/mute on`: mute until the next `/mute`, even when already muted.
    Indefinite,
    /// `/mute 30m`: mute for this long, replacing any current mute.
    For { seconds: u64 },
    /// An argument that is not a duration; the chat is left as it is.
    Usage,
}

impl MuteChange {
    /// Parse a `/mute` argument: empty toggles, `on` is indefinite, and a bare number is minutes
    /// or takes an `m`, `h` or `d` unit (`30m`, `2 hours`, `1d`).
    pub fn parse(argument: &str) -> Self {
        let argument = argument.trim().to_ascii_lowercase();
        match argument.as_str() {
            "" => return Self::Toggle,
            "on" => return Self::Indefinite,
            _ => {}
        }
        let digits = argument.find(|c: char| !c.is_ascii_digit()).unwrap_or(argument.len());
        let (number, unit) = argument.split_at(digits);
        let unit = match unit.trim() {
            "" | "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "d" | "day" | "days" => 86_400,
            _ => return Self::Usage,
        };
        match number.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)) {
            Some(seconds) if (1..=MAX_SECONDS).contains(&seconds) => Self::For { seconds },
            _ => Self::Usage,
        }
    }
}

fn room_key(room: &Room) -> Result<String> {
    Ok(serde_json::to_string(room)?)
}

/// The end of the chat's mute at `at`: `Some(None)` is indefinite, `None` is not muted.
fn live(tx: &rusqlite::Connection, connection: &str, room: &Room, at: i64) -> Result<Option<Option<i64>>> {
    let until = tx
        .query_row(
            "SELECT until FROM messaging_route_mutes WHERE connection=?1 AND room=?2",
            params![connection, room_key(room)?],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?;
    Ok(until.filter(|until| until.is_none_or(|end| at < end)))
}

pub(super) fn muted(tx: &rusqlite::Connection, connection: &str, room: &Room, at: i64) -> Result<bool> {
    Ok(live(tx, connection, room, at)?.is_some())
}

pub(super) fn change(tx: &rusqlite::Connection, route: &Route, change: MuteChange, at: i64) -> Result<InvocationOutcome> {
    let until = match change {
        MuteChange::Usage => return Ok(InvocationOutcome::MuteUsage),
        MuteChange::Toggle if live(tx, &route.connection, &route.room, at)?.is_some() => {
            tx.execute(
                "DELETE FROM messaging_route_mutes WHERE connection=?1 AND room=?2",
                params![route.connection, room_key(&route.room)?],
            )?;
            return Ok(InvocationOutcome::Unmuted);
        }
        MuteChange::Toggle | MuteChange::Indefinite => None,
        MuteChange::For { seconds } if (1..=MAX_SECONDS).contains(&seconds) => {
            Some(at.saturating_add((seconds * 1_000) as i64))
        }
        MuteChange::For { .. } => return Ok(InvocationOutcome::MuteUsage),
    };
    tx.execute(
        "INSERT INTO messaging_route_mutes(connection,room,until) VALUES (?1,?2,?3)
         ON CONFLICT(connection,room) DO UPDATE SET until=excluded.until",
        params![route.connection, room_key(&route.room)?, until],
    )?;
    Ok(InvocationOutcome::Muted { until_ms: until })
}

#[cfg(test)]
mod tests {
    use super::MuteChange;

    #[test]
    fn a_mute_argument_reads_as_a_toggle_an_indefinite_mute_or_a_duration() {
        assert_eq!(MuteChange::parse(""), MuteChange::Toggle);
        assert_eq!(MuteChange::parse(" ON "), MuteChange::Indefinite);
        assert_eq!(MuteChange::parse("30"), MuteChange::For { seconds: 1_800 });
        assert_eq!(MuteChange::parse("30m"), MuteChange::For { seconds: 1_800 });
        assert_eq!(MuteChange::parse("2 hours"), MuteChange::For { seconds: 7_200 });
        assert_eq!(MuteChange::parse("1d"), MuteChange::For { seconds: 86_400 });
        for bad in ["0", "soon", "5y", "-3m", "9999999999999999999d", "400d"] {
            assert_eq!(MuteChange::parse(bad), MuteChange::Usage, "{bad}");
        }
    }
}
