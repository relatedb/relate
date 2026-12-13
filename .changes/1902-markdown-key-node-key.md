### Fixed

- A markdown store now refuses a node that lacks its label's key (the property its file is named after) at the statement that creates it or clears the key. Before, the write committed and every later writable run failed at the checkpoint until the key was set. A store opened after this upgrade replaces the old implicit uniqueness constraint with a node key automatically.
