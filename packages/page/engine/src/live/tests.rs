use super::*;
use bcode_page::message::MAX_MESSAGE_BYTES;

#[test]
fn scripted_pages_are_recognized() {
    assert!(has_script("<p>x</p><script>1</script>"));
    assert!(has_script("<button onclick=\"go()\">x</button>"));
    assert!(has_script("<button onClick = 'go()'>x</button>"));
    assert!(!has_script("<p>only online content</p>"));
    assert!(!has_script("<p>on=foo</p>"));
}

#[test]
fn keys_map_to_dom_key_values() {
    let key = |text: &str| dom_key(bmux_keyboard::parse_key_stroke(text).expect("key"));
    assert!(matches!(key("a"), Some(InputEvent::Key { key, .. }) if key == "a"));
    assert!(matches!(key("shift+a"), Some(InputEvent::Key { key, .. }) if key == "A"));
    assert!(matches!(key("enter"), Some(InputEvent::Key { key, .. }) if key == "Enter"));
    assert!(matches!(key("left"), Some(InputEvent::Key { key, .. }) if key == "ArrowLeft"));
    assert!(key("f5").is_none());
}

fn page() -> PageRef {
    bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences("```page id=ask\n<p>x</p>\n```\n")[0],
        &bcode_page_models::PagePolicy::default(),
    )
}

#[test]
fn bridge_messages_and_forms_become_labelled_session_messages() {
    let page = page();
    let send = activation_effect(
        &page,
        &Activation::HostMessage {
            bridge: "bcode".to_owned(),
            method: "send".to_owned(),
            payload: "\"ship it\"".to_owned(),
        },
    );
    assert_eq!(
        send,
        ActivationEffect::Propose(PageMessage {
            page_id: "ask".to_owned(),
            title: "ask".to_owned(),
            text: "[page ask sent]\nship it".to_owned(),
        })
    );
    let ActivationEffect::Propose(form) = activation_effect(
        &page,
        &Activation::Submit {
            form: bmux_html::models::NodeId(1),
            action: None,
            method: "get".to_owned(),
            fields: vec![("choice".to_owned(), "b".to_owned())],
        },
    ) else {
        panic!("a form delivers");
    };
    assert_eq!(form.text, "[page ask form submitted]\nchoice: b");
    // Other bridges are inert; oversized payloads are bounded.
    assert_eq!(
        activation_effect(
            &page,
            &Activation::HostMessage {
                bridge: "other".to_owned(),
                method: "send".to_owned(),
                payload: "1".to_owned(),
            }
        ),
        ActivationEffect::None
    );
    let big = PageMessage::send(
        &page,
        &serde_json::to_string(&"x".repeat(MAX_MESSAGE_BYTES * 2)).unwrap(),
    );
    assert!(big.text.len() < MAX_MESSAGE_BYTES + 64);
    assert!(big.text.ends_with("(truncated)"));
}

#[test]
fn storage_persists_only_registered_documents_within_its_bound() {
    use bmux_html::StorageHook as _;
    let dir = tempfile::tempdir().expect("dir");
    let storage = PageStorage::new(64);
    let entries = BTreeMap::from([("k".to_owned(), "v".to_owned())]);
    storage.store("bmux-page://a/", &entries);
    assert!(storage.load("bmux-page://a/").is_empty(), "not registered");
    let file = dir.path().join("pages/storage/a.json");
    storage.register("bmux-page://a/", file);
    storage.store("bmux-page://a/", &entries);
    assert_eq!(storage.load("bmux-page://a/"), entries);
    let big = BTreeMap::from([("k".to_owned(), "v".repeat(100))]);
    storage.store("bmux-page://a/", &big);
    assert_eq!(
        storage.load("bmux-page://a/"),
        entries,
        "over the bound: kept"
    );
}
