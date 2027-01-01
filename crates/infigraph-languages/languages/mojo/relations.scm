; Mojo relationship extraction queries for infigraph

; Function/method calls
(call
  function: (identifier) @call.func) @call.site

; Method calls on objects (obj.method())
(call
  function: (attribute
    object: (_) @call.receiver
    attribute: (identifier) @call.func)) @call.site

; Import statements: import foo
(import_statement
  name: (dotted_name) @import.module)

; From imports: from foo import bar
(import_from_statement
  module_name: (dotted_name) @import.module)

; Relative from-imports: from .foo import bar / from ..pkg.foo import bar
(import_from_statement
  module_name: (relative_import
    (dotted_name) @import.module))

; Class inheritance: class Foo(Bar)
(class_definition
  name: (identifier) @inherit.child
  superclasses: (argument_list
    (expression) @inherit.parent))

; Struct trait conformance: struct Foo(SomeTrait, OtherTrait)
(struct_definition
  name: (identifier) @inherit.child
  traits: (argument_list
    (expression) @inherit.parent))

; Trait inheritance: trait Foo(Bar)
(trait_definition
  name: (identifier) @inherit.child
  traits: (argument_list
    (expression) @inherit.parent))

; Decorator on a function: @decorator def func()
(decorated_definition
  (decorator (identifier) @decorates.target)
  definition: (function_definition
    name: (identifier) @decorates.source))

; Decorator on a struct: @decorator struct Foo
(decorated_definition
  (decorator (identifier) @decorates.target)
  definition: (struct_definition
    name: (identifier) @decorates.source))

; Decorator on a class: @decorator class Foo
(decorated_definition
  (decorator (identifier) @decorates.target)
  definition: (class_definition
    name: (identifier) @decorates.source))
