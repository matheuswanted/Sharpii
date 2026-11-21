; Parameters
(parameter
  name: (identifier) @debug-variable)

(implicit_parameter) @debug-variable

; Local variables (locals, for-loop initializers, using declarations, fixed declarations)
(local_declaration_statement
  (variable_declaration
    (variable_declarator
      name: (identifier) @debug-variable)))

(local_declaration_statement
  (variable_declaration
    (variable_declarator
      "="
      (identifier) @debug-variable
      (#not-match? @debug-variable "^[A-Z]"))))

(for_statement
  initializer: (variable_declaration
    (variable_declarator
      name: (identifier) @debug-variable)))

(for_statement
  initializer: (variable_declaration
    (variable_declarator
      "="
      (identifier) @debug-variable
      (#not-match? @debug-variable "^[A-Z]"))))

(using_statement
  (variable_declaration
    (variable_declarator
      name: (identifier) @debug-variable)))

(using_statement
  (variable_declaration
    (variable_declarator
      "="
      (identifier) @debug-variable
      (#not-match? @debug-variable "^[A-Z]"))))

(using_statement
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(fixed_statement
  (variable_declaration
    (variable_declarator
      name: (identifier) @debug-variable)))

; Deconstruction / tuple patterns
(tuple_pattern
  name: (identifier) @debug-variable)

; Foreach loop variables and collection
(foreach_statement
  left: (identifier) @debug-variable)

(foreach_statement
  right: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Catch variable
(catch_declaration
  name: (identifier) @debug-variable)

; Out-var / inline declaration expressions (e.g. TryGetValue(key, out var value))
(declaration_expression
  name: (identifier) @debug-variable)

; Pattern-matching variables (is T x, var x, recursive/list/parenthesized patterns)
(declaration_pattern
  name: (identifier) @debug-variable)

(var_pattern
  name: (identifier) @debug-variable)

(recursive_pattern
  name: (identifier) @debug-variable)

(list_pattern
  name: (identifier) @debug-variable)

(parenthesized_variable_designation
  name: (identifier) @debug-variable)

; Assignments (exclude object initializers like `new Foo { Prop = val }` by scoping LHS to non-initializer contexts)
(expression_statement
  (assignment_expression
    left: (identifier) @debug-variable
    (#not-match? @debug-variable "^[A-Z]")))

(for_statement
  initializer: (assignment_expression
    left: (identifier) @debug-variable
    (#not-match? @debug-variable "^[A-Z]")))

(for_statement
  update: (assignment_expression
    left: (identifier) @debug-variable
    (#not-match? @debug-variable "^[A-Z]")))

(parenthesized_expression
  (assignment_expression
    left: (identifier) @debug-variable
    (#not-match? @debug-variable "^[A-Z]")))

(lambda_expression
  body: (assignment_expression
    left: (identifier) @debug-variable
    (#not-match? @debug-variable "^[A-Z]")))

(arrow_expression_clause
  (assignment_expression
    left: (identifier) @debug-variable
    (#not-match? @debug-variable "^[A-Z]")))

(assignment_expression
  right: (assignment_expression
    left: (identifier) @debug-variable
    (#not-match? @debug-variable "^[A-Z]")))

(assignment_expression
  right: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Record `with` and anonymous object initializers (value only, never property name)
(with_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(with_initializer
  "="
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(anonymous_object_creation_expression
  "="
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Binary expressions
(binary_expression
  left: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(binary_expression
  right: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Unary expressions
(prefix_unary_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(postfix_unary_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Conditional (ternary) expressions
(conditional_expression
  condition: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(conditional_expression
  consequence: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(conditional_expression
  alternative: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Parenthesized, await, cast, range, ref, checked, is/as/pattern/switch expressions
(parenthesized_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(await_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(cast_expression
  value: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(is_expression
  left: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(as_expression
  left: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(is_pattern_expression
  expression: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(switch_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(switch_expression_arm
  "=>"
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(when_clause
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(catch_filter_clause
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(range_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(ref_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(checked_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Interpolated strings
(interpolation
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Control-flow statements & expression-bodied members
(return_statement
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(yield_statement
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(throw_statement
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(throw_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(if_statement
  condition: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(while_statement
  condition: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(do_statement
  condition: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(for_statement
  condition: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(lock_statement
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(switch_statement
  value: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(arrow_expression_clause
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(lambda_expression
  body: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Receivers (exclude `.Prop` member names and PascalCase static types)
(member_access_expression
  expression: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(member_access_expression
  expression: "this" @debug-variable)

(conditional_access_expression
  condition: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(element_access_expression
  expression: (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Call/indexer/tuple arguments (excludes `arg:` named-argument labels)
(argument
  !name
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(argument
  name: (identifier)
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Collection expressions and array initializers (direct identifier elements only)
(expression_element
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(spread_element
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

(initializer_expression
  (identifier) @debug-variable
  (#not-match? @debug-variable "^[A-Z]"))

; Scopes (enclose method/ctor/lambda/loop/using/catch/switch headers so parameters and scoped locals classify as Local)
(block) @debug-scope
(method_declaration) @debug-scope
(constructor_declaration) @debug-scope
(destructor_declaration) @debug-scope
(operator_declaration) @debug-scope
(conversion_operator_declaration) @debug-scope
(local_function_statement) @debug-scope
(lambda_expression) @debug-scope
(anonymous_method_expression) @debug-scope
(accessor_declaration) @debug-scope
(property_declaration) @debug-scope
(indexer_declaration) @debug-scope
(for_statement) @debug-scope
(foreach_statement) @debug-scope
(using_statement) @debug-scope
(catch_clause) @debug-scope
(switch_section) @debug-scope
(switch_expression_arm) @debug-scope
(compilation_unit) @debug-scope
