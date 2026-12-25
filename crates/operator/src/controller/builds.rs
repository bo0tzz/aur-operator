//! A PackageBuild's status from its Job and pods, without I/O
//! (`docs/design.md` § PackageBuild and § The Job).
//!
//! The controller moves a build from `Pending` to `Running` once its pod is
//! scheduled, and to `Failed` when the Job fails. Only the publisher sets
//! `Succeeded`, after it has published the artifacts; a Job that completes
//! without that counts as `Failed`.

use std::time::Duration;

use aur_operator_api::crd::{
    FAILURE_OOM_KILLED, PackageBuild, PackageBuildStatus, Phase, Time, pod_scheduled_condition,
};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use kube::ResourceExt;

use super::schedule::is_terminal;

/// How long the publisher has to record `finish` after the pod exits 0.
pub const FINISH_GRACE: Duration = Duration::from_secs(60);

/// What to do about a build.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Observed {
    /// Create its Job.
    pub create_job: bool,
    /// The new status, when it changed.
    pub status: Option<PackageBuildStatus>,
    /// Look again after this long.
    pub requeue: Option<Duration>,
}

fn condition<'a>(job: &'a Job, type_: &str) -> Option<&'a k8s_openapi::api::batch::v1::JobCondition> {
    job.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| c.type_ == type_ && c.status == "True")
}

/// The newest pod, by creation time.
fn newest_pod<'a>(pods: &[&'a Pod]) -> Option<&'a Pod> {
    pods.iter()
        .copied()
        .max_by_key(|p| (p.metadata.creation_timestamp.clone().map(|t| t.0), p.name_any()))
}

/// Why the build pod failed, in one line: its exit code, its reason, and the
/// error line of its termination message (the end of its log, with
/// `FallbackToLogsOnError`). An OOM kill's log tail is whatever was running
/// at the time, so it gets none.
fn pod_failure(pod: &Pod) -> Option<String> {
    let statuses = pod.status.as_ref()?.container_statuses.as_ref()?;
    let terminated = statuses.iter().find_map(|s| s.state.as_ref()?.terminated.as_ref())?;
    let mut out = format!("exit code {}", terminated.exit_code);
    let reason = terminated.reason.as_deref().filter(|r| !r.is_empty() && *r != "Error");
    if let Some(reason) = reason {
        out.push_str(&format!(" ({reason})"));
    }
    if reason == Some("OOMKilled") {
        return Some(out);
    }
    if let Some(line) = terminated.message.as_deref().and_then(error_line) {
        out.push_str(": ");
        out.push_str(&line);
    }
    Some(out)
}

/// Is a failed Job's pod still without its container's exit? The Job and Pod
/// watches are independent, so the Job's failure can arrive first, and the
/// exit holds the reason for it.
pub fn exit_not_seen(job: Option<&Job>, pods: &[&Pod]) -> bool {
    let exited = |p: &Pod| {
        p.status
            .as_ref()
            .and_then(|s| s.container_statuses.as_ref())
            .is_some_and(|c| {
                c.iter()
                    .any(|s| s.state.as_ref().is_some_and(|s| s.terminated.is_some()))
            })
    };
    job.is_some_and(|j| condition(j, "Failed").is_some()) && !newest_pod(pods).is_some_and(exited)
}

/// The message for a build whose container was killed for lack of memory,
/// going by the container's terminated reason: the kill can leave any exit
/// code. A container with no memory limit is killed when its node runs out.
fn oom_kill(pod: &Pod) -> Option<String> {
    let status = pod.status.as_ref()?.container_statuses.as_ref()?.iter().find(|s| {
        s.state
            .as_ref()
            .and_then(|s| s.terminated.as_ref())
            .is_some_and(|t| t.reason.as_deref() == Some(FAILURE_OOM_KILLED))
    })?;
    let limit = pod
        .spec
        .as_ref()
        .and_then(|s| s.containers.iter().find(|c| c.name == status.name))
        .and_then(|c| c.resources.as_ref()?.limits.as_ref()?.get("memory"));
    Some(match limit {
        Some(limit) => format!(
            "the build ran out of memory at its {} limit; raise the profile's memory limit",
            limit.0
        ),
        None => "the build was killed when its node ran out of memory; it has no memory limit".to_owned(),
    })
}

const ERROR_LINE_MAX: usize = 300;

/// The last error line of a log tail (makepkg's or the builder's), else its
/// last line, cut to [`ERROR_LINE_MAX`] characters.
fn error_line(tail: &str) -> Option<String> {
    let lines = || tail.split(['\n', '\r']).map(str::trim).filter(|l| !l.is_empty());
    let line = lines()
        .rfind(|l| l.starts_with("==> ERROR:") || l.starts_with("==> aur-operator: ERROR:"))
        .or_else(|| lines().next_back())?;
    if line.chars().count() <= ERROR_LINE_MAX {
        return Some(line.to_owned());
    }
    let mut out: String = line.chars().take(ERROR_LINE_MAX - 1).collect();
    out.push('…');
    Some(out)
}

/// Looks at a build's Job and its pods.
pub fn observe(build: &PackageBuild, job: Option<&Job>, pods: &[&Pod], now: Timestamp) -> Observed {
    let old = build.status.clone().unwrap_or_default();
    if is_terminal(old.phase) {
        return Observed::default();
    }
    let mut status = old.clone();
    let now_t = Time(now);
    let fail = |status: &mut PackageBuildStatus, message: String| {
        status.phase = Phase::Failed;
        status.finished_at = Some(now_t.clone());
        status.message = message;
    };

    let mut out = Observed::default();
    match job {
        None if old.job.is_some() => fail(
            &mut status,
            format!(
                "Job {} was deleted before the build finished",
                old.job.as_deref().unwrap_or_default()
            ),
        ),
        // The caller records `job` once the Job exists.
        None => out.create_job = true,
        Some(job) => {
            status.job = Some(job.name_any());
            let pod = newest_pod(pods);
            if let Some(scheduled) = pod.and_then(|p| {
                p.status
                    .as_ref()?
                    .conditions
                    .as_ref()?
                    .iter()
                    .find(|c| c.type_ == "PodScheduled")
            }) {
                let mirrored = pod_scheduled_condition(scheduled, now_t.clone(), build.metadata.generation);
                // Keep the old time when nothing changed, so the status settles.
                let unchanged = status.conditions.iter().any(|c| {
                    c.type_ == mirrored.type_
                        && c.status == mirrored.status
                        && c.reason == mirrored.reason
                        && c.message == mirrored.message
                });
                if !unchanged {
                    status.conditions.retain(|c| c.type_ != mirrored.type_);
                    status.conditions.push(mirrored.clone());
                }
                if mirrored.status == "True" && status.phase == Phase::Pending {
                    status.phase = Phase::Running;
                    status.started_at = Some(now_t.clone());
                }
            }

            if condition(job, "Failed").is_some()
                && let Some(message) = pod.and_then(oom_kill)
            {
                status.failure_reason = FAILURE_OOM_KILLED.to_owned();
                fail(&mut status, message);
            } else if let Some(failed) = condition(job, "Failed") {
                let mut message = match failed.reason.as_deref() {
                    Some("DeadlineExceeded") => format!(
                        "timed out after {}s",
                        job.spec
                            .as_ref()
                            .and_then(|s| s.active_deadline_seconds)
                            .unwrap_or_default()
                    ),
                    _ => "the build pod failed".to_owned(),
                };
                if let Some(detail) = pod.and_then(pod_failure) {
                    message.push_str(": ");
                    message.push_str(&detail);
                }
                fail(&mut status, message);
            } else if let Some(complete) = condition(job, "Complete").or_else(|| condition(job, "SuccessCriteriaMet")) {
                let done = job
                    .status
                    .as_ref()
                    .and_then(|s| s.completion_time.clone())
                    .or(complete.last_transition_time.clone())
                    .map(|t| t.0)
                    .unwrap_or(now);
                let deadline = done
                    .checked_add(SignedDuration::try_from(FINISH_GRACE).unwrap_or_default())
                    .unwrap_or(now);
                if deadline <= now {
                    fail(
                        &mut status,
                        "the build pod exited 0 but the publisher never recorded its finish".to_owned(),
                    );
                } else {
                    out.requeue = Some(FINISH_GRACE);
                }
            }
        }
    }
    if status != old {
        out.status = Some(status);
    }
    out
}

#[cfg(test)]
mod tests {
    use k8s_openapi::api::batch::v1::{JobCondition, JobStatus};
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateTerminated, ContainerStatus, PodCondition, PodStatus,
    };

    use super::*;
    use crate::controller::schedule::tests::{build, package, state, ts};

    const NOW: &str = "2026-12-23T12:00:00Z";

    fn b(phase: Phase, job: Option<&str>) -> PackageBuild {
        let p = package("paru", Some(state("a", "1-1")), None);
        let mut b = build(&p, 7, phase, 1, None);
        let s = b.status.as_mut().unwrap();
        s.job = job.map(str::to_owned);
        s.message.clear();
        s.log_url = None;
        b
    }

    fn job(conditions: &[(&str, &str)], completed: Option<&str>) -> Job {
        Job {
            metadata: kube::api::ObjectMeta {
                name: Some("p.paru.7".into()),
                ..Default::default()
            },
            spec: Some(k8s_openapi::api::batch::v1::JobSpec {
                active_deadline_seconds: Some(5400),
                ..Default::default()
            }),
            status: Some(JobStatus {
                conditions: Some(
                    conditions
                        .iter()
                        .map(|(t, r)| JobCondition {
                            type_: (*t).into(),
                            status: "True".into(),
                            reason: Some((*r).into()),
                            ..Default::default()
                        })
                        .collect(),
                ),
                completion_time: completed.map(|c| Time(ts(c))),
                ..Default::default()
            }),
        }
    }

    fn pod(scheduled: bool, exit: Option<(i32, &str)>) -> Pod {
        Pod {
            metadata: kube::api::ObjectMeta {
                name: Some("p.paru.7-abcde".into()),
                creation_timestamp: Some(Time(ts("2026-12-23T11:00:00Z"))),
                ..Default::default()
            },
            spec: None,
            status: Some(PodStatus {
                conditions: Some(vec![PodCondition {
                    type_: "PodScheduled".into(),
                    status: if scheduled { "True" } else { "False" }.into(),
                    reason: (!scheduled).then(|| "Unschedulable".into()),
                    message: (!scheduled).then(|| "0/3 nodes are available".into()),
                    ..Default::default()
                }]),
                container_statuses: exit.map(|(code, message)| {
                    vec![ContainerStatus {
                        name: "build".into(),
                        state: Some(ContainerState {
                            terminated: Some(ContainerStateTerminated {
                                exit_code: code,
                                message: Some(message.into()),
                                reason: Some("Error".into()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }]
                }),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn a_new_build_gets_a_job() {
        let o = observe(&b(Phase::Pending, None), None, &[], ts(NOW));
        assert!(o.create_job);
        assert_eq!(o.status, None);
    }

    #[test]
    fn a_lost_job_fails_the_build() {
        let o = observe(&b(Phase::Running, Some("p.paru.7")), None, &[], ts(NOW));
        let s = o.status.unwrap();
        assert_eq!(s.phase, Phase::Failed);
        assert!(s.message.contains("was deleted"));
        assert!(!o.create_job);
    }

    #[test]
    fn mirrors_scheduling_and_starts_running() {
        let build = b(Phase::Pending, Some("p.paru.7"));
        let j = job(&[], None);
        let unschedulable = pod(false, None);
        let o = observe(&build, Some(&j), &[&unschedulable], ts(NOW));
        let s = o.status.unwrap();
        assert_eq!(s.phase, Phase::Pending);
        assert_eq!(s.conditions[0].reason, "Unschedulable");
        assert_eq!(s.conditions[0].message, "0/3 nodes are available");

        let mut pending = build.clone();
        pending.status = Some(s);
        // Nothing new: no write.
        assert_eq!(observe(&pending, Some(&j), &[&unschedulable], ts(NOW)).status, None);

        let scheduled = pod(true, None);
        let s = observe(&pending, Some(&j), &[&scheduled], ts(NOW)).status.unwrap();
        assert_eq!(s.phase, Phase::Running);
        assert_eq!(s.conditions.len(), 1);
        assert_eq!(s.conditions[0].status, "True");
        assert!(s.started_at.is_some());
    }

    #[test]
    fn failed_jobs_fail_the_build_with_the_pods_message() {
        let build = b(Phase::Running, Some("p.paru.7"));
        let j = job(&[("Failed", "BackoffLimitExceeded")], None);
        let p = pod(true, Some((4, "==> ERROR: A failure occurred in build().")));
        let s = observe(&build, Some(&j), &[&p], ts(NOW)).status.unwrap();
        assert_eq!(s.phase, Phase::Failed);
        assert_eq!(
            s.message,
            "the build pod failed: exit code 4: ==> ERROR: A failure occurred in build()."
        );
        let j = job(&[("Failed", "DeadlineExceeded")], None);
        let s = observe(&build, Some(&j), &[], ts(NOW)).status.unwrap();
        assert_eq!(s.message, "timed out after 5400s");
    }

    #[test]
    fn a_failed_pods_message_is_one_line() {
        let mut oom = pod(
            true,
            Some((
                137,
                "   Compiling czkawka_core v8.0.0\nrustc --crate-name czkawka_core --edition=2021",
            )),
        );
        let with_reason = |p: &mut Pod, reason: &str| {
            p.status.as_mut().unwrap().container_statuses.as_mut().unwrap()[0]
                .state
                .as_mut()
                .unwrap()
                .terminated
                .as_mut()
                .unwrap()
                .reason = Some(reason.into());
        };
        with_reason(&mut oom, "OOMKilled");
        assert_eq!(pod_failure(&oom).unwrap(), "exit code 137 (OOMKilled)");

        let mut start = pod(
            true,
            Some((128, "exec: \"/usr/local/bin/aur-operator-build\": permission denied")),
        );
        with_reason(&mut start, "StartError");
        assert_eq!(
            pod_failure(&start).unwrap(),
            "exit code 128 (StartError): exec: \"/usr/local/bin/aur-operator-build\": permission denied"
        );

        let tail = "==> ERROR: A failure occurred in build().\n    Aborting...\n\
                    ==> aur-operator: ERROR: failed while building: makepkg exited with exit status: 4\n\
                    ==> Removing ERROR.log\n";
        assert_eq!(
            pod_failure(&pod(true, Some((1, tail)))).unwrap(),
            "exit code 1: ==> aur-operator: ERROR: failed while building: makepkg exited with exit status: 4"
        );

        assert_eq!(
            pod_failure(&pod(
                true,
                Some((1, "Downloading 10%\rDownloading 100%\rcurl: (22) 404\n"))
            ))
            .unwrap(),
            "exit code 1: curl: (22) 404"
        );

        let long = format!("note: {}\n", "x".repeat(400));
        let line = pod_failure(&pod(true, Some((1, long.as_str())))).unwrap();
        assert!(!line.contains('\n'));
        assert!(line.ends_with('…'));
        assert_eq!(line.chars().count(), "exit code 1: ".len() + ERROR_LINE_MAX);
    }

    #[test]
    fn an_oom_killed_pod_fails_the_build_with_its_own_reason() {
        let build = b(Phase::Running, Some("p.paru.7"));
        let j = job(&[("Failed", "BackoffLimitExceeded")], None);
        let mut p = pod(true, Some((137, "   Compiling czkawka_core v8.0.0")));
        let statuses = p.status.as_mut().unwrap().container_statuses.as_mut().unwrap();
        statuses[0].state.as_mut().unwrap().terminated.as_mut().unwrap().reason = Some("OOMKilled".into());
        let s = observe(&build, Some(&j), &[&p], ts(NOW)).status.unwrap();
        assert_eq!(s.phase, Phase::Failed);
        assert_eq!(s.failure_reason, "OOMKilled");
        assert_eq!(
            s.message,
            "the build was killed when its node ran out of memory; it has no memory limit"
        );

        p.spec = Some(
            serde_json::from_value(serde_json::json!({
                "containers": [{"name": "build", "resources": {"limits": {"cpu": "4", "memory": "8Gi"}}}],
            }))
            .unwrap(),
        );
        let s = observe(&build, Some(&j), &[&p], ts(NOW)).status.unwrap();
        assert_eq!(s.failure_reason, "OOMKilled");
        assert_eq!(
            s.message,
            "the build ran out of memory at its 8Gi limit; raise the profile's memory limit"
        );

        let other = pod(true, Some((137, "Killed")));
        let s = observe(&build, Some(&j), &[&other], ts(NOW)).status.unwrap();
        assert_eq!(s.failure_reason, "");
    }

    #[test]
    fn a_failed_job_seen_before_its_pods_exit_needs_the_pods_read_again() {
        let failed = job(&[("Failed", "BackoffLimitExceeded")], None);
        let running = pod(true, None);
        let exited = pod(true, Some((137, "")));
        assert!(exit_not_seen(Some(&failed), &[&running]));
        assert!(exit_not_seen(Some(&failed), &[]));
        assert!(!exit_not_seen(Some(&failed), &[&exited]));
        assert!(!exit_not_seen(Some(&job(&[], None)), &[&running]));
        assert!(!exit_not_seen(None, &[]));
    }

    #[test]
    fn a_completed_job_without_finish_fails_after_a_grace_period() {
        let build = b(Phase::Running, Some("p.paru.7"));
        let j = job(&[("Complete", "")], Some("2026-12-23T11:59:30Z"));
        let o = observe(&build, Some(&j), &[], ts(NOW));
        assert_eq!(o.status, None);
        assert_eq!(o.requeue, Some(FINISH_GRACE));
        let j = job(&[("Complete", "")], Some("2026-12-23T11:50:00Z"));
        let s = observe(&build, Some(&j), &[], ts(NOW)).status.unwrap();
        assert_eq!(s.phase, Phase::Failed);
        assert!(s.message.contains("never recorded its finish"));
    }

    #[test]
    fn terminal_builds_are_left_alone() {
        let j = job(&[("Failed", "BackoffLimitExceeded")], None);
        assert_eq!(
            observe(&b(Phase::Succeeded, Some("p.paru.7")), Some(&j), &[], ts(NOW)),
            Observed::default()
        );
        assert_eq!(
            observe(&b(Phase::Failed, None), None, &[], ts(NOW)),
            Observed::default()
        );
    }
}
