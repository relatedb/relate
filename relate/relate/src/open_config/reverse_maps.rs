//! The diagnostic range-index reverse-map switch: `RELATE_RANGE_REVERSE_MAPS`,
//! read once at open and resolved with the open mode into the
//! [`ReverseMaps`] the load phase builds its RANGE indexes under.

use std::str::FromStr;

use relate_core::ReverseMaps;

use super::present_env_value;
use crate::{Error, OpenMode, Result};

/// The environment variable the switch reads.
const ENV: &str = "RELATE_RANGE_REVERSE_MAPS";

/// Whether the reverse maps follow the open mode or are forced on.
/// Diagnostic only: never Cypher syntax, no stability promise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ReverseMapsSwitch {
    /// The default: a fixed read-only open leaves the maps untracked, every
    /// other open tracks them. Unset, blank, and `auto` are this.
    #[default]
    Auto,
    /// Track the maps on every open, a fixed read-only one included: the
    /// general path the shortcut skips.
    On,
}

impl ReverseMapsSwitch {
    /// Every value, in the vocabulary's order: the parser iterates it, so the
    /// accepted names derive from [`Self::as_str`] and never a second match.
    const ALL: [Self; 2] = [Self::Auto, Self::On];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
        }
    }

    /// What this open builds: untracked only when the switch is `auto` and
    /// the open is a fixed read-only one, which never writes, drains,
    /// checkpoints or follows.
    pub(crate) fn resolve(self, mode: OpenMode) -> ReverseMaps {
        match (self, mode.is_fixed_read_only()) {
            (Self::Auto, true) => ReverseMaps::Untracked,
            (Self::Auto, false) | (Self::On, _) => ReverseMaps::Tracked,
        }
    }
}

impl FromStr for ReverseMapsSwitch {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let lower = s.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|switch| switch.as_str() == lower)
            .ok_or_else(|| {
                let [first, last] = Self::ALL.map(Self::as_str);
                Error::semantic(format!(
                    "invalid range reverse-map setting {lower:?}; expected {first} or {last}"
                ))
            })
    }
}

/// The switch from an already-read `RELATE_RANGE_REVERSE_MAPS` value. Unset,
/// blank and whitespace are [`ReverseMapsSwitch::Auto`]; a value that is
/// neither `auto` nor `on` fails the open naming the variable and both
/// values, never a silent default. Pure in the raw result, so tests never
/// touch the process environment.
pub(crate) fn reverse_maps_switch_from_setting(
    raw: std::result::Result<String, std::env::VarError>,
) -> Result<ReverseMapsSwitch> {
    let Some(value) = present_env_value(ENV, raw)? else {
        return Ok(ReverseMapsSwitch::Auto);
    };
    value
        .parse()
        .map_err(|cause| Error::semantic(format!("invalid {ENV}: {cause}")))
}

/// `RELATE_RANGE_REVERSE_MAPS`, read once at open.
pub(crate) fn resolve_reverse_maps_switch() -> Result<ReverseMapsSwitch> {
    reverse_maps_switch_from_setting(std::env::var(ENV))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> Result<ReverseMapsSwitch> {
        reverse_maps_switch_from_setting(Ok(raw.to_string()))
    }

    #[test]
    fn unset_blank_and_auto_are_auto_and_on_is_on() {
        let unset = reverse_maps_switch_from_setting(Err(std::env::VarError::NotPresent));
        assert_eq!(unset.unwrap(), ReverseMapsSwitch::Auto);
        for blank in ["", "   ", "auto", " AUTO "] {
            assert_eq!(parsed(blank).unwrap(), ReverseMapsSwitch::Auto, "{blank:?}");
        }
        assert_eq!(parsed(" On ").unwrap(), ReverseMapsSwitch::On);
    }

    #[test]
    fn an_unknown_value_fails_naming_the_variable_and_both_values() {
        let text = parsed("off").unwrap_err().to_string();
        assert!(text.contains("invalid RELATE_RANGE_REVERSE_MAPS"), "{text}");
        assert!(text.contains("expected auto or on"), "{text}");
        let utf8 = reverse_maps_switch_from_setting(Err(std::env::VarError::NotUnicode(
            std::ffi::OsString::new(),
        )))
        .unwrap_err()
        .to_string();
        assert!(utf8.contains("RELATE_RANGE_REVERSE_MAPS"), "{utf8}");
    }

    #[test]
    fn only_auto_on_a_fixed_read_only_open_is_untracked() {
        for mode in [OpenMode::ReadOnly, OpenMode::Ephemeral] {
            assert_eq!(
                ReverseMapsSwitch::Auto.resolve(mode),
                ReverseMaps::Untracked,
                "{mode:?}"
            );
            assert_eq!(
                ReverseMapsSwitch::On.resolve(mode),
                ReverseMaps::Tracked,
                "{mode:?}"
            );
        }
        for mode in [OpenMode::Writable, OpenMode::Follow] {
            for switch in ReverseMapsSwitch::ALL {
                assert_eq!(switch.resolve(mode), ReverseMaps::Tracked, "{mode:?}");
            }
        }
    }
}
