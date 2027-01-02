; GraphQL entity extraction queries

; Object type definitions
(object_type_definition
  (name) @class.name) @class.def

; Interface type definitions
(interface_type_definition
  (name) @class.name) @class.def

; Enum type definitions
(enum_type_definition
  (name) @class.name) @class.def

; Input object type definitions
(input_object_type_definition
  (name) @class.name) @class.def

; Union type definitions
(union_type_definition
  (name) @class.name) @class.def

(scalar_type_definition (name) @class.name) @class.def
(directive_definition (name) @class.name) @class.def

[(object_type_definition
   (name) @owner
   (fields_definition (field_definition (name) @method.name) @method.def))
 (interface_type_definition
   (name) @owner
   (fields_definition (field_definition (name) @method.name) @method.def))
 (input_object_type_definition
   (name) @owner
   (input_fields_definition (input_value_definition (name) @var.name) @var.def))
 (enum_type_definition
   (name) @owner
   (enum_values_definition (enum_value_definition (enum_value (name) @var.name)) @var.def))]
