use crate::interaction_tests::{click_label, isolated_ui_test};
use crate::*;
use hermes_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};

const SKILL: &str = "---\nname: release-notes\ndescription: House release notes.\n---\nStart with a one-line summary.";

fn propose(app: &Hermes) -> Store {
    let store = Store::new(app.library.as_ref().unwrap().root());
    store.propose(vec![Operation { name: "release-notes".into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: SKILL.into() }] }]).unwrap();
    store
}

fn skills_page() -> Hermes {
    let (mut app, _boot) = Hermes::new();
    app.screen = Screen::Tools;
    app
}

/// Click a control on the Capabilities page and run what it sends.
fn click(app: &mut Hermes, label: &str) {
    for message in click_label(capabilities::view(app), label) { let _ = app.update(message); }
}

fn page_text(app: &Hermes) -> String { crate::interaction_tests::element_texts(capabilities::view(app)).join("\n") }

#[test]
fn a_proposed_skill_is_read_and_approved_on_the_skills_page() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        assert!(page_text(&app).contains("Waiting for your review"));

        click(&mut app, "Review");
        let shown = page_text(&app);
        assert!(shown.contains("New skill") && shown.contains(SKILL), "the whole proposed file is shown before approval:\n{shown}");
        assert!(store.list(false).unwrap().is_empty(), "opening a proposal does not activate it");

        click(&mut app, "Approve");
        assert!(store.reviews().unwrap().is_empty());
        assert_eq!(store.list(false).unwrap().len(), 1, "the approved skill is active");
        let after = page_text(&app);
        assert!(after.contains("Approved release-notes") && !after.contains("Waiting for your review"), "{after}");
    });
}

#[test]
fn a_rejected_proposal_changes_nothing() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        click(&mut app, "Reject");
        assert!(store.reviews().unwrap().is_empty());
        assert!(store.list(false).unwrap().is_empty());
    });
}

#[test]
fn a_proposal_settled_elsewhere_is_not_approved_again() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        // The gateway command line settles it while the page is open.
        let pending = store.reviews().unwrap().remove(0);
        store.resolve(&pending.id, &pending.revision, false).unwrap();

        click(&mut app, "Approve");
        assert!(store.list(false).unwrap().is_empty(), "a rejected proposal stays rejected");
        let shown = page_text(&app);
        assert!(shown.contains("Could not approve release-notes") && !shown.contains("Waiting for your review"), "{shown}");
    });
}
