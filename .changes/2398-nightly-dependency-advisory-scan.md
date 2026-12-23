### Notes

- A nightly dependency advisory scan (`dependency-advisories.yml`, 05:00 UTC and on dispatch) now covers every ecosystem the repository ships: cargo-deny over both Cargo locks, osv-scanner over npm, NuGet, Go and Maven plus the Python extras, pip-audit over the same extras, and Trivy over the shipped product image as built from the root Dockerfile (nothing that is not shipped is scanned). Each scanner is pinned by content, triage lives in `deny.toml` and `osv-scanner.toml` with a reason and an expiry per ignore (Trivy findings are fixed in the image, never ignored), each failing step prints why, the fix and the escalation, and a failed scheduled run opens or updates one tracking issue. It replaces the weekly `cargo-deny.yml` schedule; the pull request gates there are unchanged. Dependabot gains `nuget`, `docker`, the fuzz lock, the Bolt example and the pip-audit lock.

### Security

- The product image's build stages (`chef`, `certs`) now run `apk upgrade`, so the build toolchain and CA-bundle stage carry the fixed busybox and OpenSSL packages their pinned base images predate. The shipped `FROM scratch` image contains neither package; the Trivy scan of the built image found no vulnerabilities in it.
