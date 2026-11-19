use serde::{Deserialize, Serialize};

/// One pinned member: `member` of any object whose DAP `type` is `type_name`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PinKey {
    #[serde(rename = "type")]
    type_name: String,
    member: String,
}

#[derive(Serialize, Deserialize)]
struct StoredPins {
    pins: Vec<PinKey>,
}

/// The pinned members of a project, in the order they were pinned. Stored as JSON:
/// `{"pins":[{"type":"DebugVarsApp.Person","member":"Name"}]}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pins {
    keys: Vec<PinKey>,
}

impl Pins {
    /// Malformed text, a wrong shape or empty text give no pins. Duplicates keep their first position.
    pub fn from_json(text: &str) -> Pins {
        let Ok(stored) = serde_json_lenient::from_str::<StoredPins>(text) else {
            return Pins::default();
        };
        let mut keys: Vec<PinKey> = Vec::with_capacity(stored.pins.len());
        for key in stored.pins {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        Pins { keys }
    }

    pub fn to_json(&self) -> serde_json_lenient::Result<String> {
        serde_json_lenient::to_string(&StoredPins {
            pins: self.keys.clone(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn is_pinned(&self, type_name: &str, member: &str) -> bool {
        self.position(type_name, member).is_some()
    }

    /// True when at least one member of `type_name` is pinned.
    pub fn has_pins_for(&self, type_name: &str) -> bool {
        self.keys.iter().any(|key| key.type_name == type_name)
    }

    /// Pins or unpins; true means "now pinned". A new pin goes last.
    pub fn toggle(&mut self, type_name: &str, member: &str) -> bool {
        if let Some(position) = self.position(type_name, member) {
            self.keys.remove(position);
            false
        } else {
            self.keys.push(PinKey {
                type_name: type_name.to_string(),
                member: member.to_string(),
            });
            true
        }
    }

    pub fn clear(&mut self) {
        self.keys.clear();
    }

    /// Permutation of `0..members.len()`: pinned members first in pin order (the first member with a
    /// pinned name), then the others in their original order. `None` parent type gives the identity.
    pub fn order(&self, parent_type: Option<&str>, members: &[&str]) -> Vec<usize> {
        let mut order = Vec::with_capacity(members.len());
        if let Some(parent_type) = parent_type {
            for key in self.keys.iter().filter(|key| key.type_name == parent_type) {
                if let Some(index) = members.iter().position(|member| *member == key.member)
                    && !order.contains(&index)
                {
                    order.push(index);
                }
            }
        }
        let unpinned: Vec<usize> = (0..members.len())
            .filter(|index| !order.contains(index))
            .collect();
        order.extend(unpinned);
        order
    }

    /// `{Name = "Ada", Id = 42}`: the pinned members of `type_name` that are in `members`
    /// (name, value) and have a non-empty value, in pin order. `None` when none of them is present.
    pub fn summary(&self, type_name: &str, members: &[(&str, &str)]) -> Option<String> {
        let parts: Vec<String> = self
            .keys
            .iter()
            .filter(|key| key.type_name == type_name)
            .filter_map(|key| {
                members
                    .iter()
                    .find(|(name, _)| *name == key.member)
                    .filter(|(_, value)| !value.is_empty())
                    .map(|(name, value)| format!("{name} = {value}"))
            })
            .collect();
        (!parts.is_empty()).then(|| format!("{{{}}}", parts.join(", ")))
    }

    fn position(&self, type_name: &str, member: &str) -> Option<usize> {
        self.keys
            .iter()
            .position(|key| key.type_name == type_name && key.member == member)
    }
}

/// False for `[0]` style indexer rows, whose name means a position, not a member, and for empty names.
pub fn is_pinnable_member(name: &str) -> bool {
    !name.is_empty() && !(name.starts_with('[') && name.ends_with(']'))
}

/// True when `value` says nothing beyond the type: empty, equal to the type, or `{type}`.
pub fn is_bare_type_name(value: &str, type_name: &str) -> bool {
    value.is_empty()
        || value == type_name
        || value
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .is_some_and(|inner| inner == type_name)
}

/// `: int` for the muted suffix; `None` without a type, with an empty type, or when `is_bare_type_name`.
pub fn type_suffix(value: &str, type_name: Option<&str>) -> Option<String> {
    let type_name = type_name.filter(|type_name| !type_name.is_empty())?;
    (!is_bare_type_name(value, type_name)).then(|| format!(": {type_name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    // Real: DAP `variables` answers of both adapters for the DebugVarsApp console app, captured by
    // /Users/matheussantos/Projects/zed-dotnet-plan/design/proof/W6b/dap/w6b_probe.py, source file
    // /Users/matheussantos/Projects/zed-dotnet-plan/design/fixtures/W6b/dap.sharpdbg.children-tree.json
    // (the program is the synthetic /Users/matheussantos/Projects/zed-dotnet-plan/fixtures/DebugVarsApp).
    const SHARPDBG_TREE: &str = include_str!("../fixtures/w6b/dap.sharpdbg.children-tree.json");
    // Real: same capture with netcoredbg, source file
    // /Users/matheussantos/Projects/zed-dotnet-plan/design/fixtures/W6b/dap.netcoredbg.children-tree.json
    const NETCOREDBG_TREE: &str = include_str!("../fixtures/w6b/dap.netcoredbg.children-tree.json");

    const PERSON: &str = "DebugVarsApp.Person";
    const ADDRESS: &str = "DebugVarsApp.Address";

    #[derive(Deserialize)]
    struct Row {
        name: String,
        value: String,
        #[serde(rename = "type", default)]
        type_name: Option<String>,
    }

    fn tree(text: &str) -> HashMap<String, Vec<Row>> {
        serde_json_lenient::from_str(text).expect("fixture is a path to rows map")
    }

    fn row<'a>(tree: &'a HashMap<String, Vec<Row>>, path: &str, name: &str) -> &'a Row {
        tree[path]
            .iter()
            .find(|row| row.name == name)
            .expect("fixture row")
    }

    fn names<'a>(tree: &'a HashMap<String, Vec<Row>>, path: &str) -> Vec<&'a str> {
        tree[path].iter().map(|row| row.name.as_str()).collect()
    }

    fn members<'a>(tree: &'a HashMap<String, Vec<Row>>, path: &str) -> Vec<(&'a str, &'a str)> {
        tree[path]
            .iter()
            .map(|row| (row.name.as_str(), row.value.as_str()))
            .collect()
    }

    fn pins(keys: &[(&str, &str)]) -> Pins {
        let mut pins = Pins::default();
        for (type_name, member) in keys {
            pins.toggle(type_name, member);
        }
        pins
    }

    fn suffix_of(tree: &HashMap<String, Vec<Row>>, path: &str, name: &str) -> Option<String> {
        let row = row(tree, path, name);
        type_suffix(&row.value, row.type_name.as_deref())
    }

    #[test]
    fn type_suffix_is_shown_after_a_plain_value() {
        let sharpdbg = tree(SHARPDBG_TREE);
        assert_eq!(
            suffix_of(&sharpdbg, "order", "Id"),
            Some(": int".to_string())
        );
    }

    #[test]
    fn type_suffix_is_hidden_when_the_value_is_the_type() {
        for text in [SHARPDBG_TREE, NETCOREDBG_TREE] {
            let tree = tree(text);
            assert_eq!(suffix_of(&tree, "order/Buyer", "Manager"), None);
        }
    }

    #[test]
    fn type_suffix_is_kept_for_a_debugger_display_value() {
        let sharpdbg = tree(SHARPDBG_TREE);
        assert_eq!(row(&sharpdbg, "order", "Tag").value, "\"LBL-7\" x3");
        assert_eq!(
            suffix_of(&sharpdbg, "order", "Tag"),
            Some(": DebugVarsApp.Label".to_string())
        );
    }

    #[test]
    fn type_suffix_is_kept_for_collection_counts() {
        let sharpdbg = tree(SHARPDBG_TREE);
        assert_eq!(
            suffix_of(&sharpdbg, "order", "People"),
            Some(": System.Collections.Generic.List<DebugVarsApp.Person>".to_string())
        );
    }

    #[test]
    fn type_suffix_without_a_type_is_none() {
        // Synthetic: variables as an adapter that sends no `type` would send them.
        assert_eq!(type_suffix("9", None), None);
        assert_eq!(type_suffix("9", Some("")), None);
        // Real: the `Raw View` row of sharpdbg has an empty value and an empty type.
        let sharpdbg = tree(SHARPDBG_TREE);
        assert_eq!(suffix_of(&sharpdbg, "order/People", "Raw View"), None);
    }

    #[test]
    fn is_bare_type_name_table() {
        // Synthetic table.
        let cases = [
            ("", "T", true),
            ("T", "T", true),
            ("{T}", "T", true),
            ("{ T }", "T", false),
            ("{U}", "T", false),
            ("Count = 2", "T", false),
        ];
        for (value, type_name, expected) in cases {
            assert_eq!(
                is_bare_type_name(value, type_name),
                expected,
                "value {value:?} type {type_name:?}"
            );
        }
    }

    #[test]
    fn pins_toggle_adds_last_and_removes() {
        // Synthetic.
        let mut pins = Pins::default();
        assert!(pins.toggle("A", "x"));
        assert!(pins.toggle("A", "y"));
        assert!(pins.toggle("B", "x"));
        assert_eq!(
            pins.keys
                .iter()
                .map(|key| (key.type_name.as_str(), key.member.as_str()))
                .collect::<Vec<_>>(),
            [("A", "x"), ("A", "y"), ("B", "x")]
        );
        assert!(!pins.toggle("A", "x"));
        assert_eq!(
            pins.keys
                .iter()
                .map(|key| (key.type_name.as_str(), key.member.as_str()))
                .collect::<Vec<_>>(),
            [("A", "y"), ("B", "x")]
        );
        pins.clear();
        assert!(pins.is_empty());
    }

    #[test]
    fn pins_are_keyed_by_type_and_member() {
        let sharpdbg = tree(SHARPDBG_TREE);
        let buyer_type = row(&sharpdbg, "order", "Buyer").type_name.as_deref();
        let home_type = row(&sharpdbg, "order/Buyer", "Home").type_name.as_deref();
        assert_eq!(buyer_type, Some(PERSON));
        assert_eq!(home_type, Some(ADDRESS));

        let pins = pins(&[(PERSON, "Name")]);
        assert!(pins.is_pinned(PERSON, "Name"));
        assert!(!pins.is_pinned(ADDRESS, "Name"));
        assert!(!pins.is_pinned(PERSON, "Id"));
        assert!(pins.has_pins_for(PERSON));
        assert!(!pins.has_pins_for(ADDRESS));
    }

    #[test]
    fn order_puts_pinned_first_in_pin_order_and_keeps_the_rest() {
        let sharpdbg = tree(SHARPDBG_TREE);
        let member_names = names(&sharpdbg, "order/Buyer");
        assert_eq!(member_names, ["Id", "Name", "Age", "Home", "Manager"]);
        let pins = pins(&[(PERSON, "Name"), (PERSON, "Id")]);
        assert_eq!(pins.order(Some(PERSON), &member_names), [1, 0, 2, 3, 4]);
    }

    #[test]
    fn order_is_identity_without_pins_type_or_match() {
        let sharpdbg = tree(SHARPDBG_TREE);
        let member_names = names(&sharpdbg, "order/Buyer");
        let identity: Vec<usize> = (0..member_names.len()).collect();

        assert_eq!(Pins::default().order(Some(PERSON), &member_names), identity);
        let pinned = pins(&[(PERSON, "Name")]);
        assert_eq!(pinned.order(None, &member_names), identity);
        assert_eq!(pinned.order(Some(ADDRESS), &member_names), identity);
        let missing = pins(&[(PERSON, "Nope")]);
        assert_eq!(missing.order(Some(PERSON), &member_names), identity);
    }

    #[test]
    fn order_applies_to_every_instance_of_the_type() {
        let sharpdbg = tree(SHARPDBG_TREE);
        let pins = pins(&[(PERSON, "Name"), (PERSON, "Id")]);
        let buyer = names(&sharpdbg, "order/Buyer");
        let manager = names(&sharpdbg, "order/Buyer/Manager");
        assert_eq!(
            pins.order(Some(PERSON), &buyer),
            pins.order(Some(PERSON), &manager)
        );
        assert_eq!(pins.order(Some(PERSON), &manager), [1, 0, 2, 3, 4]);
    }

    #[test]
    fn summary_lists_pinned_values_in_pin_order() {
        let sharpdbg = tree(SHARPDBG_TREE);
        let pins = pins(&[(PERSON, "Name"), (PERSON, "Id")]);
        assert_eq!(
            pins.summary(PERSON, &members(&sharpdbg, "order/Buyer")),
            Some("{Name = \"Ada\", Id = 42}".to_string())
        );
    }

    #[test]
    fn summary_works_on_netcoredbg_members() {
        let netcoredbg = tree(NETCOREDBG_TREE);
        let pins = pins(&[(PERSON, "Name"), (PERSON, "Id")]);
        assert_eq!(
            pins.summary(PERSON, &members(&netcoredbg, "order/Buyer")),
            Some("{Name = \"Ada\", Id = 42}".to_string())
        );
    }

    #[test]
    fn summary_skips_members_the_object_does_not_have() {
        let sharpdbg = tree(SHARPDBG_TREE);
        let pins = pins(&[(PERSON, "Name"), (PERSON, "Nope")]);
        assert_eq!(
            pins.summary(PERSON, &members(&sharpdbg, "order/Buyer")),
            Some("{Name = \"Ada\"}".to_string())
        );
    }

    #[test]
    fn summary_is_none_when_no_pinned_member_is_present_or_empty() {
        let netcoredbg = tree(NETCOREDBG_TREE);
        let list_type = "System.Collections.Generic.List<DebugVarsApp.Person>";
        let pins = pins(&[(list_type, "Name")]);
        assert_eq!(
            pins.summary(list_type, &members(&netcoredbg, "order/People")),
            None
        );
        // Synthetic: the pinned member is present with an empty value.
        let empty_value = self::pins(&[("A", "x")]);
        assert_eq!(empty_value.summary("A", &[("x", "")]), None);
    }

    #[test]
    fn summary_is_none_for_another_type() {
        let sharpdbg = tree(SHARPDBG_TREE);
        let pins = pins(&[(PERSON, "Name")]);
        assert_eq!(
            pins.summary(ADDRESS, &members(&sharpdbg, "order/Buyer/Home")),
            None
        );
    }

    #[test]
    fn is_pinnable_member_rejects_indexers_and_empty() {
        let sharpdbg = tree(SHARPDBG_TREE);
        let people = names(&sharpdbg, "order/People");
        assert!(!is_pinnable_member(people[0]));
        assert!(is_pinnable_member("Name"));
        // Synthetic.
        assert!(!is_pinnable_member(""));
    }

    #[test]
    fn pins_json_round_trips_in_order() {
        // Synthetic.
        let pins = pins(&[(PERSON, "Name"), (ADDRESS, "Street")]);
        let json = pins.to_json().unwrap();
        assert_eq!(
            json,
            r#"{"pins":[{"type":"DebugVarsApp.Person","member":"Name"},{"type":"DebugVarsApp.Address","member":"Street"}]}"#
        );
        assert_eq!(Pins::from_json(&json), pins);
    }

    #[test]
    fn pins_json_garbage_gives_no_pins() {
        // Synthetic.
        for text in ["", "nonsense", "[]", r#"{"pins":[{"type":1}]}"#] {
            assert_eq!(Pins::from_json(text), Pins::default(), "text {text:?}");
        }
    }

    #[test]
    fn pins_json_duplicates_keep_first() {
        // Synthetic.
        let text = r#"{"pins":[{"type":"A","member":"x"},{"type":"A","member":"y"},{"type":"A","member":"x"}]}"#;
        let pins = Pins::from_json(text);
        assert_eq!(pins.keys.len(), 2);
        assert_eq!(pins.keys[0].member, "x");
        assert_eq!(pins.keys[1].member, "y");
    }

    #[test]
    fn pins_json_round_trips_awkward_type_and_member_names() {
        // Synthetic: a generic type with a comma and a space, and a member with a quote and a backslash.
        let awkward = pins(&[
            (
                "System.Collections.Generic.Dictionary<string, int>",
                "a\"b\\c",
            ),
            ("Ünï.Cödé", "名前"),
        ]);
        assert_eq!(Pins::from_json(&awkward.to_json().unwrap()), awkward);
    }

    #[test]
    fn order_is_a_permutation_when_member_names_repeat() {
        // Synthetic: two members share a name (a shadowed field and its property can do this).
        let pins = pins(&[("T", "x")]);
        let order = pins.order(Some("T"), &["a", "x", "b", "x"]);
        assert_eq!(order, vec![1, 0, 2, 3]);
        let mut sorted = order;
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
    }

    #[test]
    fn order_of_no_members_is_empty() {
        assert!(pins(&[("T", "x")]).order(Some("T"), &[]).is_empty());
    }

    #[test]
    fn summary_skips_a_pinned_member_with_an_empty_value() {
        // Synthetic.
        let pins = pins(&[("T", "a"), ("T", "b")]);
        assert_eq!(
            pins.summary("T", &[("a", ""), ("b", "2")]),
            Some("{b = 2}".to_string())
        );
        assert_eq!(pins.summary("T", &[("a", ""), ("b", "")]), None);
    }

    #[test]
    fn type_suffix_is_kept_for_null_and_empty_collections() {
        // Synthetic: `null` and `Count = 0` say something other than the type name.
        assert_eq!(
            type_suffix("null", Some("DebugVarsApp.Person")),
            Some(": DebugVarsApp.Person".to_string())
        );
        assert_eq!(
            type_suffix("Count = 0", Some("System.Collections.Generic.List<int>")),
            Some(": System.Collections.Generic.List<int>".to_string())
        );
    }

    #[test]
    fn is_bare_type_name_needs_the_whole_type() {
        // Synthetic.
        assert!(!is_bare_type_name(
            "{DebugVarsApp.Person} extra",
            "DebugVarsApp.Person"
        ));
        assert!(!is_bare_type_name(
            "{DebugVarsApp.Pers}",
            "DebugVarsApp.Person"
        ));
        assert!(is_bare_type_name(
            "{System.Collections.Generic.List<int>}",
            "System.Collections.Generic.List<int>"
        ));
    }
}
