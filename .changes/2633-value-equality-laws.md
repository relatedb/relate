### Notes

- A generated test ties the engine's equalities together: `=`, `eq_non_null`, the `ORDER BY` order and the `DISTINCT`/`GROUP BY` key must call the same two values equal (NaN, `null` and named-zone datetimes excepted). It would have caught the path-equality bug (a stored NaN made a path unequal to itself) the day it was introduced.
