use super::*;
use scpm_model::lockfile::ArtifactLock;
use serde_json::json;

// A POM-only cycle with repeated roots. One context suppresses a -> b
// but still reaches b through its own root, so the removal must be explicit.
fn fixture(children: bool, reverse: bool) -> LockedFetch {
    let edge = |target: usize| {
        json!({"target":target,"declared_version":"1","requested_version":"1",
        "management":null,"requested_version_scheme":null,"satisfaction":"Satisfied"})
    };
    let selection = |name: &str| {
        json!({"module":{"organization":"g","name":name,"attributes":{}},
        "constraint":"1","version":"1","version_scheme":null,"source":"Reconciled"})
    };
    let node = |selection: usize, edges: Vec<_>| {
        json!({"selection":selection,"configuration":"default(runtime)",
        "publication":{"name":"","ty":"","extension":"","classifier":""},"exclusions":[],
        "transitive":true,"optional":null,"children":edges})
    };
    let mut nodes = vec![
        node(0, if children { vec![edge(usize::from(!reverse))] } else { vec![] }),
        node(1, vec![edge(usize::from(reverse))]),
    ];
    if reverse {
        nodes.reverse();
    }
    serde_json::from_value(json!({"resolution":{"format":1,
        "environment":{"os":{"arch":"amd64","families":["unix"],"name":"linux","version":null},
        "jdk":"25","profiles":null,"default_configuration":"default(runtime)"},
        "selections":[selection("a"),selection("b")],
        "roots":[edge(0),edge(1),edge(0)],"nodes":nodes},"publications":[]}))
    .unwrap()
}

fn contexts() -> Captures {
    let one = |fetch| BTreeMap::from([("linux-x86_64".into(), fetch)]);
    Captures::from([
        ("app:compile".into(), one(fixture(true, false))),
        ("app:runtime".into(), one(fixture(true, true))),
        ("app:plugins".into(), one(fixture(false, false))),
        ("boot:tool".into(), one(fixture(true, false))),
    ])
}

#[test]
fn restores_cycles_empty_replacements_repeated_roots_and_conflicting_orders() {
    let original = contexts();
    for layout in [Layout::Duplicate, Layout::Whole, Layout::Shared] {
        let yaml = encode(&original, layout).unwrap();
        let actual = decode(&yaml).unwrap();
        assert_eq!(actual, original);
        assert_eq!(encode(&actual, layout).unwrap(), yaml);
    }
    let yaml = encode(&original, Layout::Shared).unwrap();
    let doc: Fragment = serde_yaml_ng::from_str(&yaml).unwrap();
    assert_eq!(doc.nodes.len(), 2);
    assert_eq!(doc.common.len(), 2);
    assert_eq!(doc.groups.len(), 3);
    let plugins = doc.groups.iter().find(|g| g.contexts.contains_key("app:plugins")).unwrap();
    assert_eq!(plugins.graph.children.len(), 1);
    assert!(plugins.graph.children.values().next().unwrap().is_empty());
}

#[test]
fn incremental_repacking_matches_clean_after_add_replace_and_remove() {
    let original = contexts();
    let mut partial = original.clone();
    partial.remove("app:compile");
    partial.insert("old".into(), original["app:runtime"].clone());
    partial.insert("app:plugins".into(), original["app:runtime"].clone());
    let mut restored = decode(&encode(&partial, Layout::Shared).unwrap()).unwrap();
    restored.remove("old");
    for key in ["app:plugins", "app:compile"] {
        restored.insert(key.into(), original[key].clone());
    }
    assert_eq!(encode(&restored, Layout::Shared).unwrap(), encode(&original, Layout::Shared).unwrap());
}

#[test]
fn indexed_round_trip_rejects_a_changed_lock_and_keeps_non_jar_nodes() {
    let mut lock = Lockfile { lockfile_version: 1, ..Default::default() };
    lock.artifacts.insert("g:a:1".into(), ArtifactLock { repo: "local".into(), sha256: "a".repeat(64), size: 1 });
    let data = contexts();
    let yaml = encode_for_lock(&data, &lock).unwrap();
    assert!(!yaml.contains("g:a:1"));
    assert!(yaml.contains("g:b:1"));
    assert_eq!(decode_for_lock(&yaml, &lock).unwrap(), data);
    assert!(decode(&yaml).is_err());
    lock.artifacts.get_mut("g:a:1").unwrap().size += 1;
    assert!(decode_for_lock(&yaml, &lock).is_err());
}

#[test]
fn rejects_missing_nodes_unreachable_records_repeated_contexts_and_future_formats() {
    let yaml = encode(&contexts(), Layout::Shared).unwrap();
    let mutate = |edit: fn(&mut Fragment)| {
        let mut doc: Fragment = serde_yaml_ng::from_str(&yaml).unwrap();
        edit(&mut doc);
        assert!(decode(&serde_yaml_ng::to_string(&doc).unwrap()).is_err());
    };
    mutate(|doc| doc.format += 1);
    mutate(|doc| {
        doc.nodes.pop_first();
    });
    mutate(|doc| {
        doc.common.insert("unknown".into(), vec![]);
    });
    mutate(|doc| {
        doc.groups[0].contexts.insert("app:plugins".into(), vec![]);
    });
    mutate(|doc| {
        doc.groups[0].contexts.insert("another".into(), vec!["unknown".into()]);
    });
}

#[test]
fn colliding_and_repeated_nodes_have_separate_references() {
    let a = Definition::Jar("g:a:1".into());
    let b = Definition::Jar("g:b:1".into());
    let base = abbreviation(&a).unwrap();
    let mut table = BTreeMap::from([(base.clone(), b.clone())]);
    let mut seen = BTreeSet::new();
    let first = reference(&mut table, &mut seen, a.clone()).unwrap();
    let second = reference(&mut table, &mut seen, a.clone()).unwrap();
    assert_ne!(first, second);
    assert_eq!(table[&base], b);
    assert_eq!(table[&first], a);
    assert_eq!(table[&second], a);
}
