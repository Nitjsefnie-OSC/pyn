//! Account profiles in an `AccessStore`: text fields and the avatar record are stored apart and survive each other.

use super::{Access, at, user};
use crate::access::SignupStage;
use crate::profile::{
    Avatar, ImageKind, OrgProfileFields, OwnerProfile, ProfileFields, ProfileVisibility,
};
use crate::{AccountDeletion, ObjectId, UserId};

fn fields(name: &str) -> ProfileFields {
    ProfileFields {
        display_name: Some(name.into()),
        bio: Some("builds tools\nand more".into()),
        location: Some("Lisbon".into()),
        company: None,
        links: vec!["https://a.example".into(), "https://b.example/x".into()],
    }
}

fn org_fields(description: Option<&str>) -> OrgProfileFields {
    OrgProfileFields {
        description: description.map(Into::into),
        ..Default::default()
    }
}

fn avatar(byte: u8) -> Avatar {
    Avatar {
        content: ObjectId::from_bytes(pyn_object::Algorithm::Sha256, &[byte; 32]).unwrap(),
        kind: ImageKind::Webp,
        size: 4096,
    }
}

pub async fn avatar_objects_list_every_avatar_with_its_account_once(store: Access) {
    use futures_util::TryStreamExt as _;
    let (acme, alice, bob) = (user("acme"), user("alice"), user("bob"));
    store.create_user(&alice, at(0)).await.unwrap();
    store.create_user(&bob, at(0)).await.unwrap();
    assert!(store.create_org(&acme, &alice, at(1)).await.unwrap());
    let none: Vec<_> = store.avatar_objects().try_collect().await.unwrap();
    assert!(none.is_empty());
    let id_of = |name: UserId| {
        let store = store.clone();
        async move { store.account(&name).await.unwrap().unwrap().id }
    };
    let (alice_id, bob_id, acme_id) = (
        id_of(alice.clone()).await,
        id_of(bob.clone()).await,
        id_of(acme.clone()).await,
    );

    store
        .set_avatar(&alice, Some(&avatar(1)), at(2))
        .await
        .unwrap();
    store
        .set_avatar(&bob, Some(&avatar(1)), at(2))
        .await
        .unwrap();
    store
        .set_org_avatar(&acme, Some(&avatar(2)), at(3))
        .await
        .unwrap();
    let mut listed: Vec<(String, String)> = store
        .avatar_objects()
        .map_ok(|(account, id)| (account.to_string(), id.to_hex()))
        .try_collect()
        .await
        .unwrap();
    listed.sort();
    let mut expected = vec![
        (alice_id.to_string(), avatar(1).content.to_hex()),
        (bob_id.to_string(), avatar(1).content.to_hex()),
        (acme_id.to_string(), avatar(2).content.to_hex()),
    ];
    expected.sort();
    assert_eq!(listed, expected);

    store.set_avatar(&alice, None, at(4)).await.unwrap();
    store.set_avatar(&bob, None, at(4)).await.unwrap();
    let left: Vec<_> = store.avatar_objects().try_collect().await.unwrap();
    assert_eq!(left, [(acme_id, avatar(2).content)]);
}

pub async fn removals_queue_once_rotate_and_finish_only_as_queued(store: Access) {
    use crate::deletion::Removal;
    let one = Removal::Avatars(crate::AccountId::new("rm-a"));
    let two = Removal::Repo(crate::RepoScope::new(
        crate::AccountId::new("rm-a"),
        crate::RepoId::new("rm-r"),
    ));
    let queued = |all: Vec<crate::deletion::QueuedRemoval>| -> Vec<(Removal, _)> {
        all.into_iter()
            .map(|q| (q.removal, q.queued_at))
            .filter(|(r, _)| *r == one || *r == two)
            .collect()
    };
    store.queue_removal(&one, at(1)).await.unwrap();
    store.queue_removal(&two, at(2)).await.unwrap();
    store.removal_attempted(&one, at(3)).await.unwrap();
    let all = queued(store.pending_removals(1000).await.unwrap());
    assert_eq!(all, [(two.clone(), at(2)), (one.clone(), at(1))]);
    store.queue_removal(&one, at(4)).await.unwrap();
    store.finish_removal(&one, at(1)).await.unwrap();
    store.finish_removal(&two, at(2)).await.unwrap();
    let left = queued(store.pending_removals(1000).await.unwrap());
    assert_eq!(left, [(one.clone(), at(4))]);
    assert_eq!(store.removal_queued_at(&one).await.unwrap(), Some(at(4)));
    assert_eq!(store.removal_queued_at(&two).await.unwrap(), None);
    store.finish_removal(&one, at(4)).await.unwrap();
    assert!(queued(store.pending_removals(1000).await.unwrap()).is_empty());
}

pub async fn an_accounts_avatar_is_read_by_its_id(store: Access) {
    let (acme, alice) = (user("acme"), user("alice"));
    store.create_user(&alice, at(0)).await.unwrap();
    assert!(store.create_org(&acme, &alice, at(1)).await.unwrap());
    let alice_id = store.account(&alice).await.unwrap().unwrap().id;
    let acme_id = store.account(&acme).await.unwrap().unwrap().id;
    assert_eq!(store.account_avatar(&alice_id).await.unwrap(), None);
    store
        .set_avatar(&alice, Some(&avatar(1)), at(2))
        .await
        .unwrap();
    store
        .set_org_avatar(&acme, Some(&avatar(2)), at(2))
        .await
        .unwrap();
    let shown = store.account_avatar(&alice_id).await.unwrap();
    assert_eq!(shown, Some(avatar(1).content));
    let shown = store.account_avatar(&acme_id).await.unwrap();
    assert_eq!(shown, Some(avatar(2).content));
    let nobody = crate::AccountId::new("nobody");
    assert_eq!(store.account_avatar(&nobody).await.unwrap(), None);
}

pub async fn profiles_store_text_fields_and_an_avatar_apart(store: Access) {
    let alice = user("alice");
    store.create_user(&alice, at(0)).await.unwrap();
    assert_eq!(
        store.profile(&alice).await.unwrap(),
        Default::default(),
        "no profile until one is saved"
    );

    store
        .save_profile(&alice, &fields("Alice"), None, at(1))
        .await
        .unwrap();
    let saved = store.profile(&alice).await.unwrap();
    assert_eq!(saved.fields, fields("Alice"));
    assert_eq!(saved.avatar, None);

    store
        .set_avatar(&alice, Some(&avatar(7)), at(2))
        .await
        .unwrap();
    let saved = store.profile(&alice).await.unwrap();
    assert_eq!(saved.avatar, Some(avatar(7)));
    assert_eq!(
        saved.fields,
        fields("Alice"),
        "an avatar leaves the text alone"
    );

    store
        .save_profile(&alice, &ProfileFields::default(), None, at(3))
        .await
        .unwrap();
    let saved = store.profile(&alice).await.unwrap();
    assert_eq!(
        saved.fields,
        ProfileFields::default(),
        "saving replaces every field"
    );
    assert_eq!(
        saved.avatar,
        Some(avatar(7)),
        "text leaves the avatar alone"
    );

    store
        .set_avatar(&alice, Some(&avatar(8)), at(4))
        .await
        .unwrap();
    assert_eq!(store.profile(&alice).await.unwrap().avatar, Some(avatar(8)));
    store.set_avatar(&alice, None, at(5)).await.unwrap();
    assert_eq!(store.profile(&alice).await.unwrap().avatar, None);
}

pub async fn profiles_belong_to_one_account_each(store: Access) {
    let (alice, bob) = (user("alice"), user("bob"));
    store.create_user(&alice, at(0)).await.unwrap();
    store.create_user(&bob, at(0)).await.unwrap();
    store
        .save_profile(&alice, &fields("Alice"), None, at(1))
        .await
        .unwrap();
    store
        .set_avatar(&alice, Some(&avatar(1)), at(1))
        .await
        .unwrap();
    assert_eq!(store.profile(&bob).await.unwrap(), Default::default());
    store
        .save_profile(&bob, &fields("Bob"), None, at(2))
        .await
        .unwrap();
    let alice_profile = store.profile(&alice).await.unwrap();
    assert_eq!(alice_profile.fields.display_name.as_deref(), Some("Alice"));
    assert_eq!(store.profile(&bob).await.unwrap().avatar, None);
}

pub async fn profile_visibility_defaults_public_and_is_stored_apart(store: Access) {
    let alice = user("alice");
    store.create_user(&alice, at(0)).await.unwrap();
    assert_eq!(
        store.profile(&alice).await.unwrap().visibility,
        ProfileVisibility::default(),
        "everything is public until set"
    );

    let hidden = ProfileVisibility {
        display_name: false,
        links: false,
        avatar: false,
        ..Default::default()
    };
    store
        .save_profile(&alice, &ProfileFields::default(), Some(&hidden), at(1))
        .await
        .unwrap();
    store
        .save_profile(&alice, &fields("Alice"), None, at(2))
        .await
        .unwrap();
    store
        .set_avatar(&alice, Some(&avatar(3)), at(3))
        .await
        .unwrap();
    let saved = store.profile(&alice).await.unwrap();
    assert_eq!(saved.visibility, hidden, "text and avatar keep visibility");
    assert_eq!(saved.fields, fields("Alice"));
    assert_eq!(saved.avatar, Some(avatar(3)));

    let public = ProfileVisibility::default();
    store
        .save_profile(&alice, &fields("Alice"), Some(&public), at(4))
        .await
        .unwrap();
    let saved = store.profile(&alice).await.unwrap();
    assert_eq!(saved.visibility, public);
    assert_eq!(saved.fields, fields("Alice"), "visibility keeps the text");
    assert_eq!(saved.avatar, Some(avatar(3)));
}

pub async fn org_profiles_store_a_description_and_an_avatar_apart(store: Access) {
    let (acme, alice) = (user("acme"), user("alice"));
    store.create_user(&alice, at(0)).await.unwrap();
    assert!(store.create_org(&acme, &alice, at(1)).await.unwrap());
    assert_eq!(
        store.org_profile(&acme).await.unwrap(),
        Default::default(),
        "no profile until one is saved"
    );

    store
        .set_org_fields(&acme, &org_fields(Some("we build tools")), at(2))
        .await
        .unwrap();
    store
        .set_org_avatar(&acme, Some(&avatar(5)), at(3))
        .await
        .unwrap();
    let saved = store.org_profile(&acme).await.unwrap();
    assert_eq!(saved.description.as_deref(), Some("we build tools"));
    assert_eq!(saved.avatar, Some(avatar(5)));

    store
        .set_org_fields(&acme, &org_fields(None), at(4))
        .await
        .unwrap();
    let saved = store.org_profile(&acme).await.unwrap();
    assert_eq!(saved.description, None, "clearing the text");
    assert_eq!(saved.avatar, Some(avatar(5)), "keeps the avatar");

    store
        .set_org_fields(&acme, &org_fields(Some("again")), at(5))
        .await
        .unwrap();
    store.set_org_avatar(&acme, None, at(6)).await.unwrap();
    let saved = store.org_profile(&acme).await.unwrap();
    assert_eq!(saved.avatar, None);
    assert_eq!(
        saved.description.as_deref(),
        Some("again"),
        "keeps the text"
    );
}

pub async fn org_profiles_store_a_display_name_and_a_url_and_replace_them_together(store: Access) {
    let (acme, alice) = (user("acme"), user("alice"));
    store.create_user(&alice, at(0)).await.unwrap();
    assert!(store.create_org(&acme, &alice, at(1)).await.unwrap());
    store
        .set_org_avatar(&acme, Some(&avatar(7)), at(2))
        .await
        .unwrap();
    let all = OrgProfileFields {
        description: Some("tools".into()),
        display_name: Some("Acme Inc".into()),
        url: Some("https://acme.example".into()),
    };
    store.set_org_fields(&acme, &all, at(3)).await.unwrap();
    let saved = store.org_profile(&acme).await.unwrap();
    assert_eq!(saved.display_name.as_deref(), Some("Acme Inc"));
    assert_eq!(saved.url.as_deref(), Some("https://acme.example"));
    assert_eq!(saved.description.as_deref(), Some("tools"));
    assert_eq!(saved.avatar, Some(avatar(7)), "keeps the avatar");

    store
        .set_org_fields(&acme, &org_fields(Some("tools")), at(4))
        .await
        .unwrap();
    let saved = store.org_profile(&acme).await.unwrap();
    assert_eq!(
        (saved.display_name, saved.url),
        (None, None),
        "clearing both"
    );
    assert_eq!(saved.description.as_deref(), Some("tools"));
}

pub async fn org_profiles_are_apart_from_user_profiles_and_go_with_the_org(store: Access) {
    let (acme, alice) = (user("acme"), user("alice"));
    store.create_user(&alice, at(0)).await.unwrap();
    assert!(store.create_org(&acme, &alice, at(1)).await.unwrap());
    store
        .set_org_fields(&acme, &org_fields(Some("acme")), at(2))
        .await
        .unwrap();
    store
        .set_org_avatar(&acme, Some(&avatar(2)), at(2))
        .await
        .unwrap();
    store
        .save_profile(&alice, &fields("Alice"), None, at(3))
        .await
        .unwrap();
    assert_eq!(store.profile(&acme).await.unwrap(), Default::default());
    assert_eq!(store.org_profile(&alice).await.unwrap(), Default::default());

    assert!(store.delete_org(&acme).await.unwrap());
    assert_eq!(
        store.org_profile(&acme).await.unwrap(),
        Default::default(),
        "deleting the organization drops its profile"
    );
    assert!(store.create_org(&acme, &alice, at(4)).await.unwrap());
    assert_eq!(
        store.org_profile(&acme).await.unwrap(),
        Default::default(),
        "a recreated organization starts empty"
    );
}

pub async fn owner_profiles_read_each_name_by_its_kind_in_order(store: Access) {
    let (acme, alice, bob, ghost) = (user("acme"), user("alice"), user("bob"), user("ghost"));
    store.create_user(&alice, at(0)).await.unwrap();
    store.create_user(&bob, at(0)).await.unwrap();
    assert!(store.create_org(&acme, &alice, at(1)).await.unwrap());
    let hidden = ProfileVisibility {
        avatar: false,
        ..Default::default()
    };
    store
        .save_profile(&alice, &fields("Alice"), Some(&hidden), at(2))
        .await
        .unwrap();
    store
        .set_avatar(&alice, Some(&avatar(1)), at(2))
        .await
        .unwrap();
    let org = OrgProfileFields {
        display_name: Some("Acme Inc".into()),
        ..org_fields(Some("tools"))
    };
    store.set_org_fields(&acme, &org, at(2)).await.unwrap();
    store
        .set_org_avatar(&acme, Some(&avatar(2)), at(2))
        .await
        .unwrap();
    store.set_disabled(&bob, Some((at(3), None))).await.unwrap();

    let found = store
        .owner_profiles(&[
            acme.clone(),
            ghost,
            alice.clone(),
            bob.clone(),
            acme.clone(),
        ])
        .await
        .unwrap();
    assert_eq!(found.len(), 5, "one entry per name asked, repeats included");
    let (account, profile) = found[0].clone().unwrap();
    assert_eq!(account.user, acme);
    assert_eq!(
        profile,
        OwnerProfile::Org(store.org_profile(&acme).await.unwrap())
    );
    assert!(found[1].is_none(), "no account");
    let (account, profile) = found[2].clone().unwrap();
    assert_eq!(account.user, alice);
    assert_eq!(
        profile,
        OwnerProfile::User(store.profile(&alice).await.unwrap()),
        "the stored profile, hidden fields and visibility included"
    );
    let (account, profile) = found[3].clone().unwrap();
    assert!(account.disabled_at.is_some(), "the store does not filter");
    assert_eq!(profile, OwnerProfile::User(Default::default()));
    assert_eq!(found[4], found[0]);
    assert!(store.owner_profiles(&[]).await.unwrap().is_empty());
}

pub async fn the_people_search_lists_active_accounts_and_matches_only_what_is_visible(
    store: Access,
) {
    for (i, n) in ["alice", "bob", "carol", "dave", "erin", "Frank"]
        .iter()
        .enumerate()
    {
        store.create_user(&user(n), at(i as i64)).await.unwrap();
    }
    let named = |n: &str| ProfileFields {
        display_name: Some(n.into()),
        ..Default::default()
    };
    store
        .save_profile(&user("alice"), &named("Zed Quartz"), None, at(9))
        .await
        .unwrap();
    store
        .save_profile(&user("bob"), &named("Secret Plum"), None, at(9))
        .await
        .unwrap();
    let hidden = ProfileVisibility {
        display_name: false,
        ..Default::default()
    };
    store
        .save_profile(
            &user("bob"),
            &ProfileFields::default(),
            Some(&hidden),
            at(9),
        )
        .await
        .unwrap();
    store
        .set_disabled(&user("carol"), Some((at(9), None)))
        .await
        .unwrap();
    store
        .set_signup(&user("dave"), SignupStage::PendingApproval)
        .await
        .unwrap();
    let deletion = AccountDeletion {
        user: user("erin"),
        requested_by: user("erin"),
        by_owner: true,
        reason: None,
        scheduled_at: at(9),
        purge_at: at(99),
    };
    store
        .schedule_account_deletion_with_events(deletion, false, &[], None)
        .await
        .unwrap();

    let names = |found: Vec<crate::UserId>| -> Vec<String> {
        found.iter().map(|u| u.to_string()).collect()
    };
    let all = store.search_people(None, None, 10).await.unwrap();
    assert_eq!(
        names(all),
        ["Frank", "alice", "bob"],
        "active only, by name"
    );
    let page = store.search_people(None, None, 2).await.unwrap();
    assert_eq!(names(page), ["Frank", "alice"]);
    let next = store
        .search_people(None, Some(&user("alice")), 2)
        .await
        .unwrap();
    assert_eq!(names(next), ["bob"], "strictly after the cursor");

    let hit = |q: &'static str| {
        let store = store.clone();
        async move { names(store.search_people(Some(q), None, 10).await.unwrap()) }
    };
    assert_eq!(hit("ali").await, ["alice"], "by account name");
    assert_eq!(hit("frank").await, ["Frank"], "case-insensitive");
    assert_eq!(hit("quartz").await, ["alice"], "by a visible display name");
    assert!(
        hit("plum").await.is_empty(),
        "a hidden display name matches nothing"
    );
    assert!(hit("secret").await.is_empty());
    assert_eq!(hit("bob").await, ["bob"], "its account name still does");
    for gone in ["carol", "dave", "erin"] {
        assert!(hit(gone).await.is_empty(), "{gone} is not listed");
    }
    assert!(
        hit("%").await.is_empty() && hit("_").await.is_empty(),
        "no wildcards"
    );
}

pub async fn save_profile_writes_text_and_visibility_together_or_not_at_all(store: Access) {
    let (alice, ghost) = (user("alice"), user("ghost"));
    store.create_user(&alice, at(0)).await.unwrap();
    let hidden = ProfileVisibility {
        bio: false,
        ..Default::default()
    };
    store
        .save_profile(&alice, &fields("Alice"), Some(&hidden), at(1))
        .await
        .unwrap();
    let saved = store.profile(&alice).await.unwrap();
    assert_eq!((saved.fields, saved.visibility), (fields("Alice"), hidden));

    store
        .save_profile(&alice, &fields("Alicia"), None, at(2))
        .await
        .unwrap();
    let saved = store.profile(&alice).await.unwrap();
    assert_eq!(saved.fields, fields("Alicia"));
    assert_eq!(
        saved.visibility, hidden,
        "no visibility keeps the stored one"
    );

    assert!(
        store
            .save_profile(&ghost, &fields("Ghost"), Some(&hidden), at(3))
            .await
            .is_err(),
        "an unknown account is refused"
    );
    assert_eq!(
        store.profile(&ghost).await.unwrap(),
        Default::default(),
        "a refused save writes neither part"
    );
}
