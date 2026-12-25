//! The custom resources (`docs/design.md` § 2), group `aur-operator.bo0tzz.me`,
//! version `v1alpha1`.

mod build_profile;
mod host;
mod package;
mod package_build;
mod package_set;
mod package_source;

use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
use kube::CustomResourceExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use build_profile::{BuildProfile, BuildProfileSpec, DEFAULT_TIMEOUT};
pub use host::{Host, HostSpec, HostStatus, HostToken};
pub use package::{
    AurRead, Dependency, LastBuild, PUBLISHER_FINALIZER, Package, PackageSourceKind, PackageSourceRef, PackageSpec,
    PackageStatus, Published, Review, UpstreamState, WantedBy, WantedByKind,
};
pub use package_build::{
    BuildReason, BuildSource, FAILURE_OOM_KILLED, PackageBuild, PackageBuildSpec, PackageBuildStatus, Phase,
    pod_scheduled_condition,
};
pub use package_set::{PackageSet, PackageSetSpec, PackageSetStatus, ResolvedPackage, UnresolvedPackage};
pub use package_source::{PackageSource, PackageSourceSpec};

/// Re-exported so users of the status types don't need k8s-openapi's path.
pub use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

/// A file the publisher stores and serves (like Flux's `Artifact`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Artifact {
    /// File name, as the publisher named it from the checked `.PKGINFO`.
    pub file: String,
    /// URL relative to the publisher's public base URL.
    pub url: String,
    /// `sha256:<hex>`.
    pub digest: String,
    /// Size in bytes.
    pub size: u64,
}

/// Condition types used in the resources' `status.conditions`.
pub mod condition {
    pub const READY: &str = "Ready";
    pub const BUILDING: &str = "Building";
    pub const BUILD_FAILED: &str = "BuildFailed";
    /// Waiting on the review gate or on dependencies.
    pub const BLOCKED: &str = "Blocked";
    /// A published file is missing from the publisher's disk or its digest changed.
    pub const ARTIFACT_MISSING: &str = "ArtifactMissing";
    /// On a `PackageBuild`: the build pod's own condition, copied as is. `False`
    /// with reason `Unschedulable` while no node fits (arch, node selector, resources).
    pub const POD_SCHEDULED: &str = "PodScheduled";
    /// On a `Host`: intake refused its last authenticated report, e.g. for an unknown profile.
    pub const REPORT_REJECTED: &str = "ReportRejected";

    use super::Condition;

    /// Sets a condition, keeping its transition time when the status is unchanged.
    pub fn set(conditions: &mut Vec<Condition>, mut new: Condition) {
        if let Some(old) = conditions.iter_mut().find(|c| c.type_ == new.type_) {
            if old.status == new.status {
                new.last_transition_time = old.last_transition_time.clone();
            }
            *old = new;
        } else {
            conditions.push(new);
        }
    }
}

/// Every CRD, in a stable order.
pub fn crds() -> Vec<CustomResourceDefinition> {
    vec![
        BuildProfile::crd(),
        Host::crd(),
        PackageSource::crd(),
        PackageSet::crd(),
        Package::crd(),
        PackageBuild::crd(),
    ]
}

/// A CRD as the YAML written to `charts/aur-operator/crds/{name}.yaml`.
pub fn crd_yaml(crd: &CustomResourceDefinition) -> String {
    let yaml = serde_saphyr::to_string(crd).expect("a CRD serializes to YAML");
    format!("# Generated from crates/api by `cargo run -p aur-operator-api --bin crdgen`. Do not edit.\n{yaml}")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// `charts/aur-operator/crds/` must match the types. Run `cargo run -p aur-operator-api --bin crdgen` to update it.
    #[test]
    fn chart_crds_are_up_to_date() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../charts/aur-operator/crds");
        for crd in crds() {
            let name = crd.metadata.name.clone().unwrap();
            let path = dir.join(format!("{name}.yaml"));
            let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                on_disk == crd_yaml(&crd),
                "{} is out of date: run `cargo run -p aur-operator-api --bin crdgen`",
                path.display()
            );
        }
    }

    #[test]
    fn crds_have_the_designed_names_and_scopes() {
        let got: Vec<_> = crds()
            .into_iter()
            .map(|c| (c.metadata.name.unwrap(), c.spec.scope, c.spec.versions[0].name.clone()))
            .collect();
        let want = [
            ("buildprofiles.aur-operator.bo0tzz.me", "Cluster"),
            ("hosts.aur-operator.bo0tzz.me", "Namespaced"),
            ("packagesources.aur-operator.bo0tzz.me", "Namespaced"),
            ("packagesets.aur-operator.bo0tzz.me", "Namespaced"),
            ("packages.aur-operator.bo0tzz.me", "Namespaced"),
            ("packagebuilds.aur-operator.bo0tzz.me", "Namespaced"),
        ];
        assert_eq!(got.len(), want.len());
        for ((name, scope, version), (want_name, want_scope)) in got.iter().zip(want) {
            assert_eq!(
                (name.as_str(), scope.as_str(), version.as_str()),
                (want_name, want_scope, crate::VERSION)
            );
        }
    }
}
