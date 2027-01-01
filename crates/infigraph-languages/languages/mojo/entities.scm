; Mojo entity extraction queries for infigraph
; Mojo grammar is Python-derived (oaustegard/tree-sitter-mojo on
; tree-sitter-python v0.25), so function/class shapes match Python queries.
; Mojo-specific: `fn` functions share function_definition, `struct`/`trait`
; definitions capture as @class (SymbolKind::Class), `alias`/`comptime`
; declarations capture as @var.

; Top-level function definitions (`fn` and `def`)
(module
  (function_definition
    name: (identifier) @func.name) @func.def)

; Top-level decorated function definitions
(module
  (decorated_definition
    (decorator) @func.decorator
    definition: (function_definition
      name: (identifier) @func.name) @func.def))

; Class definitions
(class_definition
  name: (identifier) @class.name) @class.def

; Decorated class definitions
(module
  (decorated_definition
    (decorator) @class.decorator
    definition: (class_definition
      name: (identifier) @class.name) @class.def))

; Struct definitions (Mojo's primary nominal type)
(struct_definition
  name: (identifier) @class.name) @class.def

; Decorated struct definitions (e.g. @fieldwise_init)
(module
  (decorated_definition
    (decorator) @class.decorator
    definition: (struct_definition
      name: (identifier) @class.name) @class.def))

; Trait definitions
(trait_definition
  name: (identifier) @class.name) @class.def

; Methods inside classes
(class_definition
  body: (block
    (function_definition
      name: (identifier) @method.name) @method.def))

; Methods inside structs
(struct_definition
  body: (block
    (function_definition
      name: (identifier) @method.name) @method.def))

; Methods inside traits (including `...` bodies with no docstring statement)
(trait_definition
  body: (block
    (function_definition
      name: (identifier) @method.name) @method.def))

; Decorated methods inside structs
(struct_definition
  body: (block
    (decorated_definition
      (decorator) @method.decorator
      definition: (function_definition
        name: (identifier) @method.name) @method.def)))

; Test functions (`def`/`fn test_*`)
(module
  (function_definition
    name: (identifier) @test.name
    (#match? @test.name "^test_")) @test.def)

; Module-level `var` declarations
(module
  (variable_declaration
    name: (identifier) @var.name) @var.def)

; Module-level `alias` declarations (type/value aliases)
(module
  (alias_declaration
    name: (identifier) @var.name) @var.def)

; Module-level `comptime` declarations (compile-time constants)
(module
  (comptime_declaration
    name: (identifier) @var.name) @var.def)

; Module-level assignments (variables/constants)
(module
  (expression_statement
    (assignment
      left: (identifier) @var.name)) @var.def)
