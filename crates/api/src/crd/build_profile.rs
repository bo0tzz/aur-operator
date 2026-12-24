use std::collections::BTreeMap;
use std::time;

use k8s_openapi::api::core::v1::{ResourceRequirements, Toleration};
use kube::core::Duration;
use kube::{CustomResource, KubeSchema};
use serde::{Deserialize, Serialize};

use crate::Arch;

/// The build timeout when a profile sets none: the Job's `activeDeadlineSeconds`.
pub const DEFAULT_TIMEOUT: time::Duration = time::Duration::from_secs(3 * 60 * 60);

/// A build target. Each profile gets its own repo, served at `/pacman/repo/{profile}/{arch}/`.
#[derive(CustomResource, KubeSchema, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[kube(
    group = "aur-operator.bo0tzz.me",
    version = "v1alpha1",
    kind = "BuildProfile",
    doc = "A build target. Each profile gets its own repo, served at `/pacman/repo/{profile}/{arch}/`.",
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
    /// Tolerations for the build pods, at most 32.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 32))]
    #[x_kube(validation = Rule::new("self.all(t, !has(t.operator) || t.operator != 'Exists' || !has(t.value) || size(t.value) == 0)").message("a toleration with operator Exists must not set a value"))]
    pub tolerations: Vec<Toleration>,
    /// The PriorityClass of the build pods.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_class_name: Option<String>,
    /// Resources for the build container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,
    /// The Job's `activeDeadlineSeconds`, as a positive Go duration (`3h`). Default: 3h.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[x_kube(validation = Rule::new("duration(self) > duration('0s')").message("must be a positive duration, e.g. 3h or 90m"))]
    pub timeout: Option<Duration>,
}

/// A profile timeout that can't be a Job deadline.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("timeout {0} is not positive")]
pub struct InvalidTimeout(pub String);

impl BuildProfileSpec {
    /// The build timeout, with the default applied. Zero and negative
    /// durations are errors: `activeDeadlineSeconds` must be positive.
    pub fn timeout(&self) -> Result<time::Duration, InvalidTimeout> {
        let Some(timeout) = self.timeout else {
            return Ok(DEFAULT_TIMEOUT);
        };
        let duration = time::Duration::from(timeout);
        if timeout.is_negative() || duration.is_zero() {
            return Err(InvalidTimeout(timeout.to_string()));
        }
        Ok(duration)
    }

    /// The Job's `activeDeadlineSeconds`: the timeout rounded up to whole seconds.
    pub fn active_deadline_seconds(&self) -> Result<i64, InvalidTimeout> {
        let timeout = self.timeout()?;
        let secs = timeout.as_secs() + u64::from(timeout.subsec_nanos() > 0);
        Ok(i64::try_from(secs).unwrap_or(i64::MAX))
    }
}

#[cfg(test)]
mod tests {
    use kube::CustomResourceExt;

    use super::*;

    fn spec(timeout: Option<&str>) -> Result<BuildProfileSpec, serde_json::Error> {
        serde_json::from_value(serde_json::json!({ "arch": "x86_64", "timeout": timeout }))
    }

    #[test]
    fn timeout_defaults_to_three_hours() {
        assert_eq!(spec(None).unwrap().timeout(), Ok(DEFAULT_TIMEOUT));
        assert_eq!(
            spec(Some("90m")).unwrap().timeout(),
            Ok(time::Duration::from_secs(90 * 60))
        );
    }

    #[test]
    fn rejects_zero_and_negative_timeouts() {
        assert!(spec(Some("-3h")).unwrap().timeout().is_err());
        assert!(spec(Some("0s")).unwrap().timeout().is_err());
    }

    #[test]
    fn deadline_rounds_up_to_whole_seconds() {
        let deadline = |t| spec(Some(t)).unwrap().active_deadline_seconds().unwrap();
        assert_eq!(deadline("500ms"), 1);
        assert_eq!(deadline("90m"), 5400);
        assert_eq!(deadline("1.5s"), 2);
        assert_eq!(spec(None).unwrap().active_deadline_seconds(), Ok(10800));
    }

    #[test]
    fn rejects_malformed_timeouts() {
        assert!(spec(Some("3hours")).is_err());
    }

    /// The API server must refuse what the deserializer refuses, or one bad
    /// profile breaks typed lists of all of them.
    #[test]
    fn schema_validates_timeout() {
        let crd = serde_json::to_value(BuildProfile::crd()).unwrap();
        let timeout =
            &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]["timeout"];
        assert_eq!(
            timeout["x-kubernetes-validations"][0]["rule"],
            "duration(self) > duration('0s')"
        );
    }

    #[test]
    fn schema_rejects_exists_tolerations_with_a_value() {
        let crd = serde_json::to_value(BuildProfile::crd()).unwrap();
        let tolerations =
            &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]["tolerations"];
        assert_eq!(
            tolerations["x-kubernetes-validations"][0]["rule"],
            "self.all(t, !has(t.operator) || t.operator != 'Exists' || !has(t.value) || size(t.value) == 0)"
        );
        assert_eq!(
            tolerations["x-kubernetes-validations"][0]["message"],
            "a toleration with operator Exists must not set a value"
        );
    }
}
