use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Condition, Time};
use crate::Arch;
use crate::report::ReportedPackage;

/// One host's report, written by intake. Named after the host.
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "aur-operator.bo0tzz.me",
    version = "v1alpha1",
    kind = "PackageSet",
    doc = "One host's report, written by intake. Named after the host.",
    namespaced,
    status = "PackageSetStatus",
    shortname = "pset",
    category = "aur-operator",
    printcolumn = r#"{"name":"Profile","type":"string","jsonPath":".spec.profile"}"#,
    printcolumn = r#"{"name":"Arch","type":"string","jsonPath":".spec.arch"}"#,
    printcolumn = r#"{"name":"Reported","type":"date","jsonPath":".spec.reportedAt"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct PackageSetSpec {
    /// The host name; equal to the object's name.
    pub host: String,
    pub arch: Arch,
    /// The `BuildProfile` this host wants.
    pub profile: String,
    pub reported_at: Time,
    /// The report body, line by line, sorted by name.
    #[serde(default)]
    pub packages: Vec<ReportedPackage>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PackageSetStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    /// Report names (pkgnames) mapped to the `Package` that builds them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<ResolvedPackage>,
    /// Names found in no `PackageSource` and not in the AUR, e.g. local builds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<UnresolvedPackage>,
    /// `Ready`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedPackage {
    /// The reported pkgname.
    pub name: String,
    /// The `Package` that builds it.
    pub package: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnresolvedPackage {
    pub name: String,
}
