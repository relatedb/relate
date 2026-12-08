### Notes

- New `isa-baseline` CI lane: the bit kernel executes under qemu's x86-64
  baseline CPU model (SIGILL on any instruction above the baseline) and the
  NEON tier executes as an aarch64 cross-build under qemu's `cortex-a53`
  model. The lane runs in the release build image (digest-pinned in
  `scripts/baseline-env.sh`), because the runner image's glibc is an
  x86-64-v3 rebuild that would trap in `ld.so` at startup under the baseline
  model, and a differential canary proves the model both runs and traps. The
  release artifact also runs a query on the baseline model. The ELF-note
  check alone could not see a raised `target-cpu` or an ungated
  `target_feature` kernel.
