use tree_sitter::{Node, Point};

/// Node kinds that hold their own sequence points: the debugger cannot move the next statement out
/// of one of them, so a `try` outside is not left by a move inside.
const FUNCTION_KINDS: [&str; 9] = [
    "method_declaration",
    "constructor_declaration",
    "destructor_declaration",
    "operator_declaration",
    "conversion_operator_declaration",
    "local_function_statement",
    "lambda_expression",
    "anonymous_method_expression",
    "accessor_declaration",
];

/// Whether moving the next statement from `current` to `target` skips a `finally` block: some `try`
/// statement that has one holds `current` in its `try` block or a `catch` block and `target` outside
/// all of them. `root` is the root node of a C# syntax tree; `current` and `target` are zero-based
/// points of that tree.
pub fn leaves_try_with_finally(root: Node<'_>, current: Point, target: Point) -> bool {
    let mut node = root.descendant_for_point_range(current, current);
    while let Some(candidate) = node {
        if FUNCTION_KINDS.contains(&candidate.kind()) {
            return false;
        }
        if candidate.kind() == "try_statement"
            && let Some(protected) = protected_span(candidate)
            && contains(protected, current)
            && !contains(protected, target)
        {
            return true;
        }
        node = candidate.parent();
    }
    false
}

/// From the start of the `try` block to the end of the last `catch` block; `None` without a
/// `finally` block, because nothing is skipped then.
fn protected_span(try_statement: Node<'_>) -> Option<(Point, Point)> {
    let mut cursor = try_statement.walk();
    let mut has_finally = false;
    let mut start = None;
    let mut end = None;
    for child in try_statement.children(&mut cursor) {
        match child.kind() {
            "block" if start.is_none() => {
                start = Some(child.start_position());
                end = Some(child.end_position());
            }
            "catch_clause" => end = Some(child.end_position()),
            "finally_clause" => has_finally = true,
            _ => {}
        }
    }
    has_finally.then_some((start?, end?))
}

fn contains((start, end): (Point, Point), point: Point) -> bool {
    start <= point && point < end
}

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::{Parser, Tree};

    // Synthetic: the debugger research app of the DAP goto tests,
    // /Users/matheussantos/Projects/zed-dotnet-plan/research/debugger/apps/GotoApp/Program.cs
    const GOTO_APP: &str = include_str!("../fixtures/try.synthetic-GotoApp.cs");
    // Synthetic: hand-written shapes (one-line try, nested, lambda, catch only, catch and finally).
    const SHAPES: &str = include_str!("../fixtures/try.synthetic-shapes.cs");
    // Real: /Users/matheussantos/Projects/zed-dotnet-target/VendorSmart.Core.Common/Email/EmailService.cs
    const EMAIL_SERVICE: &str = include_str!("../fixtures/try.EmailService.cs");
    // Real: /Users/matheussantos/Projects/zed-dotnet-target/VendorCoreApi/Middlewares/AccessKeyMiddleware.cs
    const ACCESS_KEY: &str = include_str!("../fixtures/try.AccessKeyMiddleware.cs");
    // Real: /Users/matheussantos/Projects/zed-dotnet-target/GridSystems.Delorean.VendorBR/Data/DapperLegacyAdapter.cs
    const DAPPER: &str = include_str!("../fixtures/try.DapperLegacyAdapter.cs");

    fn parse(source: &str) -> Tree {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
            .expect("c_sharp grammar");
        parser.parse(source, None).expect("parse")
    }

    /// The point of the only occurrence of `needle` in `source`.
    fn at(source: &str, needle: &str) -> Point {
        let offset = source.find(needle).expect("needle present");
        assert_eq!(
            source.matches(needle).count(),
            1,
            "needle is unique: {needle}"
        );
        let row = source[..offset].matches('\n').count();
        let column = offset - source[..offset].rfind('\n').map_or(0, |index| index + 1);
        Point { row, column }
    }

    fn leaves(source: &str, from: &str, to: &str) -> bool {
        let tree = parse(source);
        leaves_try_with_finally(tree.root_node(), at(source, from), at(source, to))
    }

    #[test]
    fn grammar_parses_the_fixtures() {
        // The grammar of the C# extension that Zed loads at runtime (rev 485f0bae) rejects the
        // collection expression `?? []` of EmailService.cs and recovers with an ERROR node; this crate's
        // grammar (0.24) parses it cleanly. The same tests passed against the extension's grammar, see
        // design/W6a.md decision 2.
        for source in [GOTO_APP, SHAPES, EMAIL_SERVICE, ACCESS_KEY, DAPPER] {
            assert!(!parse(source).root_node().has_error());
        }
    }

    #[test]
    fn try_block_to_after_the_statement_skips_the_finally() {
        assert!(leaves(GOTO_APP, "g = 2;", "Console.WriteLine(\"guarded \""));
    }

    #[test]
    fn try_block_to_before_the_statement_skips_the_finally() {
        assert!(leaves(GOTO_APP, "g = 2;", "int g = 0;"));
    }

    #[test]
    fn moving_inside_the_try_block_skips_nothing() {
        assert!(!leaves(GOTO_APP, "g = 2;", "g = 1;"));
    }

    #[test]
    fn catch_block_to_after_the_statement_skips_the_finally() {
        assert!(leaves(
            GOTO_APP,
            "g = -1;",
            "Console.WriteLine(\"guarded \""
        ));
    }

    #[test]
    fn leaving_the_finally_block_is_not_leaving_the_protected_region() {
        assert!(!leaves(
            GOTO_APP,
            "g += 100;",
            "Console.WriteLine(\"guarded \""
        ));
    }

    #[test]
    fn outside_any_try_nothing_is_skipped() {
        assert!(!leaves(GOTO_APP, "a = a + 10;", "counter = a;"));
    }

    #[test]
    fn a_current_point_in_whitespace_still_finds_the_enclosing_try() {
        // Column 0 of the `g = 2;` row is indentation inside the try block of Guarded().
        let tree = parse(GOTO_APP);
        let indentation = Point {
            row: at(GOTO_APP, "g = 2;").row,
            column: 0,
        };
        let after = at(GOTO_APP, "Console.WriteLine(\"guarded \"");
        assert!(leaves_try_with_finally(
            tree.root_node(),
            indentation,
            after
        ));
    }

    #[test]
    fn try_without_finally_skips_nothing() {
        assert!(!leaves(SHAPES, "risky();", "afterCatchOnly();"));
        assert!(!leaves(
            EMAIL_SERVICE,
            "return await SendMessageAsync(to, subject, body);",
            "_logger.LogWarning(exception, \"Email to {To} was throttled"
        ));
    }

    #[test]
    fn catch_with_finally_skips_the_finally() {
        assert!(leaves(SHAPES, "handle2();", "afterCatchWithFinally();"));
        assert!(leaves(SHAPES, "risky2();", "afterCatchWithFinally();"));
    }

    #[test]
    fn real_try_finally_in_middleware() {
        assert!(leaves(
            ACCESS_KEY,
            "await _next(httpContext);",
            "var accessKeyData"
        ));
    }

    #[test]
    fn real_try_finally_in_dapper_adapter() {
        assert!(leaves(
            DAPPER,
            "return await foo(conn, transaction);",
            "await conn.DisposeAsync();"
        ));
    }

    #[test]
    fn real_try_with_nested_try_in_finally() {
        let from = "await client.SendMailAsync(message);";
        assert!(leaves(
            EMAIL_SERVICE,
            from,
            "await attachment.DisposeAsync();"
        ));
        assert!(!leaves(
            EMAIL_SERVICE,
            "message.Attachments.Add(attach);",
            from
        ));
        assert!(!leaves(
            EMAIL_SERVICE,
            "await attachment.DisposeAsync();",
            "_logger.LogError(e, \"Error disposing attachment\");"
        ));
    }

    #[test]
    fn leaving_either_of_two_nested_tries_is_found() {
        assert!(leaves(SHAPES, "inner();", "outerAfterInner();"));
        assert!(leaves(SHAPES, "outerAfterInner();", "afterAll();"));
        assert!(leaves(SHAPES, "inner();", "afterAll();"));
    }

    #[test]
    fn columns_tell_apart_blocks_on_one_line() {
        assert!(leaves(SHAPES, "first();", "second();"));
        assert!(!leaves(SHAPES, "second();", "first();"));
    }

    #[test]
    fn moving_inside_a_lambda_does_not_leave_the_enclosing_try() {
        assert!(!leaves(SHAPES, "inLambda();", "afterLambdaTry();"));
        assert!(!leaves(SHAPES, "inLambda();", "alsoInLambda();"));
    }

    // Added by the Test stage (W6a round 1). Synthetic sources, one try per shape.
    const EXTRA: &str = "class C
{
    void InLambda()
    {
        Run(() =>
        {
            try
            {
                inside();
            }
            finally
            {
                cleanup();
            }
            afterInLambdaTry();
        });
    }

    void Filtered()
    {
        try
        {
            work();
        }
        catch (System.Exception e) when (e.Message.Length > 0)
        {
            filtered();
        }
        finally
        {
            done();
        }
        afterFiltered();
    }

    int Property
    {
        get
        {
            try
            {
                return inGetter();
            }
            finally
            {
                getterCleanup();
            }
        }
    }

    void Local()
    {
        try
        {
            outerWork();
            void Inner()
            {
                innerWork();
            }
        }
        finally
        {
            outerCleanup();
        }
        afterLocal();
    }
}
";

    #[test]
    fn a_try_finally_inside_a_lambda_is_left_by_moving_out_of_it() {
        assert!(leaves(EXTRA, "inside();", "afterInLambdaTry();"));
    }

    #[test]
    fn a_catch_with_a_filter_still_belongs_to_the_protected_region() {
        assert!(leaves(EXTRA, "filtered();", "afterFiltered();"));
        assert!(!leaves(EXTRA, "work();", "filtered();"));
    }

    #[test]
    fn a_try_finally_in_a_property_getter_is_found() {
        assert!(leaves(EXTRA, "inGetter();", "getterCleanup();"));
    }

    #[test]
    fn a_local_function_inside_a_try_does_not_leave_the_enclosing_try() {
        assert!(!leaves(EXTRA, "innerWork();", "afterLocal();"));
        assert!(leaves(EXTRA, "outerWork();", "afterLocal();"));
    }

    #[test]
    fn a_point_past_the_end_of_the_file_or_an_empty_file_is_not_an_error() {
        let tree = parse("");
        let origin = Point { row: 0, column: 0 };
        assert!(!leaves_try_with_finally(tree.root_node(), origin, origin));
        let tree = parse(GOTO_APP);
        let past_end = Point {
            row: 10_000,
            column: 10_000,
        };
        assert!(!leaves_try_with_finally(
            tree.root_node(),
            past_end,
            at(GOTO_APP, "g = 2;")
        ));
    }

    #[test]
    fn broken_syntax_does_not_panic_and_still_finds_a_complete_try() {
        let broken = "class C { void M() { try { a(); } finally { b(); } c(); } void N( { ";
        assert!(leaves(broken, "a();", "c();"));
        let unfinished = "class C { void M() { try { a(); } finally";
        let tree = parse(unfinished);
        let _ = leaves_try_with_finally(
            tree.root_node(),
            at(unfinished, "a();"),
            at(unfinished, "class"),
        );
    }
}
