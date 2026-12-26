use k8s_openapi::api::core::v1::{PodCondition, ResourceRequirements};
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Artifact, Condition, Time};
use crate::Arch;

/// One build of one Package, run as exactly one Job. Named `{package}.{n}`
/// and owned by its Package.
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "aur-operator.bo0tzz.me",
    version = "v1alpha1",
    kind = "PackageBuild",
    doc = "One build of one Package, run as exactly one Job.",
    namespaced,
    status = "PackageBuildStatus",
    shortname = "pbuild",
    category = "aur-operator",
    printcolumn = r#"{"name":"Package","type":"string","jsonPath":".spec.package"}"#,
    printcolumn = r#"{"name":"Version","type":"string","jsonPath":".spec.version"}"#,
    printcolumn = r#"{"name":"Reason","type":"string","jsonPath":".spec.reason"}"#,
    printcolumn = r#"{"name":"Phase","type":"string","jsonPath":".status.phase"}"#,
    printcolumn = r#"{"name":"Age","type":"date","jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct PackageBuildSpec {
    pub package: String,
    pub pkgbase: String,
    pub profile: String,
    pub arch: Arch,
    pub source: BuildSource,
    /// Expected version, from `.SRCINFO`. VCS packages may build a newer one.
    pub version: String,
    /// For VCS packages: the upstream ref (`git ls-remote`) this build is for,
    /// copied from `Package.status.upstream.vcsRef`. The publisher records it
    /// in `Package.status.published`. Empty otherwise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vcs_ref: String,
    /// The only package names the publisher accepts from this build.
    pub pkgnames: Vec<String>,
    pub reason: BuildReason,
    /// Replaces the PKGBUILD's `pkgrel`, so that pacman sees a rebuild of a
    /// published version as newer, e.g. `1.1` for `1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pkgrel: Option<String>,
    /// `Package.status.staleNeeds` when the build was created. The publisher
    /// records it in `Package.status.published`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_needs: Vec<String>,
    /// The Package's rebuild annotation when the build was created. The
    /// publisher records it in `Package.status.published`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rebuild_request: String,
    /// The build container's resources, copied from the profile when the
    /// build was created. Unset only on builds from before v0.3.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BuildSource {
    pub url: String,
    /// Always a full commit hash, never a branch.
    pub commit: String,
    #[serde(default)]
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum BuildReason {
    New,
    Update,
    Vcs,
    Retry,
    Manual,
    /// A published version again: a need went stale or a rebuild was asked for.
    Rebuild,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Phase {
    #[default]
    Pending,
    Running,
    /// Only after the publisher has published the artifacts.
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PackageBuildStatus {
    #[serde(default)]
    pub phase: Phase,
    /// The Job's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Time>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<Time>,
    /// Set by the publisher.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Artifact>,
    #[serde(default, rename = "logURL", skip_serializing_if = "Option::is_none")]
    pub log_url: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// `PodScheduled`, mirrored from the build pod with [`pod_scheduled_condition`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}

/// The build pod's `PodScheduled` condition as a `PackageBuild` condition.
///
/// A `PodCondition` may leave out `reason`, `message` and
/// `lastTransitionTime` (it does on successful scheduling), but a `Condition`
/// requires them. Missing ones become: reason `Scheduled` when the status is
/// `True`, `Unknown` otherwise; an empty message; `now`.
pub fn pod_scheduled_condition(pod: &PodCondition, now: Time, observed_generation: Option<i64>) -> Condition {
    let reason = pod
        .reason
        .clone()
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| if pod.status == "True" { "Scheduled" } else { "Unknown" }.to_owned());
    Condition {
        type_: super::condition::POD_SCHEDULED.to_owned(),
        status: pod.status.clone(),
        reason,
        message: pod.message.clone().unwrap_or_default(),
        last_transition_time: pod.last_transition_time.clone().unwrap_or(now),
        observed_generation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(s: &str) -> Time {
        serde_json::from_value(serde_json::json!(s)).unwrap()
    }

    #[test]
    fn mirrors_unschedulable_then_scheduled() {
        let now = time("2026-12-23T12:00:00Z");
        let unschedulable = PodCondition {
            type_: "PodScheduled".into(),
            status: "False".into(),
            reason: Some("Unschedulable".into()),
            message: Some("0/3 nodes are available: 3 node(s) didn't match Pod's node affinity/selector.".into()),
            last_transition_time: Some(time("2026-12-23T11:00:00Z")),
            ..Default::default()
        };
        let c = pod_scheduled_condition(&unschedulable, now.clone(), Some(1));
        assert_eq!(
            (c.type_.as_str(), c.status.as_str(), c.reason.as_str()),
            ("PodScheduled", "False", "Unschedulable")
        );
        assert!(c.message.contains("node affinity/selector"));
        assert_eq!(c.last_transition_time, time("2026-12-23T11:00:00Z"));

        let scheduled = PodCondition {
            type_: "PodScheduled".into(),
            status: "True".into(),
            ..Default::default()
        };
        let c = pod_scheduled_condition(&scheduled, now.clone(), Some(1));
        assert_eq!(
            (c.status.as_str(), c.reason.as_str(), c.message.as_str()),
            ("True", "Scheduled", "")
        );
        assert_eq!(c.last_transition_time, now);
    }
}
