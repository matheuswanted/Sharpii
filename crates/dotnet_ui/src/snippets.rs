use std::path::Path;

use gpui::App;
use snippet_provider::SnippetRegistry;
use util::ResultExt as _;

/// Bundled Rider/Visual Studio C# snippets registered under language scope `csharp`.
pub const CSHARP_SNIPPETS_JSON: &str = include_str!("csharp_snippets.json");

/// Registers built-in C# snippets into the global [`SnippetRegistry`] if initialized.
pub fn init(cx: &mut App) {
    if let Some(registry) = SnippetRegistry::try_global(cx) {
        registry
            .register_snippets(Path::new("dotnet_ui/csharp.json"), CSHARP_SNIPPETS_JSON)
            .log_err();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use fs::FakeFs;
    use gpui::TestAppContext;
    use snippet_provider::{
        SnippetProvider, SnippetRegistry, file_to_snippets, format::VsSnippetsFile,
    };

    use super::*;

    #[test]
    fn bundled_csharp_snippets_parse_cleanly() {
        let raw_map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(CSHARP_SNIPPETS_JSON).expect("valid C# snippet JSON object");
        let expected_count = raw_map.len();
        assert!(expected_count >= 27);

        let parsed: VsSnippetsFile =
            serde_json::from_str(CSHARP_SNIPPETS_JSON).expect("valid C# snippet JSON");
        let snippets: Vec<_> = file_to_snippets(parsed, Path::new("dotnet_ui/csharp.json"))
            .collect::<anyhow::Result<Vec<_>>>()
            .expect("all bundled C# snippets parse cleanly");
        assert_eq!(snippets.len(), expected_count);
    }

    #[gpui::test]
    fn init_registers_bundled_csharp_snippets_under_csharp_scope(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            SnippetRegistry::init_global(cx);
            init(cx);

            let provider = SnippetProvider::new(fs, BTreeSet::new(), cx);
            let snippets = provider
                .read(cx)
                .snippets_for(Some("csharp".to_owned()), cx);
            let prefixes: BTreeSet<String> = snippets
                .iter()
                .flat_map(|snippet| snippet.prefix.iter().cloned())
                .collect();

            for required in [
                "prop",
                "propi",
                "propg",
                "propr",
                "propfull",
                "propa",
                "ctor",
                "class",
                "interface",
                "record",
                "struct",
                "enum",
                "cw",
                "foreach",
                "for",
                "forr",
                "if",
                "else",
                "try",
                "tryf",
                "switch",
                "using",
                "lock",
                "region",
                "fact",
                "afact",
                "theory",
            ] {
                assert!(
                    prefixes.contains(required),
                    "missing bundled C# snippet prefix '{required}'"
                );
            }
        });
    }
}
