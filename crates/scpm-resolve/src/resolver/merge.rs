use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

/// One resolved artifact before conversion into [`super::ResolvedArtifact`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub group: String,
    pub artifact: String,
    pub version: String,
    pub classifier: Option<String>,
    pub extension: String,
    pub url: String,
    pub file: PathBuf,
    pub repository: String,
    pub systems: Option<Vec<String>>,
}

/// The lock key of an entry: `group:artifact:version[:classifier][@extension]`.
pub(crate) fn entry_key(e: &Entry) -> String {
    let classifier = e.classifier.as_deref().filter(|c| !c.is_empty()).map(|c| format!(":{c}")).unwrap_or_default();
    let ext = if e.extension == "jar" { String::new() } else { format!("@{}", e.extension) };
    format!("{}:{}:{}{classifier}{ext}", e.group, e.artifact, e.version)
}

/// Canonical merge of per-system classpaths (design §5.4):
///
/// - entries are identified by `entry_key` (`group:artifact:version[:classifier][@extension]`);
/// - Kahn topological sort over the union of per-system orders;
/// - ready entries tie-break by earliest position in the first sorted system, then key.
///
/// Returns `Ok(merged)` with `systems: Some(...)` on entries absent from at least one system, or
/// `Err(per_system)` when a cross-system order cycle prevents a single merged list.
pub(crate) fn merge(per_system: BTreeMap<String, Vec<Entry>>) -> Result<Vec<Entry>, BTreeMap<String, Vec<Entry>>> {
    let systems: Vec<String> = per_system.keys().cloned().collect();
    let lists: BTreeMap<String, Vec<Entry>> = systems
        .iter()
        .map(|s| {
            let mut seen = HashSet::new();
            let dedup: Vec<Entry> = per_system[s].iter().filter(|e| seen.insert(entry_key(e))).cloned().collect();
            (s.clone(), dedup)
        })
        .collect();

    let mut entry_of: HashMap<String, Entry> = HashMap::new();
    let mut presence: HashMap<String, Vec<String>> = HashMap::new();
    let mut successors: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut indegree: HashMap<String, usize> = HashMap::new();

    for (s, list) in &lists {
        let mut keys = Vec::with_capacity(list.len());
        for e in list {
            let k = entry_key(e);
            entry_of.entry(k.clone()).or_insert_with(|| e.clone());
            presence.entry(k.clone()).or_default().push(s.clone());
            indegree.entry(k.clone()).or_insert(0);
            keys.push(k);
        }
        for pair in keys.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if successors.entry(a.clone()).or_default().insert(b.clone()) {
                *indegree.entry(b.clone()).or_insert(0) += 1;
            }
        }
    }

    let first_index: HashMap<String, usize> = systems
        .first()
        .map(|s| lists[s].iter().enumerate().map(|(idx, e)| (entry_key(e), idx)).collect())
        .unwrap_or_default();
    let rank = |k: &str| -> usize { first_index.get(k).copied().unwrap_or(usize::MAX) };

    let mut ready: BTreeSet<(usize, String)> =
        indegree.iter().filter(|&(_, &deg)| deg == 0).map(|(k, _)| (rank(k), k.clone())).collect();

    let mut out = Vec::with_capacity(entry_of.len());
    while let Some((_, next)) = ready.pop_first() {
        out.push(next.clone());
        if let Some(succs) = successors.get(&next) {
            for s in succs {
                let deg = indegree.get_mut(s).expect("successor present in indegree");
                *deg -= 1;
                if *deg == 0 {
                    ready.insert((rank(s), s.clone()));
                }
            }
        }
    }

    if out.len() < entry_of.len() {
        let per = lists
            .into_iter()
            .map(|(s, list)| {
                let cleaned = list.into_iter().map(|e| Entry { systems: None, ..e }).collect();
                (s, cleaned)
            })
            .collect();
        Err(per)
    } else {
        Ok(out
            .into_iter()
            .map(|k| {
                let mut e = entry_of.remove(&k).expect("key present");
                let mut on = presence.remove(&k).unwrap_or_default();
                on.sort();
                e.systems = (on.len() < systems.len()).then_some(on);
                e
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(coord: &str) -> Entry {
        let mut parts = coord.split(':');
        let group = parts.next().unwrap().to_string();
        let artifact = parts.next().unwrap().to_string();
        let version = parts.next().unwrap().to_string();
        Entry {
            group,
            artifact,
            version,
            classifier: None,
            extension: "jar".into(),
            url: format!("https://repo.example/{coord}.jar"),
            file: PathBuf::from(format!("/{coord}.jar")),
            repository: "central".into(),
            systems: None,
        }
    }

    #[test]
    fn merges_orders_and_annotates_partial_entries() {
        let per = BTreeMap::from([
            ("linux-x86_64".into(), vec![e("g:a:1"), e("g:lin:1"), e("g:b:1")]),
            ("macos-aarch64".into(), vec![e("g:a:1"), e("g:mac:1"), e("g:b:1")]),
        ]);
        let merged = merge(per).unwrap();
        let keys: Vec<(String, Option<Vec<String>>)> = merged.into_iter().map(|x| (entry_key(&x), x.systems)).collect();
        assert_eq!(
            keys,
            vec![
                ("g:a:1".into(), None),
                ("g:lin:1".into(), Some(vec!["linux-x86_64".into()])),
                ("g:mac:1".into(), Some(vec!["macos-aarch64".into()])),
                ("g:b:1".into(), None),
            ]
        );
    }

    #[test]
    fn falls_back_to_by_system_on_cycle() {
        let per = BTreeMap::from([
            ("linux-x86_64".into(), vec![e("g:a:1"), e("g:b:1")]),
            ("macos-aarch64".into(), vec![e("g:b:1"), e("g:a:1")]),
        ]);
        let err = merge(per).unwrap_err();
        assert_eq!(err["linux-x86_64"].iter().map(entry_key).collect::<Vec<_>>(), ["g:a:1", "g:b:1"]);
        assert_eq!(err["macos-aarch64"].iter().map(entry_key).collect::<Vec<_>>(), ["g:b:1", "g:a:1"]);
    }

    #[test]
    fn preserves_each_systems_exact_order_and_tie_breaks_by_first_system_then_key() {
        // Projection order per system matches each system's own input order, regardless of map insertion.
        let linux_list = vec![e("g:common:1"), e("g:linux:1"), e("g:tail:1")];
        let win_list = vec![e("g:win:1"), e("g:common:1"), e("g:tail:1")];
        let per =
            BTreeMap::from([("windows-x86_64".into(), win_list.clone()), ("linux-x86_64".into(), linux_list.clone())]);
        let merged = merge(per).unwrap();
        let proj = |sys: &str| -> Vec<String> {
            merged
                .iter()
                .filter(|item| item.systems.as_ref().is_none_or(|s| s.iter().any(|x| x == sys)))
                .map(entry_key)
                .collect()
        };
        assert_eq!(proj("linux-x86_64"), ["g:common:1", "g:linux:1", "g:tail:1"]);
        assert_eq!(proj("windows-x86_64"), ["g:win:1", "g:common:1", "g:tail:1"]);

        // Ties: earliest in sorted first system ("a-sys"), absent ones after, then smallest key.
        let tied = BTreeMap::from([
            ("b-sys".into(), vec![e("g:m:1"), e("g:a:1")]),
            ("a-sys".into(), vec![e("g:b:1"), e("g:c:1")]),
        ]);
        let keys: Vec<String> = merge(tied).unwrap().into_iter().map(|x| entry_key(&x)).collect();
        // g:b:1 (pos 0 in a-sys), g:c:1 (pos 1 in a-sys), then g:m:1 / g:a:1 (absent in a-sys; g:a < g:m by key after g:m? Wait: m must precede a due to b-sys edge m -> a!)
        assert_eq!(keys, ["g:b:1", "g:c:1", "g:m:1", "g:a:1"]);
    }
}
