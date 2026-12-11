use super::*;
use crate::import::preview::tests::profile;

const SKILL: &str = "---\nname: deploy-check\ndescription: Check a deploy before it ships\n---\nRun the checks in references/steps.md.\n";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn import(library: &Library, root: &Path) -> ProfileImportReport {
    let preview = preview_hermes_profile(root).unwrap();
    library.import_hermes_profile(root, &preview).unwrap()
}

/// The persona and note files among `items`; settings have their own tests.
fn labels(items: &[PreviewItem]) -> Vec<&str> {
    let mut labels: Vec<&str> = items
        .iter()
        .filter(|item| matches!(item.kind, PreviewKind::Persona | PreviewKind::Memory))
        .map(|item| item.label.as_str())
        .collect();
    labels.sort_unstable();
    labels
}

#[test]
fn persona_notes_and_skills_arrive_and_skills_wait_for_review() {
    let fixture = profile();
    write(
        &fixture.root.join("skills/ops/deploy-check/SKILL.md"),
        SKILL,
    );
    write(
        &fixture
            .root
            .join("skills/ops/deploy-check/references/steps.md"),
        "1. Build\n2. Smoke test\n",
    );
    let references = fixture.root.join("skills/ops/deploy-check/references");
    write(&references.join("a/b/c/deep.md"), "Four folders down.\n");
    write(
        &references.join("a/b/c/d/deeper.md"),
        "Too deep to carry.\n",
    );
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();

    let first = import(&library, &fixture.root);
    assert_eq!(labels(&first.copied), ["SOUL.md", "memories/MEMORY.md"]);
    assert_eq!(
        fs::read_to_string(library.root().join("SOUL.md")).unwrap(),
        "Be brief.\n"
    );
    assert_eq!(
        fs::read_to_string(library.root().join("memories/MEMORY.md")).unwrap(),
        "Uses tabs.\n"
    );

    let [(item, review)] = first.reviews.as_slice() else {
        panic!("one skill review: {:?}", first.reviews)
    };
    assert_eq!(item.label, "ops/deploy-check");
    assert_eq!(review.skills, ["deploy-check"]);
    let store = Store::new(library.root());
    assert!(
        store.list(true).unwrap().is_empty(),
        "a staged skill is not used before its review is accepted"
    );
    let change = store.review(&review.id).unwrap();
    assert_eq!(change.skills, ["deploy-check"]);

    // A skill Mercury cannot hold as it is stays behind, with the reason.
    let invalid = first
        .pending
        .iter()
        .find(|item| item.label == "writing/release-notes")
        .unwrap();
    assert!(
        invalid.reason.starts_with("Not staged: SKILL.md"),
        "{}",
        invalid.reason
    );

    // Importing again copies nothing twice and reuses the first review.
    let second = import(&library, &fixture.root);
    assert_eq!(labels(&second.copied), labels(&first.copied));
    assert_eq!(second.reviews[0].1.id, review.id);
    assert_eq!(store.reviews().unwrap().len(), 1);

    // Once accepted, the same skill is already there and nothing new is proposed.
    store.resolve(&review.id, &review.revision, true).unwrap();
    let files: Vec<String> = store
        .read_snapshot("deploy-check")
        .unwrap()
        .files
        .into_keys()
        .collect();
    assert_eq!(
        files,
        [
            "SKILL.md",
            "references/a/b/c/deep.md",
            "references/steps.md"
        ]
    );
    let third = import(&library, &fixture.root);
    assert!(third.reviews.is_empty(), "{:?}", third.reviews);
    assert!(
        third
            .copied
            .iter()
            .any(|item| item.label == "ops/deploy-check")
    );
}

#[test]
fn mercury_keeps_its_own_persona_and_notes() {
    let fixture = profile();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    write(&library.root().join("SOUL.md"), "Be thorough.\n");
    write(&library.root().join("memories/MEMORY.md"), "  \n");

    let report = import(&library, &fixture.root);
    let persona = report
        .pending
        .iter()
        .find(|item| item.kind == PreviewKind::Persona)
        .unwrap();
    assert!(
        persona.reason.contains("already has its own SOUL.md"),
        "{}",
        persona.reason
    );
    assert_eq!(
        fs::read_to_string(library.root().join("SOUL.md")).unwrap(),
        "Be thorough.\n"
    );
    assert_eq!(
        labels(&report.copied),
        ["memories/MEMORY.md"],
        "an empty note is filled in"
    );
    assert_eq!(
        fs::read_to_string(library.root().join("memories/MEMORY.md")).unwrap(),
        "Uses tabs.\n"
    );
}

#[test]
fn a_skill_over_sixty_four_files_stays_behind() {
    let fixture = profile();
    write(
        &fixture.root.join("skills/ops/big/SKILL.md"),
        &SKILL.replace("deploy-check", "big"),
    );
    for n in 0..64 {
        write(
            &fixture
                .root
                .join(format!("skills/ops/big/references/{n}.md")),
            "step\n",
        );
    }
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = import(&library, &fixture.root);
    let big = report
        .pending
        .iter()
        .find(|item| item.label == "ops/big")
        .unwrap();
    assert!(big.reason.contains("more than 64 files"), "{}", big.reason);
    assert!(report.reviews.is_empty());
}

#[cfg(unix)]
#[test]
fn an_unreadable_mercury_file_stops_the_import_and_stays_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = profile();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let soul = library.root().join("SOUL.md");
    write(&soul, "Mine.\n");
    fs::set_permissions(&soul, fs::Permissions::from_mode(0o000)).unwrap();
    let preview = preview_hermes_profile(&fixture.root).unwrap();
    let result = library.import_hermes_profile(&fixture.root, &preview);
    fs::set_permissions(&soul, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(format!("{:#}", result.unwrap_err()).contains("SOUL.md"));
    assert_eq!(fs::read_to_string(&soul).unwrap(), "Mine.\n");
}
