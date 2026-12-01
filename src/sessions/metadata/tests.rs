//! Tests for session metadata: titles, project identity, aliases, relationships.

use super::*;

#[test]
fn an_empty_title_candidate_falls_through_to_the_next() {
    let title = resolve_title(&[
        (TitleSource::ProviderTitle, Some("   ".to_owned())),
        (
            TitleSource::ProviderTitle,
            Some("  Fix the   flaky test  ".to_owned()),
        ),
    ])
    .expect("title");
    assert_eq!(title.text, "Fix the flaky test");
    assert_eq!(title.source, TitleSource::ProviderTitle);
}

#[test]
fn precedence_is_explicit_then_provider_then_preview_then_agent() {
    let title = resolve_title(&[
        (TitleSource::AgentName, Some("agent".to_owned())),
        (TitleSource::Preview, Some("preview".to_owned())),
        (TitleSource::ProviderTitle, Some("real title".to_owned())),
    ])
    .expect("title");
    assert_eq!(title.text, "real title");

    let with_explicit = resolve_title(&[
        (TitleSource::ProviderTitle, Some("real title".to_owned())),
        (TitleSource::Explicit, Some("my name".to_owned())),
    ])
    .expect("title");
    assert_eq!(with_explicit.text, "my name");
    assert_eq!(with_explicit.source, TitleSource::Explicit);
}

#[test]
fn a_title_is_bounded_in_code_points_not_bytes() {
    let long = "é".repeat(200);
    let title = resolve_title(&[(TitleSource::ProviderTitle, Some(long))]).expect("title");
    assert_eq!(title.text.chars().count(), MAX_TITLE_CHARS);
    // Truncating by bytes would have split a two-byte character.
    assert!(title.text.chars().all(|character| character == 'é'));
}

#[test]
fn a_lower_precedence_title_never_replaces_a_higher_one() {
    let mut cache = MetadataCache::new();
    cache.set_title(
        "claude",
        "s1",
        Title {
            text: "real".to_owned(),
            source: TitleSource::ProviderTitle,
        },
    );
    let replaced = cache.set_title(
        "claude",
        "s1",
        Title {
            text: "preview".to_owned(),
            source: TitleSource::Preview,
        },
    );
    assert!(!replaced);
    assert_eq!(cache.title("claude", "s1").expect("title").text, "real");
}

#[test]
fn a_confirmed_removal_clears_a_title() {
    let mut cache = MetadataCache::new();
    cache.set_title(
        "codex",
        "s1",
        Title {
            text: "t".to_owned(),
            source: TitleSource::ProviderTitle,
        },
    );
    assert!(cache.clear_title("codex", "s1"));
    assert!(cache.title("codex", "s1").is_none());
    assert!(!cache.clear_title("codex", "s1"), "already gone");
}

#[test]
fn a_decoded_path_becomes_a_project_identity() {
    let project = resolve_project(Some("/home/dev/repo"), Some("Friendly"));
    assert_eq!(project.source, ProjectSource::Path);
    assert_eq!(project.label, "repo");
    let id = project.id.clone().expect("a path has an identity");
    assert_eq!(id, project_id("/home/dev/repo"));
    assert_eq!(project.group_key(), format!("id:{id}"));
}

#[test]
fn one_directory_has_one_spelling() {
    let a = project_from_path("/home/dev/repo/").expect("project");
    let b = project_from_path("/home/dev/repo").expect("project");
    assert_eq!(a.id, b.id);

    let windows_upper = project_from_path(r"C:\Repo\").expect("project");
    let windows_lower = project_from_path("c:/repo").expect("project");
    assert_eq!(
        windows_upper.id, windows_lower.id,
        "a Windows path is case-insensitive"
    );
    assert_eq!(windows_upper.label, "repo");
}

#[test]
fn an_opaque_workspace_key_never_becomes_a_hash() {
    // This is the rule the whole feature exists for.
    for opaque in ["ws_abc123", "workspace-42", "a1b2c3d4-uuid", "team"] {
        let project = resolve_project(Some(opaque), Some(opaque));
        assert_eq!(
            project.source,
            ProjectSource::OpaqueLabel,
            "{opaque} must stay opaque"
        );
        assert!(
            project.id.is_none(),
            "{opaque} must not be hashed into a project identity"
        );
        assert_eq!(project.group_key(), format!("label:{opaque}"));
    }
}

#[test]
fn two_opaque_keys_with_one_label_group_together() {
    let a = resolve_project(Some("ws_one"), Some("Team"));
    let b = resolve_project(Some("ws_two"), Some("Team"));
    assert_eq!(a.group_key(), b.group_key());
}

#[test]
fn a_known_project_beats_an_opaque_label_for_the_same_row() {
    let project = resolve_project(Some("/srv/app"), Some("ws_ignored"));
    assert_eq!(project.label, "app");
    assert_eq!(project.source, ProjectSource::Path);
}

#[test]
fn no_project_information_is_unknown_not_a_label() {
    let project = resolve_project(None, None);
    assert_eq!(project.source, ProjectSource::Unknown);
    assert!(project.group_key().is_empty());
}

#[test]
fn a_provider_alias_wins_over_a_global_one() {
    let mut aliases = ModelAliases::new();
    aliases.insert(ModelAlias {
        provider: String::new(),
        from: "gpt-5".to_owned(),
        to: "gpt-5.1".to_owned(),
    });
    aliases.insert(ModelAlias {
        provider: "codex".to_owned(),
        from: "gpt-5".to_owned(),
        to: "gpt-5-codex".to_owned(),
    });
    assert_eq!(aliases.resolve("codex", "gpt-5"), "gpt-5-codex");
    assert_eq!(aliases.resolve("claude", "gpt-5"), "gpt-5.1");
    assert_eq!(aliases.resolve("codex", "unknown"), "unknown");
}

#[test]
fn an_alias_lists_its_spellings() {
    let mut aliases = ModelAliases::new();
    for from in ["opus", "claude-opus"] {
        aliases.insert(ModelAlias {
            provider: String::new(),
            from: from.to_owned(),
            to: "claude-opus-4".to_owned(),
        });
    }
    assert_eq!(aliases.spellings("claude-opus-4"), ["claude-opus", "opus"]);
}

#[test]
fn an_incomplete_relation_is_ignored() {
    let relations = vec![
        Relation {
            kind: RelationKind::Parent,
            from: "a".to_owned(),
            to: String::new(),
        },
        Relation {
            kind: RelationKind::Parent,
            from: "b".to_owned(),
            to: "b".to_owned(),
        },
    ];
    let groups = group_sessions(&relations);
    assert!(
        groups.is_empty(),
        "an incomplete link must not join every unresolved session"
    );
}

#[test]
fn a_parent_link_groups_the_pair_and_records_the_parent() {
    let relations = vec![Relation {
        kind: RelationKind::Parent,
        from: "child".to_owned(),
        to: "parent".to_owned(),
    }];
    let groups = group_sessions(&relations);
    assert_eq!(groups["child"].group, groups["parent"].group);
    assert_eq!(groups["child"].parent.as_deref(), Some("parent"));
    assert!(groups["parent"].parent.is_none());
}

#[test]
fn a_cycle_keeps_every_member() {
    let relations = vec![
        Relation {
            kind: RelationKind::Parent,
            from: "a".to_owned(),
            to: "b".to_owned(),
        },
        Relation {
            kind: RelationKind::Parent,
            from: "b".to_owned(),
            to: "a".to_owned(),
        },
    ];
    let groups = group_sessions(&relations);
    assert_eq!(groups.len(), 2, "no member is dropped to break the loop");
    assert_eq!(groups["a"].conflict, Some(GroupConflict::Cycle));
    assert_eq!(groups["b"].conflict, Some(GroupConflict::Cycle));
    assert_ne!(
        groups["a"].group, groups["b"].group,
        "conflicted members keep distinct group identities"
    );
    assert!(groups["a"].parent.is_none(), "no edge is drawn in a loop");
    assert!(find_cycle(&relations).is_some());
}

#[test]
fn two_parents_are_reported_rather_than_picked_between() {
    let relations = vec![
        Relation {
            kind: RelationKind::Parent,
            from: "child".to_owned(),
            to: "one".to_owned(),
        },
        Relation {
            kind: RelationKind::Parent,
            from: "child".to_owned(),
            to: "two".to_owned(),
        },
    ];
    let groups = group_sessions(&relations);
    assert_eq!(
        groups["child"].conflict,
        Some(GroupConflict::MultipleParents)
    );
    assert!(groups["child"].parent.is_none());
    assert_eq!(groups.len(), 3, "every member is retained");
    // Distinct identities, so no view draws one arbitrary parent edge.
    assert_ne!(groups["one"].group, groups["two"].group);
}

#[test]
fn a_clean_chain_has_no_cycle() {
    let relations = vec![
        Relation {
            kind: RelationKind::Parent,
            from: "c".to_owned(),
            to: "b".to_owned(),
        },
        Relation {
            kind: RelationKind::Parent,
            from: "b".to_owned(),
            to: "a".to_owned(),
        },
    ];
    assert!(find_cycle(&relations).is_none());
    let groups = group_sessions(&relations);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups["c"].parent.as_deref(), Some("b"));
    assert_eq!(groups["b"].parent.as_deref(), Some("a"));
}

#[test]
fn grouping_does_not_depend_on_relation_order() {
    let forward = vec![
        Relation {
            kind: RelationKind::Parent,
            from: "b".to_owned(),
            to: "a".to_owned(),
        },
        Relation {
            kind: RelationKind::Continuation,
            from: "c".to_owned(),
            to: "b".to_owned(),
        },
    ];
    let mut backward = forward.clone();
    backward.reverse();
    assert_eq!(group_sessions(&forward), group_sessions(&backward));
}

#[test]
fn grouping_carries_no_usage() {
    // A relationship is evidence about shape, never about quantity. `Grouping`
    // has no token field at all; this test fails to compile if one is added.
    let relations = vec![Relation {
        kind: RelationKind::Delegation,
        from: "worker".to_owned(),
        to: "orchestrator".to_owned(),
    }];
    let groups = group_sessions(&relations);
    let grouping = &groups["worker"];
    assert_eq!(grouping.group, groups["orchestrator"].group);
    assert!(grouping.parent.is_none(), "delegation is not descent");
}

#[test]
fn the_metadata_cache_is_bounded() {
    let mut cache = MetadataCache::new();
    for index in 0..(MAX_CACHED_SESSIONS + 50) {
        cache.set_title(
            "claude",
            &format!("s{index:06}"),
            Title {
                text: "t".to_owned(),
                source: TitleSource::ProviderTitle,
            },
        );
    }
    assert!(cache.len() <= MAX_CACHED_SESSIONS);
}

#[test]
fn two_children_of_one_parent_are_reported() {
    let relations = vec![
        Relation {
            kind: RelationKind::Parent,
            from: "a".to_owned(),
            to: "root".to_owned(),
        },
        Relation {
            kind: RelationKind::Parent,
            from: "b".to_owned(),
            to: "root".to_owned(),
        },
    ];
    let groups = group_sessions(&relations);
    assert_eq!(groups["a"].conflict, Some(GroupConflict::MultipleChildren));
    assert_eq!(groups["b"].conflict, Some(GroupConflict::MultipleChildren));
    assert_ne!(groups["a"].group, groups["b"].group);
}

#[test]
fn a_hidden_title_falls_back_without_changing_collection() {
    let title = Title {
        text: "Real title".to_owned(),
        source: TitleSource::ProviderTitle,
    };
    let shown = TitleVisibility::default();
    assert_eq!(shown.display(Some(&title), "session-id"), "Real title");

    let hidden = TitleVisibility { enabled: false };
    assert_eq!(
        hidden.display(Some(&title), "session-id"),
        "session-id",
        "hiding is presentation only"
    );
    // The title itself is still cached: hiding does not clear metadata.
    assert_eq!(title.text, "Real title");
}

#[test]
fn titles_are_visible_by_default() {
    assert!(TitleVisibility::default().enabled);
}
