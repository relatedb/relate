### Notes

- A node's property vectors are now charged to the graph memory account by
  their real allocated capacity (ADR-0908). A store restored from a
  checkpoint is accounted at its smaller exact-fit footprint instead of the
  reserved ladder, so the memory ceiling admits the headroom it actually
  has; live-built stores are unchanged.
