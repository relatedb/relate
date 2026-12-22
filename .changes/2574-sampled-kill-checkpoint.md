### Notes

- The sampled crash-model tier now kills the process inside a checkpoint's
  publication (kill budget 56 mutating calls) and models what the trace shows
  published. It reaches three defects the exhaustive tiers cannot continue
  past: the markdown vault's recovery open losing nodes (or refusing its
  store) after a killed checkpoint under power loss, Parquet's open removing a
  superseded part file before the new manifest's rename is durable, and a
  Parquet checkpoint killed in the store's first publication leaving parts with
  no manifest after a later checkpoint. Each is listed as a sampled-only defect
  on a strict signature (codec, finding kinds, persistence class, exact text,
  the killed checkpoint's epoch), every alternative with its own witness, and
  the list can only shrink. A power cut that stops a run after a killed
  checkpoint passes only when the cut image is itself a listed finding, and is
  counted per ticket. Negative controls refuse each weakened listing condition,
  and a crafted finding injected into a real sampled run is red.
