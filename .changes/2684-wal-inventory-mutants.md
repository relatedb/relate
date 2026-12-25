### Notes

- Twelve known-missed WAL mutants are now killed and leave the mutation lane's list: behaviour tests drive the segment count, the closed-segment and uncheckpointed flags, and the WAL data size through real rotation and recycle and compare them with the segment files (ADR-1014).
