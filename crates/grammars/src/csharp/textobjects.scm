; Join up all the comments
(comment)+ @comment.around

; Standard methods
(method_declaration
  body: (_
    "{"
    (_)* @function.inside
    "}")) @function.around

; Constructors
(constructor_declaration
  body: (_
    "{"
    (_)* @function.inside
    "}")) @function.around

; Local functions
(local_function_statement
  body: (_
    "{"
    (_)* @function.inside
    "}")) @function.around

; Standard classes, structs, records, interfaces
(class_declaration
  body: (_
    "{"
    (_)* @class.inside
    "}")) @class.around

(struct_declaration
  body: (_
    "{"
    (_)* @class.inside
    "}")) @class.around

(record_declaration
  body: (_
    "{"
    (_)* @class.inside
    "}")) @class.around

(interface_declaration
  body: (_
    "{"
    (_)* @class.inside
    "}")) @class.around

; Interface / abstract method declarations
(method_declaration) @function.around

; Lambda expressions
(lambda_expression
  body: (_
    "{"?
    (_)* @function.inside
    "}"?)) @function.around
