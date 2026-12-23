use std::collections::BTreeMap;
use std::time;

use k8s_openapi::api::core::v1::ResourceRequirements;
use kube::CustomResource;
use kube::core::Duration;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Arch;

/// The build timeout when a profile sets none: the Job's `activeDeadlineSeconds`.
pub const DEFAULT_TIMEOUT: time::Duration = time::Duration::from_secs(3 * 60 * 60);

/// A build target. Each profile gets its own repo, served at `/repo/{profile}/{arch}/`.
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "aur-operator.bo0tzz.me",
    version = "v1alpha1",
    kind = "BuildProfile",
    doc = "A build target. Each profile gets its own repo, served at `/repo/{profile}/{arch}/`.",
    shortname = "bprof",
    category = "aur-operator",
    printcolumn = r#"{"name":"Arch","type":"string","jsonPath":".spec.arch"}"#,
    printcolumn = r#"{"name":"Age","type":"date","jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct BuildProfileSpec {
    /// pacman's arch name. Builds run natively, on nodes whose `kubernetes.io/arch` matches.
    pub arch: Arch,
    /// Appended to the builder's default `makepkg.conf`. Set `-march`
    /// explicitly; `native` would mean the build node's CPU.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub makepkg_conf: String,
    /// Scheduling for the build pods, merged over the defaults (which always
    /// include `kubernetes.io/arch`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_selector: BTreeMap<String, String>,
    /// Resources for the build container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,
    /// The Job's `activeDeadlineSeconds`, as a Go duration (`3h`). Default: 3h.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Duration>,
}

impl BuildProfileSpec {
    /// The build timeout, with the default applied.
    pub fn timeout(&self) -> time::Duration {
        self.timeout.map_or(DEFAULT_TIMEOUT, Into::into)
    }
}
