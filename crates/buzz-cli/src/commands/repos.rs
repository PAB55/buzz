use buzz_core::{
    git_perms::{parse_protection_tag, parse_protection_tags, RefPattern},
    kind::KIND_GIT_REPO_ANNOUNCEMENT,
};
use nostr::{Event, EventBuilder, Tag, Timestamp};

use crate::client::{normalize_write_response, BuzzClient};
use crate::error::CliError;
use crate::validate::{parse_uuid, validate_repo_id};

fn parse_events(json: &str) -> Result<Vec<Event>, CliError> {
    serde_json::from_str(json)
        .map_err(|error| CliError::Other(format!("failed to parse relay response: {error}")))
}

async fn fetch_own_repo_announcement(
    client: &BuzzClient,
    repo_id: &str,
) -> Result<Option<Event>, CliError> {
    let filter = serde_json::json!({
        "kinds": [KIND_GIT_REPO_ANNOUNCEMENT],
        "authors": [client.keys().public_key().to_hex()],
        "#d": [repo_id],
        "limit": 1,
    });
    let raw = client.query(&filter).await?;
    let mut events = parse_events(&raw)?;
    events.sort_by_key(|event| std::cmp::Reverse(event.created_at));
    Ok(events.into_iter().next())
}

fn repo_id_from_event(event: &Event) -> Result<&str, CliError> {
    event
        .tags
        .iter()
        .find_map(|tag| {
            let values = tag.as_slice();
            (values.first().map(String::as_str) == Some("d"))
                .then(|| values.get(1).map(String::as_str))
                .flatten()
        })
        .ok_or_else(|| CliError::Other("repository announcement is missing its d tag".into()))
}

fn tag_error(error: impl std::fmt::Display) -> CliError {
    CliError::Other(format!("failed to build protection tag: {error}"))
}

fn protection_pattern(tag: &Tag) -> Option<&str> {
    let values = tag.as_slice();
    (values.first().map(String::as_str) == Some("buzz-protect"))
        .then(|| values.get(1).map(String::as_str))
        .flatten()
}

fn has_tag_name(tag: &Tag, name: &str) -> bool {
    tag.as_slice().first().map(String::as_str) == Some(name)
}

fn build_protection_tag(
    ref_pattern: &str,
    push_role: Option<&str>,
    no_force_push: bool,
    no_delete: bool,
    require_patch: bool,
) -> Result<Tag, CliError> {
    let mut values = vec!["buzz-protect".to_string(), ref_pattern.to_string()];
    if let Some(role) = push_role {
        values.push(format!("push:{role}"));
    }
    if no_force_push {
        values.push("no-force-push".into());
    }
    if no_delete {
        values.push("no-delete".into());
    }
    if require_patch {
        values.push("require-patch".into());
    }
    let rule_values: Vec<&str> = values[1..].iter().map(String::as_str).collect();
    parse_protection_tag(&rule_values)
        .map_err(|error| CliError::Usage(format!("invalid protection rule: {error}")))?;
    Tag::parse(values).map_err(tag_error)
}

enum ProtectionChange {
    Set(Box<Tag>),
    Remove(String),
}

enum BindingChange {
    Bind { channel: uuid::Uuid, replace: bool },
    Unbind,
}

fn repo_binding(event: &Event) -> Result<Option<uuid::Uuid>, CliError> {
    let bindings: Vec<&Tag> = event
        .tags
        .iter()
        .filter(|tag| has_tag_name(tag, "buzz-channel"))
        .collect();
    if bindings.len() > 1 {
        return Err(CliError::Other(
            "repository has ambiguous duplicate buzz-channel tags; refusing update".into(),
        ));
    }
    let Some(tag) = bindings.first() else {
        return Ok(None);
    };
    let values = tag.as_slice();
    if values.len() != 2 {
        return Err(CliError::Other(
            "repository has a malformed buzz-channel tag; refusing update".into(),
        ));
    }
    parse_uuid(&values[1]).map(Some).map_err(|_| {
        CliError::Other("repository has a malformed buzz-channel UUID; refusing update".into())
    })
}

fn next_repo_builder(existing: &Event, tags: Vec<Tag>) -> Result<EventBuilder, CliError> {
    let repo_id = repo_id_from_event(existing)?;
    let next_created_at = existing
        .created_at
        .as_secs()
        .checked_add(1)
        .ok_or_else(|| CliError::Other("repository timestamp cannot be advanced".into()))?;
    buzz_sdk::build_repo_announcement_with_tags(repo_id, &existing.content, tags)
        .map_err(|error| CliError::Other(format!("failed to build repository update: {error}")))
        .map(|builder| builder.custom_created_at(Timestamp::from(next_created_at)))
}

fn build_binding_update(
    existing: &Event,
    change: BindingChange,
) -> Result<Option<EventBuilder>, CliError> {
    let current = repo_binding(existing)?;
    let replacement = match change {
        BindingChange::Bind { channel, replace } => match current {
            Some(bound) if bound == channel => return Ok(None),
            Some(bound) if !replace => {
                return Err(CliError::Conflict(format!(
                    "repository is already bound to {bound}; pass --replace to move it"
                )))
            }
            _ => Some(channel),
        },
        BindingChange::Unbind => {
            if current.is_none() {
                return Err(CliError::NotFound(
                    "repository has no buzz-channel binding".into(),
                ));
            }
            None
        }
    };
    let mut tags: Vec<Tag> = existing
        .tags
        .iter()
        .filter(|tag| !has_tag_name(tag, "auth") && !has_tag_name(tag, "buzz-channel"))
        .cloned()
        .collect();
    if let Some(channel) = replacement {
        tags.push(
            Tag::parse(["buzz-channel", &channel.to_string()]).map_err(|error| {
                CliError::Other(format!("failed to build channel tag: {error}"))
            })?,
        );
    }
    next_repo_builder(existing, tags).map(Some)
}

fn build_create_repo_announcement(
    repo_id: &str,
    name: Option<&str>,
    description: Option<&str>,
    clone_urls: &[&str],
    web_url: Option<&str>,
    relays: &[&str],
    channel: Option<&str>,
) -> Result<EventBuilder, CliError> {
    let mut builder =
        buzz_sdk::build_repo_announcement(repo_id, name, description, clone_urls, web_url, relays)
            .map_err(|e| CliError::Other(format!("build_repo_announcement failed: {e}")))?;
    if let Some(channel) = channel {
        let channel = parse_uuid(channel)?;
        builder = builder.tag(
            Tag::parse(["buzz-channel", &channel.to_string()]).map_err(|error| {
                CliError::Other(format!("failed to build channel tag: {error}"))
            })?,
        );
    }
    Ok(builder)
}

fn build_updated_repo_announcement(
    existing: &Event,
    change: ProtectionChange,
) -> Result<EventBuilder, CliError> {
    let repo_id = repo_id_from_event(existing)?;
    let (pattern, replacement) = match change {
        ProtectionChange::Set(tag) => {
            let pattern = protection_pattern(&tag)
                .ok_or_else(|| CliError::Other("replacement is not a protection tag".into()))?
                .to_string();
            (pattern, Some(*tag))
        }
        ProtectionChange::Remove(pattern) => {
            RefPattern::parse(&pattern)
                .map_err(|error| CliError::Usage(format!("invalid ref pattern: {error}")))?;
            (pattern, None)
        }
    };

    let mut tags: Vec<Tag> = existing
        .tags
        .iter()
        .filter(|tag| {
            !has_tag_name(tag, "auth") && protection_pattern(tag) != Some(pattern.as_str())
        })
        .cloned()
        .collect();
    if let Some(tag) = replacement {
        tags.push(tag);
    }

    let raw_tags: Vec<Vec<String>> = tags.iter().map(|tag| tag.as_slice().to_vec()).collect();
    parse_protection_tags(&raw_tags).map_err(|error| {
        CliError::Other(format!(
            "repository contains invalid protection rules; refusing update: {error}"
        ))
    })?;

    // Advance only the observed head. Using wall-clock time here would let a
    // delayed writer leapfrog an intervening update and silently erase metadata.
    let next_created_at = existing
        .created_at
        .as_secs()
        .checked_add(1)
        .ok_or_else(|| CliError::Other("repository timestamp cannot be advanced".into()))?;
    buzz_sdk::build_repo_announcement_with_tags(repo_id, &existing.content, tags)
        .map_err(|error| CliError::Other(format!("failed to build repository update: {error}")))
        .map(|builder| builder.custom_created_at(Timestamp::from(next_created_at)))
}

fn protection_rules_json(event: &Event) -> Result<serde_json::Value, CliError> {
    let raw_tags: Vec<Vec<String>> = event
        .tags
        .iter()
        .map(|tag| tag.as_slice().to_vec())
        .collect();
    let (unknown_rules, validation_error) = match parse_protection_tags(&raw_tags) {
        Ok(parsed) => (parsed.unknown_rules, None),
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    let protections: Vec<serde_json::Value> = event
        .tags
        .iter()
        .filter_map(|tag| {
            let values = tag.as_slice();
            (values.first().map(String::as_str) == Some("buzz-protect")).then(|| {
                serde_json::json!({
                    "ref": values.get(1).map(String::as_str).unwrap_or(""),
                    "rules": values.get(2..).unwrap_or_default(),
                })
            })
        })
        .collect();

    Ok(serde_json::json!({
        "repo_id": repo_id_from_event(event)?,
        "protections": protections,
        "unknown_rules": unknown_rules,
        "validation_error": validation_error,
    }))
}

fn validate_write_response(raw: &str) -> Result<String, CliError> {
    let response: serde_json::Value = serde_json::from_str(raw)
        .map_err(|error| CliError::Other(format!("relay response is not JSON: {error} ({raw})")))?;
    let accepted = response
        .get("accepted")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let message = response
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !accepted {
        return Err(CliError::Other(format!("relay rejected event: {message}")));
    }
    if message == "duplicate" || message.starts_with("duplicate:") {
        return Err(CliError::Conflict(
            "repository changed concurrently; fetch the latest rules and retry".into(),
        ));
    }
    Ok(normalize_write_response(raw))
}

async fn submit_repo_update(client: &BuzzClient, builder: EventBuilder) -> Result<(), CliError> {
    let event = client.sign_event(builder)?;
    let raw = client.submit_event(event).await?;
    println!("{}", validate_write_response(&raw)?);
    Ok(())
}

struct CreateRepoRequest<'a> {
    repo_id: &'a str,
    name: Option<&'a str>,
    description: Option<&'a str>,
    clone_urls: &'a [String],
    web_url: Option<&'a str>,
    relays: &'a [String],
    channel: Option<&'a str>,
}

async fn cmd_create_repo(
    client: &BuzzClient,
    request: CreateRepoRequest<'_>,
) -> Result<(), CliError> {
    validate_repo_id(request.repo_id)?;

    let clone_refs: Vec<&str> = request.clone_urls.iter().map(|s| s.as_str()).collect();
    let relay_refs: Vec<&str> = request.relays.iter().map(|s| s.as_str()).collect();

    let builder = build_create_repo_announcement(
        request.repo_id,
        request.name,
        request.description,
        &clone_refs,
        request.web_url,
        &relay_refs,
        request.channel,
    )?;

    let event = client.sign_event(builder)?;
    let resp = client.submit_event(event).await?;
    println!("{resp}");
    Ok(())
}

fn verify_binding(event: &Event, expected: Option<uuid::Uuid>) -> Result<(), CliError> {
    if repo_binding(event)? != expected {
        return Err(CliError::Conflict(
            "repository binding read-back did not match the requested state".into(),
        ));
    }
    Ok(())
}

async fn cmd_binding_change(
    client: &BuzzClient,
    repo_id: &str,
    change: BindingChange,
) -> Result<(), CliError> {
    let expected = match &change {
        BindingChange::Bind { channel, .. } => Some(*channel),
        BindingChange::Unbind => None,
    };
    let existing = current_repo(client, repo_id).await?;
    let Some(builder) = build_binding_update(&existing, change)? else {
        verify_binding(&existing, expected)?;
        println!(
            "{}",
            serde_json::json!({"accepted": true, "message": "already bound"})
        );
        return Ok(());
    };
    submit_repo_update(client, builder).await?;
    let updated = current_repo(client, repo_id).await?;
    verify_binding(&updated, expected)
}

pub async fn cmd_get_repo(
    client: &BuzzClient,
    repo_id: &str,
    owner: Option<&str>,
) -> Result<(), CliError> {
    validate_repo_id(repo_id)?;

    let mut filter = serde_json::json!({
        "kinds": [30617],
        "#d": [repo_id]
    });

    // If owner specified, filter by author pubkey; otherwise return any match.
    // Note: without --owner, multiple repos with the same name (different owners) may be returned.
    if let Some(pk) = owner {
        crate::validate::validate_hex64(pk)?;
        filter["authors"] = serde_json::json!([pk]);
    }

    let resp = client.query(&filter).await?;
    println!("{resp}");
    Ok(())
}

pub async fn cmd_list_repos(
    client: &BuzzClient,
    owner: Option<&str>,
    limit: Option<u32>,
) -> Result<(), CliError> {
    // Default to self if no owner specified.
    let pubkey = match owner {
        Some(pk) => {
            crate::validate::validate_hex64(pk)?;
            pk.to_string()
        }
        None => client.keys().public_key().to_hex(),
    };

    let mut filter = serde_json::json!({
        "kinds": [30617],
        "authors": [pubkey]
    });

    if let Some(n) = limit {
        filter["limit"] = serde_json::json!(n);
    }

    let resp = client.query(&filter).await?;
    println!("{resp}");
    Ok(())
}

async fn current_repo(client: &BuzzClient, repo_id: &str) -> Result<Event, CliError> {
    validate_repo_id(repo_id)?;
    fetch_own_repo_announcement(client, repo_id)
        .await?
        .ok_or_else(|| {
            CliError::NotFound(format!(
                "repository {repo_id:?} was not found for the current identity"
            ))
        })
}

async fn cmd_protect_list(client: &BuzzClient, repo_id: &str) -> Result<(), CliError> {
    let event = current_repo(client, repo_id).await?;
    println!("{}", protection_rules_json(&event)?);
    Ok(())
}

async fn cmd_protect_set(
    client: &BuzzClient,
    repo_id: &str,
    ref_pattern: &str,
    push_role: Option<crate::RepoPushRole>,
    no_force_push: bool,
    no_delete: bool,
    require_patch: bool,
) -> Result<(), CliError> {
    let push_role = push_role.map(|role| match role {
        crate::RepoPushRole::Owner => "owner",
        crate::RepoPushRole::Admin => "admin",
        crate::RepoPushRole::Member => "member",
    });
    let tag = build_protection_tag(
        ref_pattern,
        push_role,
        no_force_push,
        no_delete,
        require_patch,
    )?;
    let event = current_repo(client, repo_id).await?;
    let builder = build_updated_repo_announcement(&event, ProtectionChange::Set(Box::new(tag)))?;
    submit_repo_update(client, builder).await
}

async fn cmd_protect_remove(
    client: &BuzzClient,
    repo_id: &str,
    ref_pattern: &str,
) -> Result<(), CliError> {
    RefPattern::parse(ref_pattern)
        .map_err(|error| CliError::Usage(format!("invalid ref pattern: {error}")))?;
    let event = current_repo(client, repo_id).await?;
    if !event
        .tags
        .iter()
        .any(|tag| protection_pattern(tag) == Some(ref_pattern))
    {
        return Err(CliError::NotFound(format!(
            "repository {repo_id:?} has no protection rule for {ref_pattern:?}"
        )));
    }
    let builder =
        build_updated_repo_announcement(&event, ProtectionChange::Remove(ref_pattern.to_string()))?;
    submit_repo_update(client, builder).await
}

pub async fn dispatch(cmd: crate::ReposCmd, client: &BuzzClient) -> Result<(), CliError> {
    use crate::{ReposCmd, ReposProtectCmd};
    match cmd {
        ReposCmd::Create {
            id,
            name,
            description,
            clone_urls,
            web,
            relays,
            channel,
        } => {
            cmd_create_repo(
                client,
                CreateRepoRequest {
                    repo_id: &id,
                    name: name.as_deref(),
                    description: description.as_deref(),
                    clone_urls: &clone_urls,
                    web_url: web.as_deref(),
                    relays: &relays,
                    channel: channel.as_deref(),
                },
            )
            .await
        }
        ReposCmd::Bind {
            id,
            channel,
            replace,
        } => {
            let channel = parse_uuid(&channel)?;
            cmd_binding_change(client, &id, BindingChange::Bind { channel, replace }).await
        }
        ReposCmd::Unbind { id } => cmd_binding_change(client, &id, BindingChange::Unbind).await,
        ReposCmd::Get { id, owner } => cmd_get_repo(client, &id, owner.as_deref()).await,
        ReposCmd::List { owner, limit } => cmd_list_repos(client, owner.as_deref(), limit).await,
        ReposCmd::Protect(command) => match command {
            ReposProtectCmd::List { id } => cmd_protect_list(client, &id).await,
            ReposProtectCmd::Set {
                id,
                ref_pattern,
                push,
                no_force_push,
                no_delete,
                require_patch,
            } => {
                cmd_protect_set(
                    client,
                    &id,
                    &ref_pattern,
                    push,
                    no_force_push,
                    no_delete,
                    require_patch,
                )
                .await
            }
            ReposProtectCmd::Remove { id, ref_pattern } => {
                cmd_protect_remove(client, &id, &ref_pattern).await
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    use super::{
        build_binding_update, build_create_repo_announcement, build_protection_tag,
        build_updated_repo_announcement, has_tag_name, protection_rules_json, repo_binding,
        validate_write_response, BindingChange, ProtectionChange,
    };

    fn signed_repo(tags: Vec<Tag>, content: &str, created_at: u64) -> nostr::Event {
        EventBuilder::new(Kind::Custom(30617), content)
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(&Keys::generate())
            .expect("sign repository event")
    }

    fn tag(parts: &[&str]) -> Tag {
        Tag::parse(parts.iter().copied()).expect("valid test tag")
    }

    const CHANNEL_A: &str = "5dec9298-aa5e-4532-9b5e-11c1b195b117";
    const CHANNEL_B: &str = "11111111-2222-4333-8444-555555555555";

    #[test]
    fn create_with_channel_emits_one_relay_valid_binding() {
        let event = build_create_repo_announcement(
            "demo",
            Some("Demo"),
            None,
            &[],
            None,
            &[],
            Some(CHANNEL_A),
        )
        .expect("build create")
        .sign_with_keys(&Keys::generate())
        .expect("sign create");
        assert_eq!(
            repo_binding(&event).unwrap().unwrap().to_string(),
            CHANNEL_A
        );
    }

    #[test]
    fn binding_update_is_idempotent_and_requires_replace_to_move() {
        let existing = signed_repo(
            vec![tag(&["d", "demo"]), tag(&["buzz-channel", CHANNEL_A])],
            "content",
            10,
        );
        assert!(build_binding_update(
            &existing,
            BindingChange::Bind {
                channel: CHANNEL_A.parse().unwrap(),
                replace: false
            },
        )
        .unwrap()
        .is_none());
        assert!(build_binding_update(
            &existing,
            BindingChange::Bind {
                channel: CHANNEL_B.parse().unwrap(),
                replace: false
            },
        )
        .is_err());
        let moved = build_binding_update(
            &existing,
            BindingChange::Bind {
                channel: CHANNEL_B.parse().unwrap(),
                replace: true,
            },
        )
        .unwrap()
        .unwrap()
        .sign_with_keys(&Keys::generate())
        .unwrap();
        assert_eq!(
            repo_binding(&moved).unwrap().unwrap().to_string(),
            CHANNEL_B
        );
    }

    #[test]
    fn bind_and_unbind_preserve_metadata_strip_auth_and_advance_observed_head() {
        let existing = signed_repo(
            vec![
                tag(&["d", "demo"]),
                tag(&["name", "Demo"]),
                tag(&["future", "keep"]),
                tag(&["buzz-protect", "refs/heads/main", "no-delete"]),
                tag(&["auth", &"a".repeat(64), "kind=30617", &"b".repeat(128)]),
            ],
            "content",
            40,
        );
        let bound = build_binding_update(
            &existing,
            BindingChange::Bind {
                channel: CHANNEL_A.parse().unwrap(),
                replace: false,
            },
        )
        .unwrap()
        .unwrap()
        .sign_with_keys(&Keys::generate())
        .unwrap();
        assert_eq!(bound.created_at.as_secs(), 41);
        assert_eq!(bound.content, "content");
        assert!(bound
            .tags
            .iter()
            .any(|t| t.as_slice() == ["future", "keep"]));
        assert!(!bound.tags.iter().any(|t| has_tag_name(t, "auth")));
        let unbound = build_binding_update(&bound, BindingChange::Unbind)
            .unwrap()
            .unwrap()
            .sign_with_keys(&Keys::generate())
            .unwrap();
        assert_eq!(unbound.created_at.as_secs(), 42);
        assert_eq!(repo_binding(&unbound).unwrap(), None);
    }

    #[test]
    fn binding_rejects_invalid_create_uuid_and_ambiguous_or_malformed_state() {
        assert!(
            build_create_repo_announcement("demo", None, None, &[], None, &[], Some("bad"))
                .is_err()
        );
        for tags in [
            vec![tag(&["d", "demo"]), tag(&["buzz-channel", "bad"])],
            vec![tag(&["d", "demo"]), tag(&["buzz-channel"])],
            vec![
                tag(&["d", "demo"]),
                tag(&["buzz-channel", CHANNEL_A]),
                tag(&["buzz-channel", CHANNEL_B]),
            ],
        ] {
            let existing = signed_repo(tags, "", 10);
            assert!(build_binding_update(
                &existing,
                BindingChange::Bind {
                    channel: CHANNEL_A.parse().unwrap(),
                    replace: true
                },
            )
            .is_err());
        }
    }

    #[test]
    fn unbind_rejects_absent_binding() {
        let existing = signed_repo(vec![tag(&["d", "demo"])], "", 10);
        assert!(build_binding_update(&existing, BindingChange::Unbind).is_err());
    }

    #[test]
    fn protection_update_preserves_metadata_and_replaces_only_matching_pattern() {
        let existing = signed_repo(
            vec![
                tag(&["d", "demo"]),
                tag(&["name", "Demo"]),
                tag(&["buzz-channel", "channel-id"]),
                tag(&["future-metadata", "preserve-me"]),
                tag(&["auth", &"a".repeat(64), "kind=30617", &"b".repeat(128)]),
                tag(&["buzz-protect", "refs/heads/main", "push:member"]),
                tag(&["buzz-protect", "refs/tags/*", "no-delete"]),
            ],
            "repository content",
            100,
        );
        let replacement = build_protection_tag("refs/heads/main", Some("admin"), true, true, false)
            .expect("valid replacement");

        let updated = build_updated_repo_announcement(
            &existing,
            ProtectionChange::Set(Box::new(replacement)),
        )
        .expect("build update")
        .sign_with_keys(&Keys::generate())
        .expect("sign update");

        assert_eq!(updated.content, "repository content");
        assert_eq!(updated.created_at.as_secs(), 101);
        assert!(!updated
            .tags
            .iter()
            .any(|tag| tag.as_slice().first().map(String::as_str) == Some("auth")));
        assert!(updated
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["buzz-channel", "channel-id"]));
        assert!(updated
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["future-metadata", "preserve-me"]));
        assert!(updated.tags.iter().any(|tag| {
            tag.as_slice()
                == [
                    "buzz-protect",
                    "refs/heads/main",
                    "push:admin",
                    "no-force-push",
                    "no-delete",
                ]
        }));
        assert!(updated
            .tags
            .iter()
            .any(|tag| { tag.as_slice() == ["buzz-protect", "refs/tags/*", "no-delete"] }));
        assert_eq!(
            updated
                .tags
                .iter()
                .filter(|tag| {
                    let values = tag.as_slice();
                    values.first().map(String::as_str) == Some("buzz-protect")
                        && values.get(1).map(String::as_str) == Some("refs/heads/main")
                })
                .count(),
            1
        );
    }

    #[test]
    fn protection_remove_preserves_other_patterns() {
        let existing = signed_repo(
            vec![
                tag(&["d", "demo"]),
                tag(&["buzz-protect", "refs/heads/main", "no-delete"]),
                tag(&["buzz-protect", "refs/heads/release", "push:owner"]),
            ],
            "",
            10,
        );

        let updated = build_updated_repo_announcement(
            &existing,
            ProtectionChange::Remove("refs/heads/main".into()),
        )
        .expect("build removal")
        .sign_with_keys(&Keys::generate())
        .expect("sign removal");

        assert!(!updated
            .tags
            .iter()
            .any(|tag| tag.as_slice().get(1).map(String::as_str) == Some("refs/heads/main")));
        assert!(updated
            .tags
            .iter()
            .any(|tag| { tag.as_slice() == ["buzz-protect", "refs/heads/release", "push:owner"] }));
    }

    #[test]
    fn protection_set_requires_at_least_one_rule() {
        assert!(build_protection_tag("refs/heads/main", None, false, false, false).is_err());
    }

    #[test]
    fn protection_update_rejects_malformed_existing_rules() {
        let existing = signed_repo(
            vec![
                tag(&["d", "demo"]),
                tag(&["buzz-protect", "refs/heads/main"]),
            ],
            "",
            10,
        );
        let replacement =
            build_protection_tag("refs/heads/release", Some("admin"), false, false, false)
                .expect("valid replacement");

        let error = build_updated_repo_announcement(
            &existing,
            ProtectionChange::Set(Box::new(replacement)),
        )
        .expect_err("malformed existing rule must fail closed");

        assert!(error
            .to_string()
            .contains("repository contains invalid protection rules"));
    }

    #[test]
    fn protection_update_enforces_repository_rule_limit() {
        let mut tags = vec![tag(&["d", "demo"])];
        for index in 0..50 {
            tags.push(tag(&[
                "buzz-protect",
                &format!("refs/heads/branch-{index}"),
                "push:member",
            ]));
        }
        let existing = signed_repo(tags, "", 10);
        let replacement =
            build_protection_tag("refs/heads/main", Some("admin"), false, false, false)
                .expect("valid replacement");

        let error = build_updated_repo_announcement(
            &existing,
            ProtectionChange::Set(Box::new(replacement)),
        )
        .expect_err("the 51st rule must be rejected");

        assert!(error.to_string().contains("exceeds max 50"));
    }

    #[test]
    fn protection_list_keeps_unknown_rules_visible() {
        let existing = signed_repo(
            vec![
                tag(&["d", "demo"]),
                tag(&[
                    "buzz-protect",
                    "refs/heads/main",
                    "push:admin",
                    "future-rule",
                ]),
            ],
            "",
            10,
        );

        let json = protection_rules_json(&existing).expect("list protections");
        assert_eq!(json["repo_id"], "demo");
        assert_eq!(json["protections"][0]["ref"], "refs/heads/main");
        assert_eq!(
            json["protections"][0]["rules"],
            serde_json::json!(["push:admin", "future-rule"])
        );
        assert_eq!(json["validation_error"], serde_json::Value::Null);
    }

    #[test]
    fn protection_list_surfaces_malformed_rules_for_recovery() {
        let existing = signed_repo(
            vec![
                tag(&["d", "demo"]),
                tag(&["buzz-protect", "refs/heads/main"]),
            ],
            "",
            10,
        );

        let json = protection_rules_json(&existing).expect("list malformed protections");
        assert_eq!(json["protections"][0]["ref"], "refs/heads/main");
        assert!(json["validation_error"]
            .as_str()
            .is_some_and(|error| error.contains("needs pattern + at least one rule")));
    }

    #[test]
    fn duplicate_write_response_is_a_conflict() {
        let error = validate_write_response(
            r#"{"event_id":"abc","accepted":true,"message":"duplicate: superseded"}"#,
        )
        .expect_err("dominated writes must not report success");

        assert!(matches!(error, crate::error::CliError::Conflict(_)));
    }

    #[test]
    fn successful_write_response_is_normalized() {
        let output = validate_write_response(
            r#"{"event_id":"abc","accepted":true,"message":"saved","extra":"ignored"}"#,
        )
        .expect("accepted write");

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output).expect("normalized JSON"),
            serde_json::json!({
                "event_id": "abc",
                "accepted": true,
                "message": "saved",
            })
        );
    }
}
