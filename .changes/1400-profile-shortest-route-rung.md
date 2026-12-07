### Changed

- `PROFILE` names the shortest-path route as a `MATCH` clause's rung when it
  answered the clause's `SHORTEST` evaluations: the plan table's details cell
  shows `[kernel shortest-route]` and the structured plan carries
  `KernelRung: "shortest-route"`, where it previously showed `walker`. A
  clause the route declined still shows `walker`.
