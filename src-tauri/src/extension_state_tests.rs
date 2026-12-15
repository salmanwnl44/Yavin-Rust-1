use super::*;
use crate::test_scratch::Scratch;
use serde_json::json;

fn temp_folder(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("yavin-ext-state-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    Scratch::new(dir)
}

/// The state folder inside a scratch directory. `Scratch` is `AsRef` for more than one target,
/// so the annotation is what tells `join` which one is meant.
fn root(dir: &Scratch) -> PathBuf {
    let path: &Path = dir.as_ref();
    path.join("state")
}

fn change(key: &str, value: Value) -> BTreeMap<String, Option<Value>> {
    BTreeMap::from([(key.to_string(), Some(value))])
}

fn removal(key: &str) -> BTreeMap<String, Option<Value>> {
    BTreeMap::from([(key.to_string(), None)])
}

/// The whole point (FEXT-7.1): two windows, one record, and neither loses its key.
#[test]
fn two_windows_each_keep_the_key_they_changed() {
    let dir = temp_folder("two-windows");
    // Two stores over one folder is what two windows are: separate processes, separate caches,
    // one set of files between them.
    let one = ExtensionStateStore::new(root(&dir));
    let two = ExtensionStateStore::new(root(&dir));

    one.update(Scope::Global, None, "acme.hello", change("a", json!(1)))
        .unwrap();
    let after = two
        .update(Scope::Global, None, "acme.hello", change("b", json!(2)))
        .unwrap();

    // The second window never read `a`, and did not have to: the merge is against what is on
    // disk at the moment of the write, not against what the window last saw.
    assert_eq!(after.values.get("a"), Some(&json!(1)));
    assert_eq!(after.values.get("b"), Some(&json!(2)));
    assert_eq!(
        one.read(Scope::Global, None, "acme.hello").unwrap().values,
        after.values,
        "and the first window reads the same record"
    );
}

#[test]
fn the_same_key_from_both_windows_takes_the_later_write() {
    let dir = temp_folder("same-key");
    let one = ExtensionStateStore::new(root(&dir));
    let two = ExtensionStateStore::new(root(&dir));
    one.update(Scope::Global, None, "acme.hello", change("seen", json!(1)))
        .unwrap();
    let after = two
        .update(Scope::Global, None, "acme.hello", change("seen", json!(2)))
        .unwrap();
    assert_eq!(after.values.get("seen"), Some(&json!(2)));
    // And the answer is the record as written, so the window that wrote knows what is stored
    // rather than assuming its own value took.
    assert_eq!(
        one.read(Scope::Global, None, "acme.hello")
            .unwrap()
            .values
            .get("seen"),
        Some(&json!(2))
    );
}

#[test]
fn a_key_is_removed_and_the_rest_is_left_alone() {
    let dir = temp_folder("remove-key");
    let store = ExtensionStateStore::new(root(&dir));
    store
        .update(
            Scope::Global,
            None,
            "acme.hello",
            BTreeMap::from([
                ("a".into(), Some(json!(1))),
                ("b".into(), Some(json!("two"))),
            ]),
        )
        .unwrap();
    let after = store
        .update(Scope::Global, None, "acme.hello", removal("a"))
        .unwrap();
    assert!(!after.values.contains_key("a"));
    assert_eq!(after.values.get("b"), Some(&json!("two")));
}

#[test]
fn a_workspace_record_is_its_own_and_nothing_is_kept_without_one() {
    let dir = temp_folder("scopes");
    let store = ExtensionStateStore::new(root(&dir));
    store
        .update(
            Scope::Global,
            None,
            "acme.hello",
            change("where", json!("global")),
        )
        .unwrap();
    store
        .update(
            Scope::Workspace,
            Some("ws-one"),
            "acme.hello",
            change("where", json!("one")),
        )
        .unwrap();
    store
        .update(
            Scope::Workspace,
            Some("ws-two"),
            "acme.hello",
            change("where", json!("two")),
        )
        .unwrap();
    for (workspace, expected) in [("ws-one", "one"), ("ws-two", "two")] {
        assert_eq!(
            store
                .read(Scope::Workspace, Some(workspace), "acme.hello")
                .unwrap()
                .values
                .get("where"),
            Some(&json!(expected))
        );
    }
    assert_eq!(
        store
            .read(Scope::Global, None, "acme.hello")
            .unwrap()
            .values
            .get("where"),
        Some(&json!("global"))
    );
    assert!(
        store
            .update(Scope::Workspace, None, "acme.hello", change("x", json!(1)))
            .is_err(),
        "no workspace is no record to keep it in"
    );
}

#[test]
fn the_limit_is_on_the_merged_record_not_on_what_arrives() {
    let dir = temp_folder("limit");
    let store = ExtensionStateStore::new(root(&dir));
    let chunk = json!("x".repeat(8 * 1024));
    // Eight keys of eight KiB each fit; the ninth does not. A limit checked only against the
    // incoming key would have let an extension past it one key at a time.
    for n in 0..7 {
        store
            .update(
                Scope::Global,
                None,
                "acme.hello",
                change(&format!("k{n}"), chunk.clone()),
            )
            .unwrap();
    }
    let refused = store
        .update(
            Scope::Global,
            None,
            "acme.hello",
            change("k7", chunk.clone()),
        )
        .unwrap_err();
    assert!(refused.contains("64 KiB"), "{refused}");
    // Refused means nothing changed: the record is still the one that fit.
    let kept = store.read(Scope::Global, None, "acme.hello").unwrap();
    assert_eq!(kept.values.len(), 7);
    assert!(!kept.values.contains_key("k7"));
    // And there is still room for a small key, so a refusal does not wedge the record.
    store
        .update(Scope::Global, None, "acme.hello", change("small", json!(1)))
        .unwrap();
}

/// The layer's guarantee, and the reason this is on it: a record a newer Yavin wrote is set
/// aside with its bytes untouched rather than overwritten or refused for ever.
#[test]
fn a_record_from_a_newer_yavin_is_set_aside_and_not_written_over() {
    let dir = temp_folder("newer");
    std::fs::create_dir_all(root(&dir).join("global")).unwrap();
    let newer = br#"{"version": 99, "values": {"kept": "by a newer Yavin"}}"#;
    std::fs::write(root(&dir).join("global").join("acme.hello.json"), newer).unwrap();
    let store = ExtensionStateStore::new(root(&dir));

    // This Yavin starts from an empty record rather than reading keys it cannot understand.
    assert!(store
        .read(Scope::Global, None, "acme.hello")
        .unwrap()
        .values
        .is_empty());
    store
        .update(Scope::Global, None, "acme.hello", change("mine", json!(1)))
        .unwrap();

    // And the newer record is still on disk, byte for byte, under its own version.
    let set_aside: Vec<PathBuf> = std::fs::read_dir(root(&dir).join("global"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().contains(".v99-"))
        .collect();
    assert_eq!(set_aside.len(), 1, "{set_aside:?}");
    assert_eq!(std::fs::read(&set_aside[0]).unwrap(), newer);
}

#[test]
fn nothing_kept_yet_reads_as_an_empty_record() {
    let dir = temp_folder("empty");
    let store = ExtensionStateStore::new(root(&dir));
    let record = store.read(Scope::Global, None, "acme.hello").unwrap();
    assert!(record.values.is_empty());
    assert_eq!(
        store
            .read(Scope::Workspace, Some("ws"), "acme.hello")
            .unwrap()
            .values
            .len(),
        0
    );
}

#[test]
fn removing_an_extensions_state_takes_every_workspace_and_leaves_the_others() {
    let dir = temp_folder("remove-all");
    let store = ExtensionStateStore::new(root(&dir));
    for (scope, workspace) in [
        (Scope::Global, None),
        (Scope::Workspace, Some("ws-one")),
        (Scope::Workspace, Some("ws-two")),
    ] {
        store
            .update(scope, workspace, "acme.hello", change("k", json!(1)))
            .unwrap();
        store
            .update(scope, workspace, "acme.other", change("k", json!(1)))
            .unwrap();
    }
    assert_eq!(store.remove_all("acme.hello").unwrap(), 3);
    assert!(store
        .read(Scope::Global, None, "acme.hello")
        .unwrap()
        .values
        .is_empty());
    assert_eq!(
        store
            .read(Scope::Workspace, Some("ws-one"), "acme.other")
            .unwrap()
            .values
            .get("k"),
        Some(&json!(1)),
        "another extension's state is not touched"
    );
    assert_eq!(
        store.remove_all("acme.hello").unwrap(),
        0,
        "and removing it again finds nothing"
    );
}

#[test]
fn a_name_that_is_not_a_name_is_refused_rather_than_escaped() {
    let dir = temp_folder("names");
    let store = ExtensionStateStore::new(root(&dir));
    for bad in [
        "../escape",
        "a/b",
        "",
        ".hidden",
        "with space",
        "C:\\absolute",
    ] {
        assert!(
            store
                .update(Scope::Global, None, bad, change("k", json!(1)))
                .is_err(),
            "{bad} was accepted"
        );
        assert!(
            store.read(Scope::Global, None, bad).is_err(),
            "{bad} was read"
        );
    }
    for bad in ["../escape", "ws/other"] {
        assert!(
            store
                .update(
                    Scope::Workspace,
                    Some(bad),
                    "acme.hello",
                    change("k", json!(1))
                )
                .is_err(),
            "{bad} was accepted as a workspace"
        );
    }
}

#[test]
fn a_key_longer_than_the_limit_is_refused_and_changes_nothing() {
    let dir = temp_folder("long-key");
    let store = ExtensionStateStore::new(root(&dir));
    store
        .update(Scope::Global, None, "acme.hello", change("kept", json!(1)))
        .unwrap();
    assert!(store
        .update(
            Scope::Global,
            None,
            "acme.hello",
            change(&"k".repeat(MAX_KEY + 1), json!(1)),
        )
        .is_err());
    assert!(store
        .update(Scope::Global, None, "acme.hello", change("", json!(1)))
        .is_err());
    assert_eq!(
        store
            .read(Scope::Global, None, "acme.hello")
            .unwrap()
            .values
            .get("kept"),
        Some(&json!(1))
    );
}
