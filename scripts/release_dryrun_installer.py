#!/usr/bin/env python3
"""Release dry-run, installer leg: install.sh against a locally served release.

Builds a throwaway release (a stub `relate` for every os/arch the installer
names, a version-headed SHA256SUMS signed with a throwaway key, a
releases.json), serves it over local HTTPS, and runs the installer through
its two documented https-only seams (RELATE_RELEASES_JSON_URL,
RELATE_RELEASE_DOWNLOAD_URL; ADR-0585, ADR-0586) with a throwaway CA trusted
through CURL_CA_BUNDLE. Nothing is published and the shipped installer is
not changed.

The installer pins its release signing key, so the run uses a patched copy
that differs from the shipped file in exactly the SIGNING_KEY line. The copy
is derived at run time, one substitution, and the run fails unless the diff
against the shipped file is exactly that one line.

Cases (each one line of TAP-style output):
  - the patched installer installs the release and the stub answers
  - the shipped installer refuses the same release (pinned key): the patch,
    not a weakened check, is what lets the first case pass
  - a tampered asset is refused by the checksum
  - a manifest signed by another key is refused by the signature
  - a manifest for another version is refused

Usage: python3 scripts/release_dryrun_installer.py
Env:   none required; needs python3, openssl and ssh-keygen on PATH.
Covers release-pipeline bugs B050, B071 (installer resolves and downloads
without the GitHub API), B117 and B200 (digest handling), B208/B269/B539
(Linux floor refusals run on the host).
"""

from __future__ import annotations

import contextlib
import difflib
import functools
import hashlib
import http.server
import os
import re
import ssl
import subprocess
import sys
import tempfile
import threading
from enum import Enum
from pathlib import Path
from typing import Iterator, NamedTuple

ROOT = Path(__file__).resolve().parent.parent
INSTALLER = ROOT / "distribution" / "install.sh"
LOOPBACK = "127.0.0.1"
DOWNLOAD_DIR = "dl"  # the mount the download seam points at: <base>/<DOWNLOAD_DIR>/<tag>/<asset>
SIGNER = "relate-release"
VERSION = "v0.0.1"
PLATFORMS = [f"relate-{os_}-{arch}" for os_ in ("linux", "darwin") for arch in ("amd64", "arm64")]
SIGNING_KEY_LINE = re.compile(r"^SIGNING_KEY='[^']*'$")


class DryRunError(Exception):
    pass


def derive_patched(shipped: str, pubkey: str) -> str:
    """The shipped installer with its pinned key swapped for `pubkey`.

    Exactly one SIGNING_KEY line must match; anything else fails the run.
    """
    lines = shipped.split("\n")
    hits = [i for i, line in enumerate(lines) if SIGNING_KEY_LINE.match(line)]
    if len(hits) != 1:
        raise DryRunError(f"expected exactly one SIGNING_KEY line, found {len(hits)}")
    lines[hits[0]] = f"SIGNING_KEY='{pubkey}'"
    return "\n".join(lines)


def assert_one_line_diff(shipped: str, patched: str) -> None:
    """Fail unless `patched` differs from `shipped` in exactly the SIGNING_KEY line."""
    diff = [
        line
        for line in difflib.unified_diff(shipped.split("\n"), patched.split("\n"), lineterm="", n=0)
        if line[:1] in "+-" and line[:3] not in ("+++", "---")
    ]
    removed = [line for line in diff if line.startswith("-")]
    added = [line for line in diff if line.startswith("+")]
    ok = (
        len(removed) == 1
        and len(added) == 1
        and SIGNING_KEY_LINE.match(removed[0][1:]) is not None
        and SIGNING_KEY_LINE.match(added[0][1:]) is not None
    )
    if not ok:
        raise DryRunError(f"the patched installer differs beyond the SIGNING_KEY line: {diff[:4]}")


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(cmd, capture_output=True, text=True, **kw)
    except FileNotFoundError as err:
        raise DryRunError(f"{cmd[0]} not found on PATH (the dry-run needs openssl and ssh-keygen): {err}") from err


def must(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    done = run(cmd, **kw)
    if done.returncode != 0:
        raise DryRunError(f"{' '.join(cmd)} failed: {done.stderr.strip()}")
    return done


def make_key(directory: Path, name: str) -> tuple[Path, str]:
    key = directory / name
    must(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", SIGNER, "-f", str(key)])
    fields = (directory / f"{name}.pub").read_text().split()
    if len(fields) < 2:
        raise DryRunError(f"ssh-keygen wrote a malformed public key for {name}")
    return key, f"{fields[0]} {fields[1]} {SIGNER}"


def make_cert(directory: Path) -> tuple[Path, Path]:
    cert, key = directory / "ca.pem", directory / "ca.key"
    must([
        "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
        "-keyout", str(key), "-out", str(cert), "-subj", f"/CN={LOOPBACK}",
        "-addext", f"subjectAltName=IP:{LOOPBACK}", "-addext", "basicConstraints=critical,CA:TRUE",
    ])
    return cert, key


def write_release(docroot: Path, key: Path, version: str, signed_version: str, tamper: bool = False) -> None:
    """A release tree under `docroot`: releases.json and <DOWNLOAD_DIR>/<version>/{assets,SHA256SUMS,.sig}."""
    release = docroot / DOWNLOAD_DIR / version
    release.mkdir(parents=True, exist_ok=True)
    sums = [f"# relate-release-version: {signed_version}"]
    for name in PLATFORMS:
        body = f"#!/bin/sh\necho 'Relate {version} dry-run'\n"
        path = release / name
        path.write_text(body)
        sums.append(f"{sha256(path)}  {name}")
        if tamper:
            path.write_text(body + "# tampered after signing\n")
    (release / "SHA256SUMS").write_text("\n".join(sums) + "\n")
    sig = release / "SHA256SUMS.sig"
    sig.unlink(missing_ok=True)
    must(["ssh-keygen", "-Y", "sign", "-f", str(key), "-n", SIGNER, str(release / "SHA256SUMS")])
    (docroot / "releases.json").write_text(
        '{\n  "latest": {\n    "tag": "%s"\n  }\n}\n' % version
    )


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        return


class Server:
    def __init__(self, docroot: Path, cert: Path, key: Path) -> None:
        self.docroot = docroot
        self.cert = cert
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.minimum_version = ssl.TLSVersion.TLSv1_2
        try:
            ctx.load_cert_chain(str(cert), str(key))
        except (ssl.SSLError, OSError) as err:
            raise DryRunError(f"the throwaway TLS material did not load: {err}") from err
        handler = functools.partial(QuietHandler, directory=str(docroot))
        self.httpd = http.server.ThreadingHTTPServer((LOOPBACK, 0), handler)
        self.httpd.socket = ctx.wrap_socket(self.httpd.socket, server_side=True)
        self.base_url = f"https://{LOOPBACK}:{self.httpd.server_address[1]}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()


def install(script: Path, server: Server, home: Path) -> subprocess.CompletedProcess:
    base = server.base_url
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "TMPDIR": str(home),
        "DO_NOT_TRACK": "1",
        "CURL_CA_BUNDLE": str(server.cert),
        "RELATE_RELEASES_JSON_URL": f"{base}/releases.json",
        "RELATE_RELEASE_DOWNLOAD_URL": f"{base}/{DOWNLOAD_DIR}",
    }
    return run(["sh", str(script)], env=env, stdin=subprocess.DEVNULL)


class Report:
    def __init__(self) -> None:
        self.n = 0
        self.failed = 0

    def check(self, ok: bool, name: str, detail: str = "") -> None:
        self.n += 1
        if not ok:
            self.failed += 1
        print(f"{'ok' if ok else 'not ok'} {self.n} - {name}")
        if not ok and detail:
            print(f"# {detail.strip()}")


def fresh_home(work: Path) -> Path:
    return Path(tempfile.mkdtemp(dir=work))


def binary_path(home: Path) -> Path:
    return home / ".local" / "bin" / "relate"


def installed(home: Path) -> bool:
    return binary_path(home).exists()


class Key(Enum):
    GOOD = "good"
    OTHER = "other"


class Installs(NamedTuple):
    """The run must install and the installed binary must answer."""


class Refuses(NamedTuple):
    """The run must exit non-zero, install nothing, and say `reason`."""

    reason: str


class Scenario(NamedTuple):
    """One installer run against a freshly written release.

    `key` signs the manifest, `signed_version` is the version its header
    claims, `tamper` changes the assets after signing, `expect` is the one
    outcome the run must have.
    """

    name: str
    shipped: bool
    key: Key
    signed_version: str
    tamper: bool
    expect: Installs | Refuses


SCENARIOS = [
    Scenario("patched installer installs the locally served release and the binary answers",
             False, Key.GOOD, VERSION, False, Installs()),
    Scenario("shipped installer refuses the same release: its pinned key does not verify it",
             True, Key.GOOD, VERSION, False, Refuses("signature verification failed")),
    Scenario("a tampered asset served through the override is refused by the checksum",
             False, Key.GOOD, VERSION, True, Refuses("checksum verification failed")),
    Scenario("a manifest signed by another key is refused by the signature",
             False, Key.OTHER, VERSION, False, Refuses("signature verification failed")),
    Scenario("a validly signed manifest for another version is refused",
             False, Key.GOOD, "v9.9.9", False, Refuses("not the requested release")),
]


class Fixture(NamedTuple):
    """The built dry-run: the work dir, running server, keys and patched installer."""

    work: Path
    server: Server
    keys: dict[Key, Path]
    patched: Path


@contextlib.contextmanager
def fixture(work: Path) -> Iterator[Fixture]:
    """Keys, the patched installer (guarded to a one-line diff), CA and server;
    the server is closed on exit, whatever happened inside."""
    good_key, good_pub = make_key(work, Key.GOOD.value)
    other_key, _ = make_key(work, Key.OTHER.value)
    shipped = INSTALLER.read_text()
    patched = work / "install-patched.sh"
    patched.write_text(derive_patched(shipped, good_pub))
    assert_one_line_diff(shipped, patched.read_text())
    cert, cert_key = make_cert(work)
    docroot = work / "docroot"
    docroot.mkdir()
    server = Server(docroot, cert, cert_key)
    try:
        yield Fixture(work, server, {Key.GOOD: good_key, Key.OTHER: other_key}, patched)
    finally:
        server.close()


def run_scenario(sc: Scenario, fx: Fixture) -> tuple[bool, str]:
    """Run one scenario; a harness failure (DryRunError) is a failed scenario."""
    try:
        write_release(fx.server.docroot, fx.keys[sc.key], VERSION, sc.signed_version, tamper=sc.tamper)
        home = fresh_home(fx.work)
        done = install(INSTALLER if sc.shipped else fx.patched, fx.server, home)
    except DryRunError as err:
        return False, str(err)
    log = done.stdout + done.stderr
    present = installed(home)
    expect = sc.expect
    if isinstance(expect, Refuses):
        return done.returncode != 0 and expect.reason in done.stderr and not present, log
    ok = done.returncode == 0 and present and VERSION in run([str(binary_path(home))]).stdout
    return ok, log


FIXTURE_CHECK = "fixture: patched installer differs from the shipped one in exactly the SIGNING_KEY line; keys and server up"


def main() -> int:
    report = Report()
    with tempfile.TemporaryDirectory(prefix="relate-dryrun-installer-") as tmp:
        try:
            with fixture(Path(tmp)) as fx:
                report.check(True, FIXTURE_CHECK)
                for sc in SCENARIOS:
                    ok, log = run_scenario(sc, fx)
                    report.check(ok, sc.name, log)
        except DryRunError as err:
            report.check(False, FIXTURE_CHECK, str(err))
    return finish(report)


def finish(report: Report) -> int:
    print(f"1..{report.n}")
    print(f"# pass {report.n - report.failed}, fail {report.failed} (of {report.n})")
    return 1 if report.failed else 0


if __name__ == "__main__":
    sys.exit(main())
