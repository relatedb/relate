//! The extension registry (ADR-0429 §6): the XDG discovery walk, the
//! load-time refusals, and the installed-action enumeration.
//!
//! The registry walks `$XDG_CONFIG_HOME/relate/extensions/` and
//! nothing else — never the current working directory, never a
//! project-local directory. That is the drive-by-execution guard: the
//! grammar a `relate` invocation accepts is a property of the
//! user's machine, never of the directory the command happens to run
//! in, so cloning a checkout can never add executables to the grammar
//! (ADR-0429 §6).
//!
//! The registry's one source is the XDG walk: the first-party importers
//! are installed packages like any other, so the `run` mount resolves
//! every name through it, and the discovery error is the only answer an
//! uninstalled name gets.
//!
//! Every load-time violation refuses the load loudly, with a pinned
//! text naming the offender — never skipped, never first-wins, never
//! silent (ADR-0429 §6): a name colliding with a reserved command
//! word or another installed extension; a malformed manifest; an
//! executable path escaping its package directory. A refusal is an
//! exit-2 usage error at the CLI surface (ADR-0442's manifest class).

use std::fs;
use std::path::{Path, PathBuf};

use crate::extensions::manifest::{
    CodecManifest, CommandManifest, Manifest, PackagePayload, PayloadRefusal,
};

/// The manifest filename every extension package directory carries
/// (ADR-0429 §2) — `pub(crate)` so the test kit's installs join through
/// the same fact the walk reads.
pub(crate) const MANIFEST_FILE: &str = "extension.json";

/// The extensions directory's name under the config dir (ADR-0429 §2) —
/// `pub(crate)` for the same reason: the kit's fixture installs and every
/// test's hand-built walk edges join through the walk's own segment.
pub(crate) const EXTENSIONS_DIR: &str = "extensions";

/// The extensions directory under the resolved config dir (ADR-0429 §2,
/// §6): the one path the discovery walk walks and the install verbs write
/// — the shared fact, so the walk and the installer can never disagree
/// about where packages live. The real-env twin of
/// [`extensions_dir_with`], reached through the config-dir rule's own
/// real-env twin ([`crate::config_dir::config_dir`]).
pub(crate) fn extensions_dir() -> Option<PathBuf> {
    crate::config_dir::config_dir().map(|config| extensions_dir_in(&config))
}

/// The extensions directory under an already-resolved config dir — the
/// one join, for a caller that also derives the trust store from that
/// config dir (the install flow).
pub(crate) fn extensions_dir_in(config_dir: &Path) -> PathBuf {
    config_dir.join(EXTENSIONS_DIR)
}

/// Injectable-env variant of [`extensions_dir`], the
/// `config_dir`/`config_dir_with` pattern: the same resolution with the
/// base read through `env`, so the walk's own tests and the registry's
/// injectable loader pin it against a fixture environment. The join
/// lives here and in [`extensions_dir`] alone — the walk and the install
/// verbs consult the helpers, never a join of their own. Gated with its
/// only consumer ([`PackageRegistry::load_with`]): the non-test build
/// never carries the injector.
#[cfg(test)]
fn extensions_dir_with(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    crate::config_dir::config_dir_with(env).map(|config| extensions_dir_in(&config))
}

/// One manifest-loaded package: the package directory the manifest was
/// decoded from — the `<name>/` directory under the XDG extensions dir,
/// the only place its executable resolves (ADR-0429 §2) — and the decoded
/// manifest. The registry holds `Entry<Manifest>` rows; a kind's verbs
/// read the typed projection ([`ExtensionEntry`], [`CodecEntry`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry<M> {
    pub(crate) package_dir: PathBuf,
    pub(crate) manifest: M,
}

/// One installed package of any kind, as the discovery walk loads it and
/// the kind-blind verbs (`list`, `remove`, the install checks) read it.
pub(crate) type PackageEntry = Entry<Manifest>;

/// One manifest-loaded command extension — the `run` mount's projection
/// of a [`PackageEntry`]: the verb's parse resolves the action through the
/// registry and carries the entry on, owned, so the dispatch runs the
/// action the invocation resolved.
pub(crate) type ExtensionEntry = Entry<CommandManifest>;

/// One manifest-loaded folder codec (ADR-0834): `--snapshot-format`
/// resolves its `format` to it.
pub(crate) type CodecEntry = Entry<CodecManifest>;

impl PackageEntry {
    /// The typed projection onto one kind's entry: `kind` picks the
    /// payload ([`Manifest::as_command`], [`Manifest::as_codec`]); `None`
    /// for a package of another kind.
    fn project<K: Clone>(&self, kind: fn(&Manifest) -> Option<&K>) -> Option<Entry<K>> {
        kind(&self.manifest).map(|payload| self.with_payload(payload))
    }

    /// This package's entry carrying its kind's `payload`.
    fn with_payload<K: Clone>(&self, payload: &K) -> Entry<K> {
        Entry {
            package_dir: self.package_dir.clone(),
            manifest: payload.clone(),
        }
    }
}

impl<M: PackagePayload> Entry<M> {
    /// The executable the package runs: the manifest's path joined to the
    /// package directory (the load refused an escaping path, ADR-0429 §2)
    /// — the one resolution the `run` mount, the codec bridge and the
    /// `check` verb share.
    pub(crate) fn executable_path(&self) -> PathBuf {
        self.package_dir.join(self.manifest.executable())
    }
}

impl ExtensionEntry {
    /// The extension's mount name — the `<name>` of `run <name>`
    /// (ADR-0429 §2): the manifest's `name`, the word dispatch
    /// resolves and the collision refusals check.
    pub(crate) fn mount_name(&self) -> &str {
        &self.manifest.name
    }
}

/// The registry of installed packages (ADR-0429): ONE enumeration of
/// the machine's installed extensions — the manifest-loaded rows the
/// XDG discovery walk loads, every row admitted by [`Self::admit`]. The
/// command rows are the action grammar: the `run` mount resolves through
/// them and its listing reads them, hidden rows filtered by the verb's
/// own listing policy. The codec rows are the `--snapshot-format`
/// vocabulary an open resolves (ADR-0834).
pub(crate) struct PackageRegistry {
    /// The manifest-loaded rows, in the discovery walk's sorted order.
    packages: Vec<PackageEntry>,
}

impl PackageRegistry {
    /// Load the registry: walk the XDG extensions dir (§6 — never the
    /// CWD, never project-local), decode every package's manifest
    /// strictly, refuse every load-time violation loudly. The real-env
    /// entry point: the walk's root is the canonical
    /// [`extensions_dir`] resolution.
    pub(crate) fn load() -> Result<Self, RegistryError> {
        discover(extensions_dir())
    }

    /// The registry over an explicit extensions directory — the install
    /// flow's land-time re-read of the set it is about to join.
    pub(crate) fn load_at(extensions_dir: &Path) -> Result<Self, RegistryError> {
        discover(Some(extensions_dir.to_owned()))
    }

    /// Injectable-env variant of [`Self::load`], for tests: the walk's
    /// root resolves through the same shared rule, injectably. Gated to
    /// test builds — every consumer is a test — so the non-test build
    /// never carries the injector.
    #[cfg(test)]
    pub(crate) fn load_with(env: &dyn Fn(&str) -> Option<String>) -> Result<Self, RegistryError> {
        discover(extensions_dir_with(env))
    }

    /// Resolve a word: the one lookup the dispatch paths go through. An
    /// extension's mount name yields its manifest-loaded row; anything
    /// else — a codec's name included — is `None`.
    pub(crate) fn find(&self, word: &str) -> Option<ExtensionEntry> {
        self.package(word)?.project(Manifest::as_command)
    }

    /// The command rows, in load order — the `run` mount's view: its
    /// dispatch resolves through it (via [`Self::find`]) and its
    /// installed-actions listing reads it, hidden rows filtered by the
    /// verb's own listing policy. Borrowed: a listing reads the
    /// manifests, it never owns them.
    pub(crate) fn extension_actions(&self) -> impl Iterator<Item = &CommandManifest> + '_ {
        self.packages
            .iter()
            .filter_map(|package| package.manifest.as_command())
    }

    /// The installed codecs' formats, in load order.
    pub(crate) fn codec_formats(&self) -> impl Iterator<Item = &str> + '_ {
        codecs(&self.packages).map(|(_, codec)| codec.format.as_str())
    }

    /// The installed codec declaring `format` (ADR-0834 §2).
    pub(crate) fn codec(&self, format: &str) -> Option<CodecEntry> {
        codecs(&self.packages)
            .find(|(_, codec)| codec.format == format)
            .map(|(package, codec)| package.with_payload(codec))
    }

    /// Every installed package, of any kind, in load order.
    pub(crate) fn packages(&self) -> &[PackageEntry] {
        &self.packages
    }

    /// The installed package named `name`, of any kind.
    pub(crate) fn package(&self, name: &str) -> Option<&PackageEntry> {
        self.packages
            .iter()
            .find(|package| package.manifest.name() == name)
    }

    /// The set-admission predicate (ADR-0429 §6, ADR-0834 §2): may
    /// `manifest`, at `package_dir`, join this set? Refused when another
    /// package claims its name, or — for a codec — another codec declares
    /// its format, naming both sides. The package at `package_dir` itself
    /// is not "another" (a reinstall replaces it). The discovery walk
    /// admits every package it loads through it, and the install flow at
    /// land time, so an install never lands a set the next load refuses.
    pub(crate) fn admit(
        &self,
        package_dir: &Path,
        manifest: &Manifest,
    ) -> Result<(), RegistryError> {
        self.admit_name(package_dir, manifest.name())?;
        match manifest.codec_format() {
            Some(format) => self.admit_format(package_dir, format),
            None => Ok(()),
        }
    }

    /// [`Self::admit`]'s name check, alone for a caller that knows only
    /// the name — the install flow's pre-fetch check, before the manifest
    /// exists. Checked before the format, so a name collision wins.
    pub(crate) fn admit_name(&self, package_dir: &Path, name: &str) -> Result<(), RegistryError> {
        match self
            .others(package_dir)
            .find(|other| other.manifest.name() == name)
        {
            Some(other) => Err(RegistryError::Collision {
                name: name.to_string(),
                other: CollidesWith::InstalledExtension(package_name(&other.package_dir)?),
            }),
            None => Ok(()),
        }
    }

    /// [`Self::admit`]'s format check, for a codec's claimed format.
    fn admit_format(&self, package_dir: &Path, format: &str) -> Result<(), RegistryError> {
        match codecs(self.others(package_dir)).find(|(_, codec)| codec.format == format) {
            Some((other, _)) => Err(RegistryError::FormatCollision {
                format: format.to_string(),
                other: CollidesWith::InstalledExtension(package_name(&other.package_dir)?),
            }),
            None => Ok(()),
        }
    }

    /// Every package other than the one at `package_dir`.
    fn others<'a>(&'a self, package_dir: &'a Path) -> impl Iterator<Item = &'a PackageEntry> + 'a {
        self.packages
            .iter()
            .filter(move |package| package.package_dir != package_dir)
    }
}

/// The codec rows among `packages`, each with its codec payload — the one
/// view of the codec kind the format lookups and the format claim read.
fn codecs<'a>(
    packages: impl IntoIterator<Item = &'a PackageEntry>,
) -> impl Iterator<Item = (&'a PackageEntry, &'a CodecManifest)> {
    packages
        .into_iter()
        .filter_map(|package| Some((package, package.manifest.as_codec()?)))
}

/// A load-time refusal (ADR-0429 §6): every variant renders a pinned
/// text naming the offender; the parser surfaces it as the exit-2
/// usage error (ADR-0442's manifest class).
#[derive(Debug)]
pub(crate) enum RegistryError {
    /// The extensions directory itself could not be read (a missing
    /// one is the ship-with-zero state, not an error).
    Walk {
        /// The read failure.
        source: std::io::Error,
    },
    /// A package's manifest failed the strict decode: malformed JSON,
    /// an unknown kind, an unknown field, a mistyped default —
    /// fail-closed, never skipped (ADR-0429 §2-§3).
    Malformed {
        /// The package's directory name.
        package: String,
        /// The decode failure, naming the offending value.
        source: serde_json::Error,
    },
    /// A package's manifest exists but could not be read (a missing
    /// manifest is [`Self::MissingManifest`]).
    Unreadable {
        /// The package's directory name.
        package: String,
        /// The read failure.
        source: std::io::Error,
    },
    /// The package directory has no `extension.json`.
    MissingManifest {
        /// The package's directory name.
        package: String,
    },
    /// A manifest's name collides (ADR-0429 §6): the load refuses with
    /// a pinned error naming both sides — never first-wins, never
    /// silent.
    Collision {
        /// The refused extension's name.
        name: String,
        /// What it collides with.
        other: CollidesWith,
    },
    /// A package's own payload refuses itself, whatever else is
    /// installed ([`PackagePayload::validate`](crate::extensions::manifest::PackagePayload::validate)): a codec's format spelling
    /// a built-in snapshot codec (ADR-0834 §2).
    Payload(PayloadRefusal),
    /// A codec's format collides with another installed codec's format
    /// (ADR-0834 §2).
    FormatCollision {
        /// The refused format.
        format: String,
        /// What it collides with.
        other: CollidesWith,
    },
    /// A package directory under the extensions dir could not be read.
    UnreadablePackage {
        /// The package's directory name.
        package: String,
        /// The read failure.
        source: std::io::Error,
    },
    /// The checked path names no package directory (`.`, `..`, `/`): a
    /// package is named by its directory.
    UnnamedPackage {
        /// The path, as given.
        dir: String,
    },
    /// The manifest's executable path is empty: it would join to the
    /// package directory itself.
    EmptyExecutable {
        /// The package's directory name.
        package: String,
    },
    /// The manifest's executable path escapes the package directory
    /// (ADR-0429 §2): the executable resolves only inside the
    /// package dir.
    EscapingExecutable {
        /// The package's directory name.
        package: String,
        /// The escaping path, as written in the manifest.
        executable: String,
    },
}

/// The other side of a name collision (ADR-0429 §6): a reserved
/// top-level command word or an already-installed extension.
#[derive(Debug)]
pub(crate) enum CollidesWith {
    /// A reserved command word ([`crate::flags::reserved_word`],
    /// ADR-0069).
    ReservedWord(&'static str),
    /// An already-installed extension, named by its package directory.
    InstalledExtension(String),
}

impl RegistryError {
    /// The reserved-word collision refusal (ADR-0429 §6) — the one
    /// constructor its three sites share: the registry's load-time check, the
    /// install flow's pre-flight, and `extension init`'s name rule.
    pub(crate) fn reserved_word(name: &str, word: &'static str) -> Self {
        Self::Collision {
            name: name.to_string(),
            other: CollidesWith::ReservedWord(word),
        }
    }
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Walk { source } => {
                write!(f, "cannot read the extensions directory: {source}")
            }
            Self::Malformed { package, source } => {
                write!(f, "extension '{package}': invalid manifest: {source}")
            }
            Self::Unreadable { package, source } => {
                write!(f, "extension '{package}': cannot read extension.json: {source}")
            }
            Self::MissingManifest { package } => write!(
                f,
                "extension '{package}': no extension.json in the package directory"
            ),
            Self::Collision { name, other } => {
                write!(f, "extension name '{name}' collides with {other}")
            }
            Self::Payload(refusal) => refusal.fmt(f),
            Self::FormatCollision { format, other } => {
                write!(f, "codec format '{format}' collides with {other}")
            }
            Self::UnreadablePackage { package, source } => {
                write!(f, "extension '{package}': cannot read the package directory: {source}")
            }
            Self::UnnamedPackage { dir } => write!(
                f,
                "'{dir}' names no package directory: name the package by its directory (for \
                 example, ../my-package)"
            ),
            Self::EmptyExecutable { package } => {
                write!(f, "extension '{package}': the manifest's executable path is empty")
            }
            Self::EscapingExecutable { package, executable } => write!(
                f,
                "extension '{package}': executable path '{executable}' escapes the package directory"
            ),
        }
    }
}

impl std::fmt::Display for CollidesWith {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReservedWord(word) => {
                write!(f, "the reserved command word '{word}'")
            }
            Self::InstalledExtension(package) => {
                write!(f, "the already-installed extension (package '{package}')")
            }
        }
    }
}

impl From<RegistryError> for crate::parse_error::ParseError {
    /// A load refusal becomes the parser's usage error: the rendered
    /// refusal text, exit 2 at the CLI surface (ADR-0442).
    fn from(err: RegistryError) -> Self {
        err.to_string().into()
    }
}

/// Discover the installed extensions (ADR-0429 §6): every package
/// directory directly under the XDG extensions dir — nothing else.
/// Deterministic: the walk sorts the packages, so the enumeration and
/// every refusal are stable. The refusals are load-time: a collision,
/// a malformed manifest, or an escaping executable refuses the whole
/// load — never a skipped package, never first-wins. The caller hands
/// the walk its root from the canonical extensions-dir resolution
/// ([`extensions_dir`] real, [`extensions_dir_with`] injected) — the
/// same helper the install verbs write through, so the two cannot
/// disagree about where packages live.
fn discover(extensions_dir: Option<PathBuf>) -> Result<PackageRegistry, RegistryError> {
    // Nothing to walk when neither base resolves, or when the directory
    // is missing — the ship-with-zero state (ADR-0429 §7): zero installed
    // extensions, an empty extension half.
    let read = match extensions_dir.map(fs::read_dir) {
        None => None,
        Some(Ok(read)) => Some(read),
        Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
        Some(Err(e)) => return Err(RegistryError::Walk { source: e }),
    };
    // Only directories are packages, and never an installer's staged
    // sibling (the `.relate-stage-*` convention, ADR-0431 §4 step 4):
    // residue of a crashed install is not a package — the walk skips it,
    // the next install sweeps it. Every other entry is accounted for: a
    // failed read — of the listing or of an entry's metadata (a symlink is
    // followed, as the walk reads through it) — refuses the walk, never a
    // silently dropped package.
    let mut packages: Vec<PathBuf> = Vec::new();
    for entry in read.into_iter().flatten() {
        let path = entry
            .map_err(|source| RegistryError::Walk { source })?
            .path();
        if path
            .file_name()
            .is_some_and(crate::staging::is_staging_name)
        {
            continue;
        }
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(source) => {
                return Err(RegistryError::UnreadablePackage {
                    package: package_name(&path)?,
                    source,
                })
            }
        };
        if metadata.is_dir() {
            packages.push(path);
        }
    }
    packages.sort();

    let mut registry = PackageRegistry {
        packages: Vec::new(),
    };
    for package_dir in packages {
        // Every per-package refusal is the loader's ([`validate`]); the
        // walk adds the refusals only a set can make ([`PackageRegistry::admit`]):
        // a duplicate name or codec format, naming both sides (ADR-0429
        // §6, ADR-0834 §2).
        let package = load_package(&package_dir)?;
        registry.admit(&package.package_dir, &package.manifest)?;
        registry.packages.push(package);
    }
    Ok(registry)
}

/// Load one package: read its `extension.json`, decode it strictly, and
/// run the per-manifest refusals ([`validate`]). One loader for every
/// caller that reads a single package directory — the discovery walk and
/// the `extension check` verb (`extensions::check`) — so a package fails
/// the same way whether the machine loads it or an author checks it. The
/// refusal texts name the package by its directory name.
pub(crate) fn load_package(package_dir: &Path) -> Result<PackageEntry, RegistryError> {
    let package = package_name(package_dir)?;
    let manifest_path = package_dir.join(MANIFEST_FILE);
    let text = match fs::read_to_string(&manifest_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(RegistryError::MissingManifest { package });
        }
        Err(e) => return Err(RegistryError::Unreadable { package, source: e }),
    };
    let manifest: Manifest =
        serde_json::from_str(&text).map_err(|source| RegistryError::Malformed {
            package: package.clone(),
            source,
        })?;
    validate(&package, &manifest)?;
    Ok(Entry {
        package_dir: package_dir.to_owned(),
        manifest,
    })
}

/// The per-manifest refusals (ADR-0429 §2, §6; ADR-0834 §2) — a package's
/// own properties, whatever else is installed: the executable is a path
/// at all, and resolves only inside the package dir (an absolute or parent-escaping path is
/// refused — the extensions root's one containment predicate); an
/// installed name never enters the CLI's command-word vocabulary; and the
/// kind's own refusals ([`PackagePayload::validate`](crate::extensions::manifest::PackagePayload::validate)). `package`
/// names the package in the texts. The one validator the registry's load
/// and the install flow's pre-flight both run; the served-protocol check
/// ([`Manifest::check_protocol`]) is not a load refusal — a package of
/// another revision still lists and removes — and runs where the package
/// is installed, checked or launched.
pub(crate) fn validate(package: &str, manifest: &Manifest) -> Result<(), RegistryError> {
    if manifest.executable().as_os_str().is_empty() {
        return Err(RegistryError::EmptyExecutable {
            package: package.to_string(),
        });
    }
    if super::escapes_package_dir(manifest.executable()) {
        return Err(RegistryError::EscapingExecutable {
            package: package.to_string(),
            executable: manifest.executable().display().to_string(),
        });
    }
    if let Some(word) = crate::flags::reserved_word(manifest.name()) {
        return Err(RegistryError::reserved_word(manifest.name(), word));
    }
    manifest
        .payload()
        .validate()
        .map_err(RegistryError::Payload)
}

/// The package's name in refusal texts: its directory's name. The one
/// projection of a package directory's name (the registry's load refusals
/// and the install flow's collision texts both render through it), so no
/// caller re-derives the name with a fallback of its own. A path with no
/// final name — `.`, `..`, `/`, as `extension check` may be handed — is
/// the typed refusal, never a panic.
pub(crate) fn package_name(dir: &Path) -> Result<String, RegistryError> {
    dir.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| RegistryError::UnnamedPackage {
            dir: dir.display().to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_dir::CONFIG_DIR_NAME;

    /// The extension tree's shared kit builds the fixture packages the
    /// discovery tests walk: `install_package` joins through this
    /// module's own consts (`CONFIG_DIR_NAME`, `EXTENSIONS_DIR`,
    /// `MANIFEST_FILE`), so a fixture install and the walk under test
    /// cannot disagree about where a package lives or what it carries.
    use crate::extensions::testkit::{
        empty_registry, install_package, manifest_for, try_load_registry as load,
    };

    /// The rendered refusal of a load that must fail.
    fn refusal(load: Result<PackageRegistry, RegistryError>) -> String {
        match load {
            Err(err) => err.to_string(),
            Ok(_) => panic!("expected a load refusal"),
        }
    }

    #[test]
    fn no_config_base_is_the_empty_registry() {
        let registry = empty_registry();
        assert_eq!(registry.extension_actions().count(), 0);
    }

    #[test]
    fn a_missing_extensions_directory_is_the_empty_registry() {
        let tmp = tempfile::tempdir().unwrap();
        // `$XDG_CONFIG_HOME` exists, `relate/extensions/` does not:
        // the ship-with-zero state (ADR-0429 §7), not an error.
        let registry = load(tmp.path()).unwrap();
        assert_eq!(registry.extension_actions().count(), 0);
    }

    #[test]
    fn discovery_reads_packages_in_name_order() {
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "zeta", &manifest_for("zeta", "", ""));
        install_package(&tmp, "alpha", &manifest_for("alpha", "", ""));
        let registry = load(tmp.path()).unwrap();
        let names: Vec<String> = registry
            .extension_actions()
            .map(|manifest| manifest.name.clone())
            .collect();
        assert_eq!(names, ["alpha", "zeta"]);
    }

    /// The walk stays inside the extensions directory (ADR-0429 §6):
    /// a package beside it — under the same config dir — and a manifest
    /// as a bare file inside it are not extensions.
    #[test]
    fn the_walk_reads_only_directories_under_the_extensions_dir() {
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "inside", &manifest_for("inside", "", ""));
        // Beside the extensions dir, under the config dir: not a package.
        let beside = tmp.path().join(CONFIG_DIR_NAME).join("outside");
        fs::create_dir_all(&beside).unwrap();
        fs::write(beside.join(MANIFEST_FILE), manifest_for("outside", "", "")).unwrap();
        // A bare file inside the extensions dir: not a package.
        fs::write(
            tmp.path()
                .join(CONFIG_DIR_NAME)
                .join(EXTENSIONS_DIR)
                .join("loose.json"),
            manifest_for("loose", "", ""),
        )
        .unwrap();
        let registry = load(tmp.path()).unwrap();
        let names: Vec<String> = registry
            .extension_actions()
            .map(|manifest| manifest.name.clone())
            .collect();
        assert_eq!(names, ["inside"]);
    }

    #[test]
    fn a_package_without_a_manifest_refuses_the_load() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(
            tmp.path()
                .join(CONFIG_DIR_NAME)
                .join(EXTENSIONS_DIR)
                .join("ghost"),
        )
        .unwrap();
        let err = refusal(load(tmp.path()));
        assert_eq!(
            err,
            "extension 'ghost': no extension.json in the package directory"
        );
    }

    #[test]
    fn a_malformed_manifest_refuses_the_load_naming_the_package() {
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "broken", "{ nope");
        let err = refusal(load(tmp.path()));
        assert!(
            err.starts_with("extension 'broken': invalid manifest: "),
            "{err}"
        );
    }

    /// The closed-vocabulary gate at load (ADR-0429 §3): a manifest
    /// naming a future stratum's kind is a refusal naming the package
    /// and the value — never a future-proofed install.
    #[test]
    fn an_unknown_kind_refuses_the_load_naming_the_package_and_value() {
        let tmp = tempfile::tempdir().unwrap();
        install_package(
            &tmp,
            "future",
            &manifest_for("future", "", "").replacen("\"command\"", "\"callables\"", 1),
        );
        let err = refusal(load(tmp.path()));
        assert!(
            err.starts_with("extension 'future': invalid manifest: "),
            "{err}"
        );
        assert!(err.contains("unknown variant"), "{err}");
    }

    #[test]
    fn a_name_colliding_with_a_reserved_word_refuses_the_load() {
        for word in ["serve", "query", "run"] {
            let tmp = tempfile::tempdir().unwrap();
            install_package(&tmp, "helper", &manifest_for(word, "", ""));
            let err = refusal(load(tmp.path()));
            assert_eq!(
                err,
                format!("extension name '{word}' collides with the reserved command word '{word}'"),
                "{word} is a reserved command word (ADR-0069)"
            );
        }
    }

    #[test]
    fn a_name_colliding_with_an_installed_extension_refuses_the_load() {
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "alpha", &manifest_for("dup", "", ""));
        install_package(&tmp, "beta", &manifest_for("dup", "", ""));
        let err = refusal(load(tmp.path()));
        // Both sides named: the refused name and the package that
        // already installed it (the walk's sorted order makes the
        // refusal deterministic).
        assert_eq!(
            err,
            "extension name 'dup' collides with the already-installed extension (package 'alpha')"
        );
    }

    /// The set-admission predicate: the package at its own directory is
    /// no collision (a reinstall replaces it); the same manifest from
    /// another directory is.
    #[test]
    fn admission_exempts_the_package_at_its_own_directory() {
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "greet", &manifest_for("greet", "", ""));
        let registry = load(tmp.path()).unwrap();
        let own = registry.package("greet").expect("installed");
        assert!(registry.admit(&own.package_dir, &own.manifest).is_ok());
        let err = registry
            .admit(&tmp.path().join("elsewhere"), &own.manifest)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "extension name 'greet' collides with the already-installed extension (package \
             'greet')"
        );
    }

    #[test]
    fn an_escaping_executable_refuses_the_load() {
        // Portable escapes: an absolute path and parent-directory
        // components (the `Prefix` component of a `C:\…` path is the
        // windows spelling of the same refusal).
        for escaping in ["../evil.sh", "/absolute/path.sh", "a/../../evil.sh"] {
            let tmp = tempfile::tempdir().unwrap();
            let manifest = manifest_for("escape", "", "").replacen(
                "\"run.sh\"",
                &format!("\"{escaping}\""),
                1,
            );
            install_package(&tmp, "escape", &manifest);
            let err = refusal(load(tmp.path()));
            assert_eq!(
                err,
                format!(
                    "extension 'escape': executable path '{escaping}' escapes the package directory"
                )
            );
        }
    }

    /// An empty executable is no path at all — it would join to the
    /// package directory itself — so the load refuses it, like the install.
    #[test]
    fn an_empty_executable_refuses_the_load() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = manifest_for("blank", "", "").replacen("\"run.sh\"", "\"\"", 1);
        install_package(&tmp, "blank", &manifest);
        assert_eq!(
            refusal(load(tmp.path())),
            "extension 'blank': the manifest's executable path is empty"
        );
    }

    /// A path with no final name — what `extension check` may be handed —
    /// is the typed refusal, never a panic.
    #[test]
    fn a_path_naming_no_package_directory_is_refused() {
        for dir in [".", "..", "/", "pkg/.."] {
            let err = load_package(Path::new(dir)).expect_err(dir);
            assert!(
                matches!(&err, RegistryError::UnnamedPackage { dir: named } if named == dir),
                "{dir}: {err}"
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "'{dir}' names no package directory: name the package by its directory \
                     (for example, ../my-package)"
                )
            );
        }
    }

    /// An entry whose metadata cannot be read — a dangling symlink — refuses
    /// the walk naming it, never a silently dropped package.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_package_entry_refuses_the_walk() {
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "greet", &manifest_for("greet", "", ""));
        let extensions = tmp.path().join(CONFIG_DIR_NAME).join(EXTENSIONS_DIR);
        std::os::unix::fs::symlink(tmp.path().join("gone"), extensions.join("dangling")).unwrap();
        let err = refusal(load(tmp.path()));
        assert!(
            err.starts_with("extension 'dangling': cannot read the package directory: "),
            "{err}"
        );
    }

    #[test]
    fn the_walk_skips_staged_siblings_of_a_crashed_install() {
        // ADR-0431 §4 step 4: a `.relate-stage-*` sibling is an
        // installer's residue, never a package — the walk skips it (a
        // staged sibling has no manifest, so reading it as a package
        // would refuse the whole load). The next install sweeps it.
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "greet", &manifest_for("greet", "", ""));
        let staged = tmp
            .path()
            .join(CONFIG_DIR_NAME)
            .join(EXTENSIONS_DIR)
            .join(".relate-stage-123-456");
        fs::create_dir_all(&staged).unwrap();
        let registry = load(tmp.path()).unwrap();
        let names: Vec<String> = registry
            .extension_actions()
            .map(|manifest| manifest.name.clone())
            .collect();
        assert_eq!(names, ["greet"]);
    }

    /// The one lookup the dispatch paths go through: an extension's
    /// mount name resolves; anything else is `None` — no built-in words
    /// exist to shadow an install.
    #[test]
    fn find_resolves_an_installed_mount_name_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "greet", &manifest_for("greet", "", ""));
        let registry = load(tmp.path()).unwrap();
        assert!(registry.find("greet").is_some());
        assert!(registry.find("bogus").is_none());
    }
}
