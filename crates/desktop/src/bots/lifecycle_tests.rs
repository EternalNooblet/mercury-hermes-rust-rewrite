use super::*;

#[test]
fn groups_remain_readable_and_deletable_after_the_last_bot_is_removed() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        let library = app.library.as_ref().unwrap().clone();
        let bots: Vec<_> = ["First", "Second"]
            .into_iter()
            .map(|name| library.create_bot(name, "", "", "").unwrap())
            .collect();
        let group = library
            .create_group(
                "Retained conversation",
                &bots.iter().map(|bot| bot.name.clone()).collect::<Vec<_>>(),
            )
            .unwrap();
        let chat = library.group_chat(&group.id).unwrap();
        {
            let mut session = hermes_engine::Session::open(&chat.directory).unwrap();
            session
                .record_turn(hermes_engine::Turn {
                    context: String::new(),
                    attachments: vec![],
                    prompt: "Keep this discussion".into(),
                    model: "fixture".into(),
                    entries: vec![hermes_engine::Entry::Assistant {
                        continuation: None,
                        text: "Saved discussion".into(),
                        calls: vec![],
                    }],
                    status: hermes_engine::Status::Complete,
                    message_times: vec![],
                })
                .unwrap();
        }
        library.touch_session(&chat.id).unwrap();
        for bot in &bots {
            library.delete_bot(&bot.name).unwrap();
        }
        app.bots.refresh(Some(&library));
        assert!(app.bots.bots.is_empty());
        assert_eq!(app.bots.groups.len(), 1);
        let shown = crate::profiles::tests::text_labels(sidebar(&app));
        assert!(shown.iter().any(|label| label == &group.name), "{shown:?}");
        assert!(!shown.iter().any(|label| label == "No bots yet"));

        let _ = update(&mut app, Action::OpenGroup(group.id.clone()));
        assert_eq!(app.current.as_ref().unwrap().id, chat.id);
        assert_eq!(
            hermes_engine::read_history(&chat.directory).unwrap().turns[0].prompt,
            "Keep this discussion"
        );
        let _ = update(&mut app, Action::DeleteGroup(group.id));
        let _ = update(&mut app, Action::ConfirmDelete);
        let archived = library.session(&chat.id).unwrap();
        assert!(archived.archived && archived.bot.is_none());
        assert!(app.bots.groups.is_empty());
        let shown = crate::profiles::tests::text_labels(sidebar(&app));
        assert!(
            shown.iter().any(|label| label == "No bots yet"),
            "{shown:?}"
        );
    });
}
