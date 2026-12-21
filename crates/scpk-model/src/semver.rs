//! Maven version ordering (`ComparableVersion`).

use std::cmp::Ordering;
use std::fmt;

/// A version compared the way Maven's `ComparableVersion` does (a total order): `.` and `-`
/// separate items and each `-` (or a switch between digits and letters) opens a nested list;
/// numbers compare numerically, qualifiers by rank (`alpha < beta < milestone < rc < snapshot <
/// release < sp < other`, others lexically), with `a`/`b`/`m` before a digit and `cr` as
/// aliases. At one position, a number beats a nested list, which beats a qualifier.
#[derive(Debug, Clone)]
pub struct MavenVersion {
    raw: String,
    items: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    /// Decimal digits without leading zeros (`0` is `"0"`), compared by length then text.
    Int(String),
    /// A lower-cased qualifier with Maven's aliases applied (`ga`/`final`/`release` → ``).
    Str(String),
    List(Vec<Item>),
}

impl Item {
    fn int(digits: &str) -> Item {
        let trimmed = digits.trim_start_matches('0');
        Item::Int(if trimmed.is_empty() { "0".to_string() } else { trimmed.to_string() })
    }

    fn string(value: &str, followed_by_digit: bool) -> Item {
        let value = match value {
            "a" if followed_by_digit => "alpha",
            "b" if followed_by_digit => "beta",
            "m" if followed_by_digit => "milestone",
            "ga" | "final" | "release" => "",
            "cr" => "rc",
            other => other,
        };
        Item::Str(value.to_string())
    }

    fn parse(is_digit: bool, text: &str) -> Item {
        if is_digit { Item::int(text) } else { Item::string(text, false) }
    }

    /// `0`, the release qualifier and an empty list are no-ops at the end of a list.
    fn is_null(&self) -> bool {
        match self {
            Item::Int(n) => n == "0",
            Item::Str(s) => s.is_empty(),
            Item::List(l) => l.is_empty(),
        }
    }

    /// How the item compares with an absent one (a release with nothing more).
    fn cmp_absent(&self) -> Ordering {
        match self {
            Item::Int(n) => {
                if n == "0" {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }
            }
            Item::Str(s) => comparable_qualifier(s).cmp(&RELEASE_RANK.to_string()),
            Item::List(l) => l.iter().map(Item::cmp_absent).find(|o| o.is_ne()).unwrap_or(Ordering::Equal),
        }
    }
}

fn cmp_item(a: &Item, b: &Item) -> Ordering {
    match (a, b) {
        (Item::Int(x), Item::Int(y)) => x.len().cmp(&y.len()).then_with(|| x.cmp(y)),
        (Item::Int(_), _) => Ordering::Greater,
        (_, Item::Int(_)) => Ordering::Less,
        (Item::Str(x), Item::Str(y)) => comparable_qualifier(x).cmp(&comparable_qualifier(y)),
        (Item::Str(_), Item::List(_)) => Ordering::Less,
        (Item::List(_), Item::Str(_)) => Ordering::Greater,
        (Item::List(x), Item::List(y)) => cmp_lists(x, y),
    }
}

fn cmp_lists(a: &[Item], b: &[Item]) -> Ordering {
    for i in 0..a.len().max(b.len()) {
        let ord = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => cmp_item(x, y),
            (Some(x), None) => x.cmp_absent(),
            (None, Some(y)) => y.cmp_absent().reverse(),
            (None, None) => Ordering::Equal,
        };
        if ord.is_ne() {
            return ord;
        }
    }
    Ordering::Equal
}

/// Maven's sort key for a qualifier: its rank as a digit, or `7-<qualifier>` for unknown ones.
fn comparable_qualifier(q: &str) -> String {
    const ORDER: [&str; 7] = ["alpha", "beta", "milestone", "rc", "snapshot", "", "sp"];
    match ORDER.iter().position(|o| *o == q) {
        Some(i) => i.to_string(),
        None => format!("{}-{q}", ORDER.len()),
    }
}

/// Drops trailing no-op items (`1.0.0` → `1`, `1-final` → `1`), also before a nested list.
fn normalize(list: &mut Vec<Item>) {
    let mut i = list.len();
    while i > 0 {
        i -= 1;
        if list[i].is_null() {
            list.remove(i);
        } else if !matches!(list[i], Item::List(_)) {
            break;
        }
    }
}

const RELEASE_RANK: u8 = 5;

impl MavenVersion {
    /// Parses like Maven's `ComparableVersion.parseVersion`.
    pub fn parse(raw: &str) -> MavenVersion {
        let version = raw.to_ascii_lowercase();
        // The innermost open list is last; each nested list ends up as its parent's last item.
        let mut stack: Vec<Vec<Item>> = vec![Vec::new()];
        let mut is_digit = false;
        let mut start = 0;
        for (i, c) in version.char_indices() {
            let list = stack.last_mut().expect("the root list");
            match c {
                '.' | '-' => {
                    list.push(if i == start { Item::int("0") } else { Item::parse(is_digit, &version[start..i]) });
                    start = i + 1;
                    if c == '-' {
                        stack.push(Vec::new());
                    }
                }
                c if c.is_ascii_digit() => {
                    if !is_digit && i > start {
                        // A qualifier after `.` is nested like one after `-` (Maven 3.9:
                        // `1.0.rc1` == `1.0-rc1`); after `-` the list is still empty.
                        if !list.is_empty() {
                            stack.push(Vec::new());
                        }
                        stack.last_mut().expect("the root list").push(Item::string(&version[start..i], true));
                        start = i;
                        stack.push(Vec::new());
                    }
                    is_digit = true;
                }
                _ => {
                    if is_digit && i > start {
                        list.push(Item::int(&version[start..i]));
                        start = i;
                        stack.push(Vec::new());
                    }
                    is_digit = false;
                }
            }
        }
        if version.len() > start {
            // A terminal `.X` qualifier is nested like `-X` (Maven 3.9: `1.0.sp` == `1.0-sp`).
            if !is_digit && !stack.last().expect("the root list").is_empty() {
                stack.push(Vec::new());
            }
            stack.last_mut().expect("the root list").push(Item::parse(is_digit, &version[start..]));
        }
        let mut items = stack.pop().expect("the root list");
        normalize(&mut items);
        while let Some(mut parent) = stack.pop() {
            parent.push(Item::List(items));
            normalize(&mut parent);
            items = parent;
        }
        MavenVersion { raw: raw.to_string(), items }
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for MavenVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl PartialEq for MavenVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for MavenVersion {}

impl PartialOrd for MavenVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MavenVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_lists(&self.items, &other.items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> MavenVersion {
        MavenVersion::parse(s)
    }

    #[test]
    fn maven_ordering() {
        let ordered = [
            "1.0-alpha1",
            "1.0-beta2",
            "1.0-M1",
            "1.0-RC1",
            "1.0-RC2",
            "1.0-SNAPSHOT",
            "1.0",
            "1.0-sp1",
            "1.0-jre",
            "1.0.1",
            "1.1",
            "1.10",
            "2.0.0-RC1",
            "2.0.0",
        ];
        for w in ordered.windows(2) {
            assert!(v(w[0]) < v(w[1]), "{} < {}", w[0], w[1]);
        }
        assert_eq!(v("1.0"), v("1.0.0"));
        assert_eq!(v("1.0"), v("1.0-final"));
    }

    #[test]
    fn ordering_is_total() {
        // `1 < 1-sp`, `1.0-rc1 < 1` and `1-sp > 1.0-rc1` used to form a cycle.
        let corpus = [
            "1",
            "1-sp",
            "1.0-rc1",
            "1.0-RC2",
            "1.0-cr2",
            "1.0.0-RC1",
            "1.0-jre",
            "1.0.1",
            "1-1",
            "1.0-1",
            "1-sp1",
            "1.0-alpha",
            "1.0-a1",
            "1-b2",
            "1.0-M1",
            "1.0-SNAPSHOT",
            "1.0-final",
            "1.0.0",
            "1.1",
            "1.0-foo",
            "1.0-bar",
            "1.0.0.1",
            "1.0-0",
            "2",
            "2.0-rc1",
            "0.9",
            "1-ga",
            "1.0-sp-1",
            "1.0rc1",
            "1.0.jre7",
            "1.0.sp",
            "1.0.foo",
            "1.0.rc1",
            "1.0.sp2",
            "1.0.foo3",
            "2.0.M1",
            "1.2.3+4-abc",
        ];
        let vs: Vec<MavenVersion> = corpus.iter().map(|s| v(s)).collect();
        for a in &vs {
            for b in &vs {
                assert_eq!(a.cmp(b), b.cmp(a).reverse(), "{a} vs {b}");
                for c in &vs {
                    if a <= b && b <= c {
                        assert!(a <= c, "{a} <= {b} <= {c}");
                    }
                }
            }
        }
    }

    #[test]
    fn qualifiers_follow_maven() {
        assert!(v("1.0-RC2") > v("1.0.0-RC1"));
        assert_eq!(v("1.0-cr1"), v("1.0-rc1"), "cr is an alias of rc");
        assert!(v("1.0-cr2") >= v("1.0-rc1"));
        assert!(v("1.0-cr1") >= v("1.0-rc1"));
        assert_eq!(v("1.0-a1"), v("1.0-alpha1"));
        assert!(v("1.0-foo") < v("1.0-goo"), "unknown qualifiers sort lexically");
        // A terminal dotted qualifier is the hyphenated one.
        assert_eq!(v("1.0.sp"), v("1.0-sp"));
        assert_eq!(v("1.0.0.foo"), v("1.0-foo"));
        // So is a dotted qualifier followed by digits.
        assert_eq!(v("1.0.rc1"), v("1.0-rc1"));
        assert_eq!(v("1.0.jre7"), v("1.0-jre7"));
        assert!(v("1.0.rc1") < v("1.0"));
    }
}
