### Notes

- Engine: property keys now have their own dictionary with a typed
  `PropKeyId`, and the old shared token interner and untyped `TokenId` are
  gone: labels, relationship types and keys can no longer be confused
  anywhere in the engine (ADR-0900). Internal: no behaviour, disk format or
  API change.
