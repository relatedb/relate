#!/usr/bin/env bash
# Assemble and publish the Android archive (ADR-0750). An AAR is a zip with a
# fixed layout, so no Gradle or Android SDK is involved: the classes are the
# Java client's own build output (never a fork), the natives are the release
# legs' libraries.
#
#   android-aar.sh assemble --natives DIR --out DIR
#       DIR/arm64-v8a/librelate_ffi.so and DIR/x86_64/librelate_ffi.so, plus
#       clients/java/target/ built (mvn package -Pcentral-publish: classes,
#       sources and javadoc jars). Writes OUT/relate-android-<v>.aar and the
#       stamped OUT/relate-android-<v>.pom, -sources.jar, -javadoc.jar.
#   android-aar.sh publish --out DIR [--dry-run]
#       Signs OUT's files, bundles them in the Central Portal layout and
#       uploads the bundle (autoPublish, like the Java jars, ADR-0630). The
#       GPG key is already imported; MAVEN_GPG_PASSPHRASE,
#       MAVEN_CENTRAL_USERNAME and MAVEN_CENTRAL_TOKEN come from the env.
#       --dry-run stops after the signed bundle is built.
#
# Env: ANDROID_API (default 26, the manifest's minSdkVersion, ADR-0750 §6).
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
JAVA="$REPO/clients/java"
ANDROID_API="${ANDROID_API:-26}"
GROUP_PATH="ai/relatedb"
ARTIFACT="relate-android"
PORTAL="https://central.sonatype.com/api/v1/publisher"

pom_version() { # first <version> in a pom, or the version of an artifactId
  python3 - "$JAVA/pom.xml" "$1" <<'PY'
import re, sys
text = open(sys.argv[1]).read()
key = sys.argv[2]
if key == "project":
    print(re.search(r"<artifactId>relate</artifactId>\s*<version>([^<]+)</version>", text).group(1))
else:
    print(re.search(r"<artifactId>%s</artifactId>\s*<version>([^<]+)</version>" % re.escape(key), text).group(1))
PY
}

# One checksum helper for both GNU and BSD hosts: `digest md5|sha1 FILE`.
digest() {
  python3 -c 'import hashlib,sys; print(hashlib.new(sys.argv[1], open(sys.argv[2],"rb").read()).hexdigest())' "$1" "$2"
}

mode="${1:-}"; shift || true
natives=""; out=""; dry=false
while [ $# -gt 0 ]; do
  case "$1" in
    --natives) natives="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    --dry-run) dry=true; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ -n "$out" ] || { echo "usage: $0 assemble|publish --out DIR [--natives DIR] [--dry-run]" >&2; exit 2; }
version="$(pom_version project)"

assemble() {
  [ -n "$natives" ] || { echo "assemble needs --natives" >&2; exit 2; }
  local classes="$JAVA/target/classes" work
  [ -d "$classes/ai" ] || { echo "build the Java client first: mvn -f clients/java/pom.xml package" >&2; exit 1; }
  for abi in arm64-v8a x86_64; do
    [ -s "$natives/$abi/librelate_ffi.so" ] || { echo "missing $natives/$abi/librelate_ffi.so" >&2; exit 1; }
    python3 "$REPO/scripts/check_elf_alignment.py" "$natives/$abi/librelate_ffi.so" >&2
  done
  mkdir -p "$out"; out="$(cd "$out" && pwd)"
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' RETURN
  mkdir -p "$work/aar/jni"
  # The same compiled classes as the JVM jars, minus the desktop natives.
  ( cd "$classes" && zip -qr "$work/aar/classes.jar" . -x 'native/*' )
  sed "s/@MIN_SDK@/$ANDROID_API/" "$JAVA/android/AndroidManifest.xml" > "$work/aar/AndroidManifest.xml"
  : > "$work/aar/R.txt"
  for abi in arm64-v8a x86_64; do
    mkdir -p "$work/aar/jni/$abi"
    cp "$natives/$abi/librelate_ffi.so" "$work/aar/jni/$abi/"
  done
  rm -f "$out/$ARTIFACT-$version.aar"
  # Compressed: the consuming app's Gradle plugin repackages jni/ into the APK
  # with its own compression and 16 KB alignment, so the archive's own
  # compression only shrinks the download.
  ( cd "$work/aar" && zip -q -X -r "$out/$ARTIFACT-$version.aar" AndroidManifest.xml classes.jar R.txt jni )
  sed -e "s/@VERSION@/$version/" \
      -e "s/@JNA_VERSION@/$(pom_version jna)/" \
      -e "s/@JACKSON_VERSION@/$(pom_version jackson-databind)/" \
      "$JAVA/android/relate-android.pom" > "$out/$ARTIFACT-$version.pom"
  for kind in sources javadoc; do
    cp "$JAVA/target/relate-$version-$kind.jar" "$out/$ARTIFACT-$version-$kind.jar"
  done
  unzip -l "$out/$ARTIFACT-$version.aar" >&2
  echo "$out/$ARTIFACT-$version.aar"
}

publish() {
  local dir="$out/bundle/$GROUP_PATH/$ARTIFACT/$version" f
  rm -rf "$out/bundle" "$out/bundle.zip"
  mkdir -p "$dir"
  for f in "$out/$ARTIFACT-$version"{.aar,.pom,-sources.jar,-javadoc.jar}; do
    [ -s "$f" ] || { echo "missing $f (run assemble)" >&2; exit 1; }
    cp "$f" "$dir/"
  done
  for f in "$dir"/*; do
    printf '%s' "${MAVEN_GPG_PASSPHRASE:?}" | gpg --batch --yes --pinentry-mode loopback \
      --passphrase-fd 0 --armor --detach-sign -o "$f.asc" "$f"
  done
  for f in "$dir"/*; do
    case "$f" in *.md5|*.sha1|*.asc) continue ;; esac
    digest md5 "$f" > "$f.md5"
    digest sha1 "$f" > "$f.sha1"
  done
  ( cd "$out/bundle" && zip -q -r "$out/bundle.zip" . )
  echo "bundle: $out/bundle.zip" >&2
  if $dry; then echo "dry run: nothing uploaded" >&2; return 0; fi

  local token id state i
  token="$(printf '%s:%s' "${MAVEN_CENTRAL_USERNAME:?}" "${MAVEN_CENTRAL_TOKEN:?}" | base64 | tr -d '\n')"
  id="$(curl -fsS -X POST -H "Authorization: Bearer $token" \
    -F "bundle=@$out/bundle.zip" \
    "$PORTAL/upload?name=$ARTIFACT-$version&publishingType=AUTOMATIC")"
  echo "deployment $id" >&2
  # Timeboxed: ~15 minutes. A deployment Central rejects (FAILED) fails the job,
  # like the Java jars' validation gate (ADR-0630).
  for i in $(seq 1 90); do
    state="$(curl -fsS -X POST -H "Authorization: Bearer $token" "$PORTAL/status?id=$id" \
      | python3 -c 'import json,sys; print(json.load(sys.stdin)["deploymentState"])')"
    echo "state: $state" >&2
    case "$state" in
      PUBLISHING|PUBLISHED) return 0 ;;
      FAILED) echo "Central rejected the deployment $id" >&2; exit 1 ;;
    esac
    sleep 10
  done
  echo "timed out waiting for Central to validate $id" >&2
  exit 1
}

case "$mode" in
  assemble) assemble ;;
  publish) publish ;;
  *) echo "usage: $0 assemble|publish ..." >&2; exit 2 ;;
esac
