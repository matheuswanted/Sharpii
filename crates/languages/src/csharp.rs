use settings::SemanticTokenRules;

pub(crate) fn semantic_token_rules() -> SemanticTokenRules {
    let content = grammars::get_file("csharp/semantic_token_rules.json")
        .expect("missing csharp/semantic_token_rules.json");
    let json = std::str::from_utf8(&content.data).expect("invalid utf-8 in semantic_token_rules");
    settings::parse_json_with_comments::<SemanticTokenRules>(json)
        .expect("failed to parse csharp semantic_token_rules.json")
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::future::Future;
    use std::path::PathBuf;
    use std::sync::Arc;

    use futures::FutureExt as _;
    use gpui::{AppContext as _, AsyncApp, TestAppContext};
    use language::{
        Buffer, DebuggerTextObject, LanguageConfig, LanguageMatcher, LanguageName, LanguageQueries,
        LanguageRegistration, LanguageRegistrationStatus, LanguageRegistry, LanguageServerName,
        LoadedLanguage, LspAdapter, LspAdapterDelegate, LspInstaller,
    };
    use lsp::LanguageServerBinary;
    use settings::SettingsStore;
    use unindent::Unindent;

    struct FakeExtensionLspAdapter {
        server_name: &'static str,
    }

    impl LspInstaller for FakeExtensionLspAdapter {
        type BinaryVersion = ();

        async fn fetch_latest_server_version(
            &self,
            _: &Arc<dyn LspAdapterDelegate>,
            _: bool,
            _: &mut AsyncApp,
        ) -> anyhow::Result<Self::BinaryVersion> {
            unreachable!()
        }

        fn fetch_server_binary(
            &self,
            _: (),
            _: PathBuf,
            _: &Arc<dyn LspAdapterDelegate>,
        ) -> impl Send + Future<Output = anyhow::Result<LanguageServerBinary>> + use<> {
            async { unreachable!() }
        }

        async fn cached_server_binary(
            &self,
            _: PathBuf,
            _: &dyn LspAdapterDelegate,
        ) -> Option<LanguageServerBinary> {
            None
        }
    }

    #[async_trait::async_trait(?Send)]
    impl LspAdapter for FakeExtensionLspAdapter {
        fn name(&self) -> LanguageServerName {
            LanguageServerName(self.server_name.into())
        }

        fn is_extension(&self) -> bool {
            true
        }
    }

    #[test]
    fn test_csharp_language_queries_compile_cleanly() {
        let language = crate::language("csharp", tree_sitter_c_sharp::LANGUAGE.into());

        assert_eq!(language.name(), LanguageName::new_static("CSharp"));
        assert_eq!(language.config().grammar.as_deref(), Some("c_sharp"));
        assert!(language.config().debuggers.contains("sharpdbg"));
        assert!(language.config().debuggers.contains("netcoredbg"));
        assert!(
            language
                .grammar()
                .and_then(|grammar| grammar.debug_variables_config())
                .is_some(),
            "CSharp grammar must compile debugger.scm"
        );
    }

    #[test]
    fn test_csharp_semantic_token_rules_parse() {
        let semantic_rules = super::semantic_token_rules();
        assert_eq!(semantic_rules.rules.len(), 14);

        let token_types: HashSet<&str> = semantic_rules
            .rules
            .iter()
            .filter_map(|rule| rule.token_type.as_deref())
            .collect();
        for expected_token_type in [
            "field",
            "constant",
            "controlKeyword",
            "extensionMethod",
            "recordClass",
            "recordStruct",
            "stringVerbatim",
            "stringEscapeCharacter",
        ] {
            assert!(
                token_types.contains(expected_token_type),
                "missing Roslyn semantic token rule for {expected_token_type}"
            );
        }
    }

    #[gpui::test]
    async fn test_csharp_debug_variables_query_captures_and_exclusions(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let language = crate::language("csharp", tree_sitter_c_sharp::LANGUAGE.into());
        let source = r#"
            using System;
            using System.Collections.Generic;

            public class OrderProcessor
            {
                public Order Process(Order inputOrder, Dictionary<string, int> lookup, int limit)
                {
                    var total = 0;
                    var count = limit;
                    foreach (var item in inputOrder.Items)
                    {
                        total += item.Price;
                    }
                    for (int index = 0; index < count; index++)
                    {
                        total += index;
                    }
                    using (var scopeStream = inputOrder.OpenStream())
                    {
                        if (lookup.TryGetValue(inputOrder.Key, out var cachedValue))
                        {
                            total += cachedValue;
                        }
                        if (inputOrder.Payload is string textPayload)
                        {
                            Console.WriteLine(textPayload);
                        }
                        if (inputOrder.Extra is var extraData)
                        {
                            Helper(label: extraData, maxCount: total);
                        }
                    }
                    try
                    {
                        var result = new Order { Customer = inputOrder.Owner, Total = total, status = count };
                        return result;
                    }
                    catch (Exception caughtError)
                    {
                        Console.WriteLine(caughtError);
                        throw;
                    }
                }
            }
        "#
        .unindent();

        let buffer = cx.new(|cx| Buffer::local(source.clone(), cx).with_language(language, cx));
        cx.executor().run_until_parked();

        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let mut variable_names = HashSet::new();
        let mut scope_ranges = Vec::new();

        for (range, capture_kind) in snapshot.debug_variables_query(0..snapshot.len()) {
            match capture_kind {
                DebuggerTextObject::Variable => {
                    let captured_text: String = snapshot.text_for_range(range).collect();
                    variable_names.insert(captured_text);
                }
                DebuggerTextObject::Scope => {
                    scope_ranges.push(range);
                }
            }
        }

        for expected_variable in [
            "inputOrder",
            "lookup",
            "limit",
            "total",
            "count",
            "item",
            "index",
            "scopeStream",
            "cachedValue",
            "textPayload",
            "extraData",
            "result",
            "caughtError",
        ] {
            assert!(
                variable_names.contains(expected_variable),
                "expected debug variable `{expected_variable}` to be captured; got: {variable_names:?}"
            );
        }

        for excluded_identifier in [
            "Items",
            "Price",
            "OpenStream",
            "TryGetValue",
            "Key",
            "Payload",
            "Extra",
            "Owner",
            "WriteLine",
            "label",
            "maxCount",
            "Customer",
            "Total",
            "status",
            "Order",
            "OrderProcessor",
            "Process",
            "Console",
            "Exception",
            "Dictionary",
            "Helper",
            "System",
        ] {
            assert!(
                !variable_names.contains(excluded_identifier),
                "identifier `{excluded_identifier}` must NOT be captured as a debug variable; got: {variable_names:?}"
            );
        }

        let parameter_offset = source
            .find("inputOrder,")
            .expect("parameter should exist in source");
        let return_offset = source
            .find("return result;")
            .expect("return statement should exist in source");
        assert!(
            scope_ranges.iter().any(|scope| {
                scope.contains(&parameter_offset) && scope.contains(&return_offset)
            }),
            "method scope must enclose both method parameters and body"
        );

        let foreach_var_offset = source
            .find("var item in")
            .expect("foreach variable should exist in source");
        let foreach_body_offset = source
            .find("total += item.Price;")
            .expect("foreach body should exist in source");
        assert!(
            scope_ranges.iter().any(|scope| {
                scope.contains(&foreach_var_offset) && scope.contains(&foreach_body_offset)
            }),
            "foreach scope must enclose both loop variable and body"
        );

        let using_var_offset = source
            .find("scopeStream")
            .expect("using variable should exist in source");
        let using_body_offset = source
            .find("lookup.TryGetValue")
            .expect("using body should exist in source");
        assert!(
            scope_ranges.iter().any(|scope| {
                scope.contains(&using_var_offset) && scope.contains(&using_body_offset)
            }),
            "using scope must enclose both resource variable and body"
        );

        let catch_var_offset = source
            .find("caughtError)")
            .expect("catch variable should exist in source");
        let catch_body_offset = source
            .find("Console.WriteLine(caughtError);")
            .expect("catch body should exist in source");
        assert!(
            scope_ranges.iter().any(|scope| {
                scope.contains(&catch_var_offset) && scope.contains(&catch_body_offset)
            }),
            "catch scope must enclose both exception variable and body"
        );
    }

    #[gpui::test]
    async fn test_csharp_native_language_wins_over_extension_while_extension_lsp_attaches(
        cx: &mut TestAppContext,
    ) {
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.register_native_grammars([(
            "c_sharp",
            tree_sitter::Language::from(tree_sitter_c_sharp::LANGUAGE),
        )]);

        let native_config = grammars::load_config("csharp");
        registry.register_language(
            native_config.name.clone(),
            native_config.grammar.clone(),
            native_config.matcher.clone(),
            native_config.hidden,
            None,
            Arc::new(move || {
                let config = native_config.clone();
                async move {
                    Ok(LoadedLanguage {
                        config,
                        queries: grammars::load_queries("csharp"),
                        context_provider: None,
                        toolchain_provider: None,
                        manifest_name: None,
                    })
                }
                .boxed()
            }),
        );

        registry.register_wasm_grammars(vec![(
            Arc::from("c_sharp"),
            PathBuf::from("/extension/grammars/c_sharp.wasm"),
        )]);

        let extension_config = LanguageConfig {
            name: LanguageName::new_static("CSharp"),
            grammar: Some(Arc::from("c_sharp")),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["cs".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        };
        let extension_registration = LanguageRegistration {
            name: extension_config.name.clone(),
            grammar_name: extension_config.grammar.clone(),
            matcher: extension_config.matcher.clone(),
            hidden: false,
            load: Arc::new(move || {
                let config = extension_config.clone();
                async move {
                    Ok(LoadedLanguage {
                        config,
                        queries: LanguageQueries::default(),
                        context_provider: None,
                        toolchain_provider: None,
                        manifest_name: None,
                    })
                }
                .boxed()
            }),
        };

        let update_outcome =
            registry.update_extension_languages(&[], &[], vec![extension_registration]);
        assert_eq!(
            update_outcome.registrations(),
            [LanguageRegistrationStatus::Rejected],
            "native CSharp registration must shadow the csharp extension's language definition"
        );

        registry.register_lsp_adapter(
            LanguageName::new_static("CSharp"),
            Arc::new(FakeExtensionLspAdapter {
                server_name: "roslyn",
            }),
        );

        let loaded_language = registry
            .language_for_name("CSharp")
            .await
            .expect("native CSharp language should load");
        assert_eq!(loaded_language.name(), LanguageName::new_static("CSharp"));
        assert!(loaded_language.config().debuggers.contains("sharpdbg"));
        assert!(
            loaded_language
                .grammar()
                .and_then(|grammar| grammar.debug_variables_config())
                .is_some(),
            "loaded CSharp language must come from the native registration with debugger.scm"
        );

        let adapters = registry.lsp_adapters(&loaded_language.name());
        assert!(
            adapters
                .iter()
                .any(|adapter| adapter.name == LanguageServerName("roslyn".into())),
            "extension-registered roslyn LSP adapter must still resolve for native CSharp"
        );
    }
}
