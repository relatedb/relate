### Notes

- A node's property vectors now clone at their policy capacity (exact stays
  exact, grown records stay on the reserved ladder), and ADR-0908 is
  accepted. No byte figure moves yet; the capacity-based charge follows in
  later slices.
