; Improved C# highlights for tree-sitter-c-sharp >= 0.24 (post 485f0ba).
; Order matters: for the same node the LATER pattern wins, so general rules come first.

; ---------- base ----------
(identifier) @variable
(implicit_parameter) @variable.parameter

; ---------- literals / comments ----------
[(real_literal) (integer_literal)] @number
[
  (character_literal) (string_literal) (raw_string_literal) (verbatim_string_literal)
  (interpolated_string_expression) (interpolation_start) (interpolation_quote)
] @string
(escape_sequence) @string.escape
[(boolean_literal) (null_literal)] @constant.builtin
(comment) @comment

; ---------- tokens ----------
[";" "." "," ".."] @punctuation.delimiter
[
  "--" "-" "-=" "&" "&=" "&&" "+" "++" "+=" "<" "<=" "<<" "<<=" "=" "==" "!" "!=" "=>"
  ">" ">=" ">>" ">>=" ">>>" ">>>=" "|" "|=" "||" "?" "??" "??=" "^" "^=" "~" "*" "*=" "/" "/="
  "%" "%=" ":"
] @operator
["(" ")" "[" "]" "{" "}" (interpolation_brace)] @punctuation.bracket

; ---------- keywords ----------
[(modifier) "this" (implicit_type)] @keyword
[
  "add" "alias" "as" "base" "catch" "checked" "class" "default" "delegate" "enum" "event"
  "explicit" "extern" "finally" "global" "implicit" "interface" "is" "lock" "namespace"
  "notnull" "operator" "params" "remove" "sizeof" "stackalloc" "static" "struct" "try"
  "typeof" "unchecked" "using" "new" "await" "in" "get" "set" "when" "out" "ref" "from"
  "where" "select" "record" "init" "with" "let" "unsafe" "var" "required" "scoped" "file"
] @keyword
[
  "if" "else" "switch" "case" "for" "foreach" "while" "do" "return" "break" "continue"
  "goto" "throw" "yield"
] @keyword.control
(negated_pattern "not" @keyword)
(and_pattern "and" @keyword)
(or_pattern "or" @keyword)
(scoped_type "scoped" @keyword)

(predefined_type) @type.builtin

; ---------- directives (file-based apps, preprocessor) ----------
(shebang_directive) @keyword
(ignored_directive "#:" @keyword)
(directive_kind) @keyword
(directive_name) @variable
(directive_separator) @punctuation.delimiter
(directive_value) @string

; ---------- namespaces ----------
(using_directive (qualified_name (identifier) @namespace))
(using_directive (qualified_name (qualified_name (identifier) @namespace)))
(using_directive (qualified_name (qualified_name (qualified_name (identifier) @namespace))))
(using_directive (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace)))))
(using_directive (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace))))))
(using_directive (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace)))))))
(namespace_declaration name: (qualified_name (identifier) @namespace))
(namespace_declaration name: (qualified_name (qualified_name (identifier) @namespace)))
(namespace_declaration name: (qualified_name (qualified_name (qualified_name (identifier) @namespace))))
(namespace_declaration name: (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace)))))
(namespace_declaration name: (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace))))))
(namespace_declaration name: (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace)))))))
(file_scoped_namespace_declaration name: (qualified_name (identifier) @namespace))
(file_scoped_namespace_declaration name: (qualified_name (qualified_name (identifier) @namespace)))
(file_scoped_namespace_declaration name: (qualified_name (qualified_name (qualified_name (identifier) @namespace))))
(file_scoped_namespace_declaration name: (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace)))))
(file_scoped_namespace_declaration name: (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace))))))
(file_scoped_namespace_declaration name: (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (qualified_name (identifier) @namespace)))))))
(using_directive (identifier) @namespace)
(namespace_declaration name: (identifier) @namespace)
(file_scoped_namespace_declaration name: (identifier) @namespace)
(using_directive name: (identifier) @type)
(using_directive "static" (qualified_name name: (identifier) @type))
(using_directive "static" (identifier) @type)

; ---------- types: declarations ----------
(class_declaration name: (identifier) @type)
(struct_declaration name: (identifier) @type)
(record_declaration name: (identifier) @type)
(enum_declaration name: (identifier) @type)
(delegate_declaration name: (identifier) @type)
(interface_declaration name: (identifier) @type.interface)
(type_parameter name: (identifier) @type.parameter)
(type_parameter_constraints_clause . (identifier) @type.parameter)
(constructor_declaration name: (identifier) @constructor)
(destructor_declaration name: (identifier) @constructor)

; ---------- types: use sites ----------
(_ type: (identifier) @type)
(_ type: (qualified_name name: (identifier) @type))
(_ type: (qualified_name qualifier: (identifier) @type))
(_ returns: (identifier) @type)
(_ returns: (qualified_name name: (identifier) @type))
(generic_name (identifier) @type)
(type_argument_list (identifier) @type)
(type_argument_list (qualified_name name: (identifier) @type))
(base_list (identifier) @type)
(base_list (qualified_name name: (identifier) @type))
(primary_constructor_base_type type: (identifier) @type)
(as_expression right: (identifier) @type)
(is_expression right: (identifier) @type)
(declaration_pattern type: (identifier) @type)
(recursive_pattern type: (identifier) @type)
(constant_pattern (identifier) @type (#match? @type "^[A-Z]"))
(type_pattern (identifier) @type)
(cast_expression type: (identifier) @type)
(typeof_expression type: (identifier) @type)
(nullable_type (identifier) @type)
(array_type type: (identifier) @type)
(tuple_element type: (identifier) @type)
(parameter type: (identifier) @type)
(catch_declaration type: (identifier) @type)
(object_creation_expression type: (identifier) @type)
(object_creation_expression type: (generic_name (identifier) @type))
; names that look like types by convention
(_ type: (identifier) @type.interface (#match? @type.interface "^I[A-Z][a-z]"))
(base_list (identifier) @type.interface (#match? @type.interface "^I[A-Z][a-z]"))
(type_argument_list (identifier) @type.interface (#match? @type.interface "^I[A-Z][a-z]"))
(parameter type: (identifier) @type.interface (#match? @type.interface "^I[A-Z][a-z]"))
(type_parameter_constraints_clause (type_parameter_constraint type: (identifier) @type.interface (#match? @type.interface "^I[A-Z][a-z]")))

; ---------- attributes ----------
(attribute name: (identifier) @attribute)
(attribute name: (qualified_name name: (identifier) @attribute))
(attribute name: (generic_name (identifier) @attribute))

; ---------- members: declarations ----------
(method_declaration name: (identifier) @function.method)
(local_function_statement name: (identifier) @function)
(operator_declaration "operator" (_) @operator)
(property_declaration name: (identifier) @property)
(event_declaration name: (identifier) @property)
(variable_declarator name: (identifier) @variable)
(field_declaration (variable_declaration (variable_declarator name: (identifier) @property)))
(event_field_declaration (variable_declaration (variable_declarator name: (identifier) @property)))
(enum_member_declaration name: (identifier) @constant)
(parameter name: (identifier) @variable.parameter)
(foreach_statement left: (identifier) @variable)
(catch_declaration name: (identifier) @variable)
(labeled_statement (identifier) @label)
(goto_statement (identifier) @label)

; ---------- members: references ----------
; PascalCase receiver of a member access is usually a type or a namespace (static access)
(member_access_expression expression: (identifier) @type (#match? @type "^[A-Z][A-Za-z0-9]*$"))
(member_access_expression expression: (member_access_expression expression: (identifier) @namespace (#match? @namespace "^(System|Microsoft|Newtonsoft|Amazon|Stripe|Xunit|Moq|FluentAssertions|NSubstitute|Serilog)$")))
(member_access_expression name: (identifier) @property)
(member_access_expression name: (identifier) @constant (#match? @constant "^[A-Z][A-Z0-9_]+$"))
(conditional_access_expression (member_binding_expression name: (identifier) @property))
(member_binding_expression name: (identifier) @property)
(initializer_expression (assignment_expression left: (identifier) @property))
(with_initializer (assignment_expression left: (identifier) @property))
(argument name: (identifier) @variable.parameter)
(attribute_argument name: (identifier) @property)
; underscore-prefixed names are fields by convention
((identifier) @variable.member (#match? @variable.member "^_[A-Za-z]"))
; ALL_CAPS names are constants
((identifier) @constant (#match? @constant "^[A-Z][A-Z0-9_]+$"))

; ---------- calls (win over the member rules above) ----------
(invocation_expression function: (identifier) @function)
(invocation_expression function: (generic_name (identifier) @function))
(invocation_expression function: (member_access_expression name: (identifier) @function.method))
(invocation_expression function: (member_access_expression name: (generic_name (identifier) @function.method)))
(invocation_expression function: (conditional_access_expression (member_binding_expression name: (identifier) @function.method)))
(invocation_expression function: (member_binding_expression name: (identifier) @function.method))
(object_creation_expression type: (identifier) @constructor)
