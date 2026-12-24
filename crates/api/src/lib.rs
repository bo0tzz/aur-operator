//! Types shared by aur-operator's pieces: the custom resources (`docs/design.md` § 2),
//! the report format (§ 1), the host-facing HTTP paths and the pacman → Kubernetes
//! arch mapping.
//!
//! The Rust types are the source of truth for the CRD schema; `charts/aur-operator/crds/` is
//! generated from them (see [`crd::crds`]). The design doc is the source of truth
//! for what the fields mean.

pub mod arch;
pub mod crd;
pub mod paths;
pub mod report;

pub use arch::Arch;

/// The API group of every aur-operator custom resource.
pub const GROUP: &str = "aur-operator.bo0tzz.me";
/// The API version of every aur-operator custom resource.
pub const VERSION: &str = "v1alpha1";
