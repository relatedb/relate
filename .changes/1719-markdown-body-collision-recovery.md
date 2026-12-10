### Changed

- A markdown vault note that carries a body property both as a
  frontmatter key and as a body section still refuses to open, but the
  error now names both carriers and the key to remove (an empty body
  property is kept in frontmatter as `name: ""`, so filling its section
  in by hand needs that key deleted). The vault guide says the same.
