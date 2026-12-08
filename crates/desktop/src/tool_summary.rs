//! A turn's tool activity as one line (the official Hermes chat's "✓ Read 48 new emails · 36s ⌄"):
//! consecutive tool calls fold into a summary pill that opens the per-call rows underneath. A run
//! with a failed or refused call opens on its own, so a problem is never hidden behind the fold.
use super::{Element, Message, ui};
use crate::appearance::text;
use hermes_engine::{Entry, Status, Turn};
use iced::{Alignment, Border, Color, Fill, widget::{button, row}};
use ui::icon;

/// Where the run of consecutive tool calls holding `index` starts.
pub(super) fn run_start(entries: &[Entry], index: usize) -> usize {
    (0..index).rev().take_while(|&i| matches!(entries[i], Entry::Tool { .. })).last().unwrap_or(index)
}

/// The tool calls of the run that starts at `start`.
fn run(entries: &[Entry], start: usize) -> &[Entry] {
    let len = entries[start..].iter().take_while(|entry| matches!(entry, Entry::Tool { .. })).count();
    &entries[start..start + len]
}

fn failed(result: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(result).ok().is_some_and(|value| value.get("error").is_some())
}

/// What a run says about itself: its calls, how many failed or were refused, and whether the turn
/// is still inside it.
pub(super) struct Run<'a> {
    names: Vec<&'a str>,
    failed: usize,
    refused: usize,
    running: bool,
}

impl<'a> Run<'a> {
    pub(super) fn of(turn: &'a Turn, start: usize) -> Self {
        let calls = run(&turn.entries, start);
        let mut names = Vec::new();
        let (mut failed_calls, mut refused) = (0, 0);
        for entry in calls {
            if let Entry::Tool { name, approved, result, .. } = entry {
                names.push(name.as_str());
                if !approved { refused += 1 } else if failed(result) { failed_calls += 1 }
            }
        }
        let running = turn.status == Status::Running && start + calls.len() == turn.entries.len();
        Self { names, failed: failed_calls, refused, running }
    }

    /// A run with a failed or refused call shows its rows without being asked.
    pub(super) fn opens_itself(&self) -> bool { self.failed > 0 || self.refused > 0 }

    pub(super) fn label(&self, tool_label: fn(&str) -> &str) -> String {
        let first = self.names.first().map_or("", |name| tool_label(name));
        let mut label = match self.names.len() {
            0 | 1 => first.to_owned(),
            n => format!("{first} and {} more step{}", n - 1, if n == 2 { "" } else { "s" }),
        };
        if self.running && let Some(last) = self.names.last() { label = format!("Running {}…", tool_label(last)); }
        if self.failed > 0 { label.push_str(&format!(" · {} failed", self.failed)); }
        if self.refused > 0 { label.push_str(&format!(" · {} not run", self.refused)); }
        label
    }

    fn glyph(&self) -> &'static str {
        if self.running { "loading" } else if self.failed > 0 { "warning" } else if self.refused > 0 { "close" } else { "check" }
    }
}

/// The summary pill for a run; pressing it opens or folds the run's rows.
pub(super) fn pill<'a>(run: &Run<'_>, label: String, open: bool, toggle: Message, p: ui::Palette) -> Element<'a, Message> {
    let tone = if run.failed > 0 { p.accent } else { p.muted };
    button(row![icon(run.glyph(), 12, tone), text(label).size(12).color(p.muted).width(Fill),
        icon(if open { "chevron-up" } else { "chevron-down" }, 11, p.muted)].spacing(8).align_y(Alignment::Center))
        .on_press(toggle).padding([7, 12]).width(Fill)
        .style(move |_, status| button::Style {
            background: Some(Color { a: if matches!(status, button::Status::Hovered) { 0.06 } else { 0.03 }, ..p.foreground }.into()),
            text_color: p.muted,
            border: Border { radius: 8.0.into(), width: 1.0, color: Color { a: 0.08, ..p.foreground } },
            ..Default::default()
        }).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, approved: bool, result: &str) -> Entry {
        Entry::Tool { id: name.into(), name: name.into(), approved, result: result.into(), content: None }
    }

    fn turn(entries: Vec<Entry>, status: Status) -> Turn {
        Turn { attachments: vec![], prompt: "p".into(), context: String::new(), model: "m".into(), entries, status }
    }

    fn label(name: &str) -> &str { if name == "get_current_time" { "Read system clock" } else { name } }

    #[test]
    fn consecutive_calls_fold_into_one_run_and_an_answer_ends_it() {
        let entries = vec![
            Entry::Assistant { text: "a".into(), calls: vec![], continuation: None },
            tool("get_current_time", true, "{}"), tool("read_file", true, "x"), tool("search_files", true, "y"),
            Entry::Assistant { text: "b".into(), calls: vec![], continuation: None },
            tool("write_file", true, "z"),
        ];
        assert_eq!([1, 2, 3].map(|i| run_start(&entries, i)), [1, 1, 1]);
        assert_eq!(run_start(&entries, 5), 5, "a reply between calls starts a new run");
        let done = turn(entries, Status::Complete);
        let first = Run::of(&done, 1);
        assert_eq!(first.label(label), "Read system clock and 2 more steps");
        assert!(!first.opens_itself());
        assert_eq!(Run::of(&done, 5).label(label), "write_file");
    }

    #[test]
    fn a_failed_or_refused_call_is_named_and_opens_its_run() {
        let done = turn(vec![tool("read_file", true, r#"{"error":"missing"}"#), tool("write_file", false, "")], Status::Complete);
        let run = Run::of(&done, 0);
        assert_eq!(run.label(label), "read_file and 1 more step · 1 failed · 1 not run");
        assert!(run.opens_itself());
    }

    #[test]
    fn the_last_run_of_a_running_turn_names_the_call_in_progress() {
        let live = turn(vec![tool("get_current_time", true, "{}"), tool("read_file", true, "x")], Status::Running);
        assert_eq!(Run::of(&live, 0).label(label), "Running read_file…");
        let done = turn(vec![tool("get_current_time", true, "{}")], Status::Complete);
        assert_eq!(Run::of(&done, 0).label(label), "Read system clock");
    }
}
