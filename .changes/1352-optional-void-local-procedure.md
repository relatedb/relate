### Fixed

- `OPTIONAL CALL` of a void local procedure raises the redundant-procedure notification (`03N61`, naming the procedure) instead of the unit-subquery one (`03N62`): the call's origin is carried as a typed fact from the local-callables rewrite to the notification pass. An `OPTIONAL CALL { … }` over a real unit subquery still raises `03N62`.
