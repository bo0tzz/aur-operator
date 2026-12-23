//! Architecture names.
//!
//! pacman, package metadata and repo paths use pacman's name (`x86_64`); the
//! `kubernetes.io/arch` node label uses Go's (`amd64`). Builds run natively, so
//! the controller selects nodes by the Kubernetes name of the profile's arch.

use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The node label that carries a node's architecture.
pub const KUBERNETES_ARCH_LABEL: &str = "kubernetes.io/arch";

/// An architecture a profile can build for, by its pacman name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub enum Arch {
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "aarch64")]
    Aarch64,
}

impl Arch {
    /// Every supported arch.
    pub const ALL: [Arch; 2] = [Arch::X86_64, Arch::Aarch64];

    /// pacman's name, as in `uname -m`, `.PKGINFO` and the repo path.
    pub fn pacman(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    /// The value of the `kubernetes.io/arch` node label (Go's `GOARCH`).
    pub fn kubernetes(self) -> &'static str {
        match self {
            Arch::X86_64 => "amd64",
            Arch::Aarch64 => "arm64",
        }
    }

    /// The arch whose `kubernetes.io/arch` label is `name`.
    pub fn from_kubernetes(name: &str) -> Option<Arch> {
        Arch::ALL.into_iter().find(|a| a.kubernetes() == name)
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.pacman())
    }
}

/// An arch name that isn't a supported pacman arch.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported arch {0:?} (supported: x86_64, aarch64)")]
pub struct UnknownArch(pub String);

impl FromStr for Arch {
    type Err = UnknownArch;

    /// Parses pacman's name, e.g. the reporter's `uname -m`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Arch::ALL
            .into_iter()
            .find(|a| a.pacman() == s)
            .ok_or_else(|| UnknownArch(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_pacman_to_kubernetes() {
        assert_eq!("x86_64".parse::<Arch>().unwrap().kubernetes(), "amd64");
        assert_eq!("aarch64".parse::<Arch>().unwrap().kubernetes(), "arm64");
    }

    #[test]
    fn maps_kubernetes_to_pacman() {
        assert_eq!(Arch::from_kubernetes("amd64"), Some(Arch::X86_64));
        assert_eq!(Arch::from_kubernetes("arm64"), Some(Arch::Aarch64));
        assert_eq!(Arch::from_kubernetes("x86_64"), None);
    }

    #[test]
    fn rejects_go_names_and_unsupported_arches() {
        for name in ["amd64", "arm64", "i686", "armv7h", "any", ""] {
            assert_eq!(name.parse::<Arch>(), Err(UnknownArch(name.into())));
        }
    }

    #[test]
    fn serializes_as_pacman_name() {
        assert_eq!(serde_json::to_string(&Arch::X86_64).unwrap(), r#""x86_64""#);
        assert_eq!(serde_json::from_str::<Arch>(r#""aarch64""#).unwrap(), Arch::Aarch64);
        for arch in Arch::ALL {
            assert_eq!(arch.to_string().parse::<Arch>(), Ok(arch));
        }
    }
}
