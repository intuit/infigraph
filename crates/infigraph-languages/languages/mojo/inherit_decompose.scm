; Resolves a compound @inherit.parent/@inherit.child capture (attribute for dotted
; names like pkg.Animal, subscript for Generic[T]-style bases) down to its
; base identifier. Same shapes as Python (the Mojo grammar is Python-derived).
[
  (attribute attribute: (_) @candidate)
  (subscript value: (_) @candidate)
]
