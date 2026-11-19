use crate::SourcePosition;

/// The position of the name of the class (or of its method) in `source`, found by reading the text:
/// where `workspace/symbol` of the language server puts it (tested against a real answer). It looks for the namespace declaration, then the
/// first `class|struct|record|interface <Name>` and, for a method, the first `<Method>(` or
/// `<Method><` below it that is not in a `//` comment. Nested classes are found by their own name,
/// partial classes by the file that holds the match. `None` when the file does not hold it.
pub fn find_declaration_in_text(
    source: &str,
    fully_qualified_name: &str,
    method: bool,
) -> Option<SourcePosition> {
    let (type_path, method_name) = if method {
        let (type_path, name) = fully_qualified_name.rsplit_once('.')?;
        (type_path, Some(name))
    } else {
        (fully_qualified_name, None)
    };
    let (namespace, class) = split_type_path(type_path);
    let class = class.split('`').next().unwrap_or(class);
    if class.is_empty() {
        return None;
    }
    if !namespace.is_empty() && !declares_namespace(source, namespace) {
        return None;
    }
    let lines: Vec<&str> = source.lines().collect();
    let (class_line, class_column) = lines
        .iter()
        .enumerate()
        .find_map(|(index, line)| Some((index, class_column(line, class)?)))?;
    let Some(method_name) = method_name else {
        return Some(position(class_line, class_column));
    };
    lines
        .iter()
        .enumerate()
        .skip(class_line)
        .filter(|(_, line)| !line.trim_start().starts_with("//"))
        .find_map(|(index, line)| Some(position(index, method_column(line, method_name)?)))
}

/// `Ns.Outer+Inner` gives (`Ns`, `Inner`); `Ns.Class` gives (`Ns`, `Class`); `Class` gives ("", `Class`).
fn split_type_path(type_path: &str) -> (&str, &str) {
    let (head, nested) = match type_path.split_once('+') {
        Some((head, rest)) => (head, Some(rest)),
        None => (type_path, None),
    };
    let (namespace, outer) = head.rsplit_once('.').unwrap_or(("", head));
    match nested {
        Some(rest) => (namespace, rest.rsplit('+').next().unwrap_or(rest)),
        None => (namespace, outer),
    }
}

fn declares_namespace(source: &str, namespace: &str) -> bool {
    source.lines().any(|line| {
        line.trim_start()
            .strip_prefix("namespace ")
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix(namespace))
            .is_some_and(|rest| !rest.starts_with(is_identifier_character))
    })
}

fn is_identifier_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '.'
}

fn position(line: usize, column: usize) -> SourcePosition {
    SourcePosition {
        line: line as u32,
        character: column as u32,
    }
}

/// UTF-16 column of `name` in the first `class|struct|record|interface <name>` of the line.
fn class_column(line: &str, name: &str) -> Option<usize> {
    if line.trim_start().starts_with("//") {
        return None;
    }
    ["class", "struct", "record", "interface"]
        .iter()
        .find_map(|keyword| {
            let pattern = format!("{keyword} {name}");
            let start = line.match_indices(&pattern).find_map(|(offset, _)| {
                let before = line.get(..offset)?;
                let after = line.get(offset + pattern.len()..)?;
                let boundary_before = !before.ends_with(is_identifier_character);
                let boundary_after = !after.starts_with(is_identifier_character);
                (boundary_before && boundary_after).then_some(offset + keyword.len() + 1)
            })?;
            Some(line.get(..start)?.encode_utf16().count())
        })
}

fn method_column(line: &str, name: &str) -> Option<usize> {
    line.match_indices(name).find_map(|(offset, _)| {
        let before = line.get(..offset)?;
        let after = line.get(offset + name.len()..)?;
        let boundary_before = !before.ends_with(is_identifier_character);
        let opens = after.starts_with('(') || after.starts_with('<');
        (boundary_before && opens).then(|| before.encode_utf16().count())
    })
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    // Real: the source file zed-dotnet-target/VendorSmart.Core.Api.UnitTest/Utils/PhoneNumberUtilsTest.cs.
    // Source: zed-dotnet-plan/design/fixtures/W4/source.PhoneNumberUtilsTest.cs
    const PHONE_SOURCE: &str = include_str!("../fixtures/source.PhoneNumberUtilsTest.cs");
    // Real: Roslyn `workspace/symbol` for the class and one method of that file.
    // Source: design/fixtures/W4/workspace-symbol.roslyn.json (ws_symbol_probe.py)
    const WORKSPACE_SYMBOLS: &str = include_str!("../fixtures/workspace-symbol.roslyn.json");
    // SYNTHETIC: design/fixtures/W1/synthetic-lens-project/{Shapes,FileScoped}.cs
    const SHAPES_SOURCE: &str = include_str!("../fixtures/source.synthetic.Shapes.cs");
    const FILE_SCOPED_SOURCE: &str = include_str!("../fixtures/source.synthetic.FileScoped.cs");

    const PHONE_CLASS: &str = "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest";
    const PHONE_METHOD: &str = "VendorSmart.Core.Api.UnitTest.Utils.PhoneNumberUtilsTest.ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue";

    fn at(line: u32, character: u32) -> SourcePosition {
        SourcePosition { line, character }
    }

    fn workspace_symbol(query: &str) -> SourcePosition {
        let value: serde_json_lenient::Value =
            serde_json_lenient::from_str(WORKSPACE_SYMBOLS).unwrap();
        let start = &value["ready"][query]["result"][0]["location"]["range"]["start"];
        at(
            start["line"].as_u64().unwrap() as u32,
            start["character"].as_u64().unwrap() as u32,
        )
    }

    #[test]
    fn the_text_scan_lands_where_the_language_server_does() {
        assert_eq!(
            find_declaration_in_text(PHONE_SOURCE, PHONE_CLASS, false),
            Some(workspace_symbol("PhoneNumberUtilsTest"))
        );
        assert_eq!(
            find_declaration_in_text(PHONE_SOURCE, PHONE_METHOD, true),
            Some(workspace_symbol(
                "ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue"
            ))
        );
    }

    #[test]
    fn the_text_scan_on_shapes() {
        let find = |name, method| find_declaration_in_text(SHAPES_SOURCE, name, method);
        assert_eq!(find("GlobalNamespaceTests", false), Some(at(4, 13)));
        assert_eq!(
            find("GlobalNamespaceTests.InGlobalNamespace", true),
            Some(at(6, 23))
        );
        assert!(find("Synthetic.Block.Outer+Inner", false).is_some());
        assert!(find("Synthetic.Block.Outer+Inner.NestedMethod", true).is_some());
        assert!(find("Synthetic.Block.GenericTests`1.GenericClassMethod", true).is_some());
        assert!(find("Synthetic.Block.SplitTests.SecondHalf", true).is_some());
        assert_eq!(
            find("Synthetic.Other.Outer", false),
            None,
            "another namespace"
        );
        assert_eq!(find("Synthetic.Block.Missing", false), None);
        assert_eq!(find("Synthetic.Block.Outer.Missing", true), None);
        assert_eq!(find("", false), None);
        assert_eq!(
            find_declaration_in_text(
                FILE_SCOPED_SOURCE,
                "Synthetic.File.Scoped.FileScopedTests.Works",
                true
            )
            .is_some(),
            true
        );
    }

    #[test]
    fn the_text_scan_skips_comments_and_longer_names() {
        let source = "namespace N;\n// class Target\npublic class TargetBase { }\npublic class Target\n{\n    // void Go()\n    void GoFurther() { }\n    void Go() { }\n}\n";
        assert_eq!(
            find_declaration_in_text(source, "N.Target", false),
            Some(at(3, 13))
        );
        assert_eq!(
            find_declaration_in_text(source, "N.Target.Go", true),
            Some(at(7, 9))
        );
        assert_eq!(
            find_declaration_in_text("namespace NN;\nclass T { }", "N.T", false),
            None
        );
    }

    #[test]
    fn the_text_scan_counts_columns_in_utf16() {
        let source =
            "namespace N;\npublic class T { const string S = \"\u{1F600}\"; void M() { } }\n";
        assert_eq!(
            find_declaration_in_text(source, "N.T.M", true),
            Some(at(1, 45))
        );
    }
}
