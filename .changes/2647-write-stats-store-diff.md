### Notes

- A generated test now checks a write statement's reported counters (nodes, relationships, labels, properties created, deleted, added, removed, set) against a diff of the store before and after, including writes aimed at ids the store does not hold. It would have caught the label counted on a missing node.
