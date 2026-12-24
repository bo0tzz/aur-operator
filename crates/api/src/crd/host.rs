use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Condition, Time};
use crate::Arch;

/// A machine that may report. Named after the host, a DNS label. The
/// controller gives it a ServiceAccount and keeps its report token in the
/// Secret `aur-operator-host-{name}`.
#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "aur-operator.bo0tzz.me",
    version = "v1alpha1",
    kind = "Host",
    doc = "A machine that may report. Named after the host, a DNS label. The controller gives it a ServiceAccount and keeps its report token in the Secret `aur-operator-host-{name}`.",
    namespaced,
    status = "HostStatus",
    category = "aur-operator",
    printcolumn = r#"{"name":"Profile","type":"string","jsonPath":".status.profile"}"#,
    printcolumn = r#"{"name":"Packages","type":"integer","jsonPath":".status.packages"}"#,
    printcolumn = r#"{"name":"Reported","type":"date","jsonPath":".status.lastReportAt"}"#,
    printcolumn = r#"{"name":"Token expires","type":"date","jsonPath":".status.token.expiresAt"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct HostSpec {}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    /// When intake last accepted a report from this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report_at: Option<Time>,
    /// The profile of the last accepted report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<Arch>,
    /// How many packages the last accepted report listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packages: Option<u32>,
    /// The token in the Secret, written by the controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<HostToken>,
    /// `ReportRejected`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HostToken {
    /// The ServiceAccount it was issued for. Deleting that ServiceAccount revokes it.
    #[serde(rename = "serviceAccountUID")]
    pub service_account_uid: String,
    pub issued_at: Time,
    /// The API server can cap a token's lifetime below what the controller asks for.
    pub expires_at: Time,
}
