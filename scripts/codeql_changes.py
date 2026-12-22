#!/usr/bin/env python3
"""Which CodeQL languages a pull request's changed files can affect (ADR-1022).

`.github/workflows/codeql.yml` runs one analysis job per language. On a pull
request each job runs only when this table says a changed file belongs to its
language; on a push to main, the weekly schedule and a manual dispatch every
language runs (`--all`), so main keeps full coverage.

Usage: git diff --name-only RANGE | python3 scripts/codeql_changes.py [--all]
Prints one `<language>=true|false` line per language (hyphens become
underscores, the form a workflow output name takes), ready to append to
$GITHUB_OUTPUT. The table below is the only place a language's files are
named: the workflow's `if:` conditions and the test read it, never a copy.
"""
from __future__ import annotations

import sys
from dataclasses import dataclass
from pathlib import PurePosixPath


@dataclass(frozen=True)
class Scope:
    """The files that can change a language's analysis, by the cheapest
    discriminator that is exact: a file suffix, a whole file name, a file
    name prefix (`rust-toolchain`, `rust-toolchain.toml`), or a directory."""

    suffixes: tuple[str, ...] = ()
    names: tuple[str, ...] = ()
    name_prefixes: tuple[str, ...] = ()
    dirs: tuple[str, ...] = ()

    def matches(self, path: str) -> bool:
        name = PurePosixPath(path).name
        return (
            name.endswith(self.suffixes)
            or name in self.names
            or name.startswith(self.name_prefixes)
            or path.startswith(self.dirs)
        )


# Keyed by the CodeQL language identifier the workflow passes to `init`.
LANGUAGES: dict[str, Scope] = {
    "rust": Scope(
        suffixes=(".rs",),
        names=("Cargo.toml", "Cargo.lock"),
        name_prefixes=("rust-toolchain",),
        dirs=(".cargo/",),
    ),
    "python": Scope(suffixes=(".py",), names=("pyproject.toml",)),
    "actions": Scope(dirs=(".github/workflows/", ".github/actions/")),
    "c-cpp": Scope(suffixes=(".c", ".h", ".cc", ".cpp", ".hpp")),
    "csharp": Scope(
        suffixes=(".cs", ".csproj", ".sln"),
        dirs=("clients/dotnet/",),
    ),
    "go": Scope(suffixes=(".go",), names=("go.mod", "go.sum")),
    "java-kotlin": Scope(
        suffixes=(".java", ".kt"),
        names=("pom.xml", "build.gradle", "build.gradle.kts"),
    ),
    "javascript-typescript": Scope(
        suffixes=(".js", ".mjs", ".cjs", ".ts", ".tsx"),
        names=("package.json", "package-lock.json"),
    ),
}

# A change to the filter itself re-runs every language: a wrong table must
# not be able to hide the analyses its own edit affects.
SELF = (".github/workflows/codeql.yml", "scripts/codeql_changes.py")


def output_name(language: str) -> str:
    return language.replace("-", "_")


def selected(files: list[str], everything: bool) -> dict[str, bool]:
    if everything or any(f in SELF for f in files):
        return {lang: True for lang in LANGUAGES}
    return {lang: any(scope.matches(f) for f in files) for lang, scope in LANGUAGES.items()}


def main(argv: list[str]) -> int:
    unknown = [a for a in argv if a != "--all"]
    if unknown:
        print(f"usage: codeql_changes.py [--all] < changed-files; got {unknown}", file=sys.stderr)
        return 2
    files = [line.strip() for line in sys.stdin.read().splitlines() if line.strip()]
    for lang, on in selected(files, "--all" in argv).items():
        print(f"{output_name(lang)}={'true' if on else 'false'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
