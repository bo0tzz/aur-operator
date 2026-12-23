use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A git repo of PKGBUILDs in paru's `[pkgbuilds]` layout. A pkgbase found
/// here takes priority over the AUR.
#[derive(CustomResource, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "aur-operator.bo0tzz.me",
    version = "v1alpha1",
    kind = "PackageSource",
    doc = "A git repo of PKGBUILDs in paru's `[pkgbuilds]` layout. A pkgbase found here takes priority over the AUR.",
    namespaced,
    shortname = "psrc",
    category = "aur-operator",
    printcolumn = r#"{"name":"URL","type":"string","jsonPath":".spec.url"}"#,
    printcolumn = r#"{"name":"Ref","type":"string","jsonPath":".spec.ref"}"#,
    printcolumn = r#"{"name":"Priority","type":"integer","jsonPath":".spec.priority"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct PackageSourceSpec {
    /// Git URL of the repo.
    pub url: String,
    /// Branch to follow.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Subdirectory to scan, like paru's `Path`. Empty: the repo root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// How many directory levels to scan for `PKGBUILD` + `.SRCINFO`.
    #[serde(default = "default_depth")]
    pub depth: u32,
    /// Higher wins when two sources have the same pkgbase.
    #[serde(default)]
    pub priority: i32,
}

fn default_depth() -> u32 {
    3
}
