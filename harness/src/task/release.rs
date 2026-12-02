use super::{TaskId, TaskManager, TaskStatus};
use crate::artifacts::admin::HumanAuthority;
use crate::artifacts::{
    artifacts_of, Artifact, ArtifactState, Availability, Decision, ReleaseError, Verdict,
};
use crate::result_store::ResultStore;
use chrono::{DateTime, Utc};
use std::path::PathBuf;
use std::sync::Arc;

fn held<'a>(status: &'a mut TaskStatus, artifact_id: &str) -> Option<&'a mut Artifact> {
    let capture = match status {
        TaskStatus::Completed { result, .. } => result.changes.as_mut(),
        TaskStatus::Failed { diagnostics, .. } => diagnostics.changes.as_mut(),
        _ => None,
    };
    capture?
        .artifacts
        .iter_mut()
        .find(|artifact| artifact.id() == artifact_id)
}

static VERDICTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn not_durable(error: impl std::fmt::Display) -> ReleaseError {
    ReleaseError::NotDurable(error.to_string())
}

impl TaskManager {
    pub async fn artifact_lookup(&self, task_id: &TaskId) -> Option<(bool, Vec<Artifact>)> {
        let tasks = self.runner.tasks.read().await;
        let task = tasks.get(task_id)?;
        Some((task.status.is_terminal(), artifacts_of(&task.status)))
    }

    fn retained_in(&self) -> Option<Arc<ResultStore>> {
        self.runner
            .results
            .read()
            .expect("result store lock poisoned")
            .clone()
    }

    pub fn artifact_expiry(&self, task_id: &TaskId) -> Option<DateTime<Utc>> {
        self.retained_in()?.expires_at(task_id)
    }

    async fn amend_artifact<T>(
        &self,
        task_id: &TaskId,
        artifact_id: &str,
        change: impl FnOnce(&mut Artifact) -> Result<T, ReleaseError>,
    ) -> Result<(Artifact, T), ReleaseError> {
        let _turn = VERDICTS.lock().await;
        let (applied, outcome, candidate) = {
            let tasks = self.runner.tasks.read().await;
            let mut candidate = tasks.get(task_id).cloned().ok_or(ReleaseError::NotFound)?;
            let artifact =
                held(&mut candidate.status, artifact_id).ok_or(ReleaseError::NotFound)?;
            let outcome = change(artifact)?;
            (artifact.clone(), outcome, candidate)
        };
        if let Some(store) = self.retained_in() {
            let id = task_id.clone();
            tokio::task::spawn_blocking(move || store.persist_artifacts(&id, || Some(candidate)))
                .await
                .map_err(not_durable)?
                .map_err(not_durable)?;
        }
        let mut tasks = self.runner.tasks.write().await;
        let live = tasks
            .get_mut(task_id)
            .and_then(|task| held(&mut task.status, artifact_id))
            .ok_or(ReleaseError::NotFound)?;
        *live = applied.clone();
        Ok((applied, outcome))
    }

    pub async fn apply_artifact_verdict(
        &self,
        task_id: &TaskId,
        artifact_id: &str,
        verdict: Verdict,
    ) -> Result<Artifact, ReleaseError> {
        self.amend_artifact(task_id, artifact_id, |artifact| artifact.apply(verdict))
            .await
            .map(|(artifact, ())| artifact)
    }

    pub async fn apply_human_decision(
        &self,
        authority: &HumanAuthority,
        task_id: &TaskId,
        artifact_id: &str,
        decision: Decision,
        reason: &str,
    ) -> Result<(Artifact, Verdict), ReleaseError> {
        self.amend_artifact(task_id, artifact_id, |artifact| {
            artifact.apply_human(authority, decision, reason)
        })
        .await
    }

    pub async fn audit_job_info(&self, task_id: &TaskId) -> Option<AuditJobInfo> {
        let tasks = self.runner.tasks.read().await;
        let task = tasks.get(task_id)?;
        Some(AuditJobInfo {
            description: task.description.clone(),
            repo_path: PathBuf::from(&task.repo_path),
        })
    }

    pub async fn unaudited_tasks(&self) -> Vec<TaskId> {
        let tasks = self.runner.tasks.read().await;
        let mut ids: Vec<(DateTime<Utc>, TaskId)> = tasks
            .values()
            .filter(|task| task.status.is_terminal())
            .filter(|task| {
                artifacts_of(&task.status).iter().any(|artifact| {
                    artifact.status() == Availability::Stored
                        && artifact.state() == ArtifactState::Quarantined
                })
            })
            .map(|task| (task.created_at, task.id.clone()))
            .collect();
        ids.sort();
        ids.into_iter().map(|(_, id)| id).collect()
    }

    fn waits(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<TaskId, DateTime<Utc>>> {
        self.runner
            .model_waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn mark_waiting_for_model(&self, task_id: &TaskId) {
        self.waits().entry(task_id.clone()).or_insert_with(Utc::now);
    }

    pub fn clear_waiting_for_model(&self, task_id: &TaskId) {
        self.waits().remove(task_id);
    }

    pub fn waiting_for_model_since(&self, task_id: &TaskId) -> Option<DateTime<Utc>> {
        self.waits().get(task_id).copied()
    }

    pub async fn artifact_overview(&self) -> Vec<ArtifactListing> {
        let tasks = self.runner.tasks.read().await;
        let waits = self.waits().clone();
        let mut listing: Vec<ArtifactListing> = tasks
            .values()
            .filter(|task| task.status.is_terminal())
            .flat_map(|task| {
                artifacts_of(&task.status)
                    .into_iter()
                    .map(|artifact| ArtifactListing {
                        task_id: task.id.clone(),
                        created_at: task.created_at,
                        waiting_since: waits.get(&task.id).copied(),
                        artifact,
                    })
            })
            .collect();
        listing.sort_by(|a, b| (a.created_at, &a.task_id.0).cmp(&(b.created_at, &b.task_id.0)));
        listing
    }

    #[cfg(test)]
    pub(crate) async fn insert_for_test(&self, task: super::Task) {
        self.runner
            .tasks
            .write()
            .await
            .insert(task.id.clone(), task);
    }

    pub fn attach_audit_trigger(&self, trigger: tokio::sync::mpsc::Sender<TaskId>) {
        *self
            .runner
            .audit_trigger
            .write()
            .expect("audit trigger lock poisoned") = Some(trigger);
    }
}

#[derive(Debug, Clone, Default)]
pub struct AuditJobInfo {
    pub description: String,
    pub repo_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ArtifactListing {
    pub task_id: TaskId,
    pub created_at: DateTime<Utc>,
    pub waiting_since: Option<DateTime<Utc>>,
    pub artifact: Artifact,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::gate::tests::{
        artifact, capture_with, secret_diagnostics, secret_result,
    };
    use crate::artifacts::tests::verdict_for;
    use crate::artifacts::{ArtifactState, Decision};
    use crate::result_store::{ResultStore, RESULTS_DIR};
    use crate::task::{Task, TaskStatus};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    const DAY: Duration = Duration::from_secs(86400);

    fn task(id: &str, status: TaskStatus) -> Task {
        let now = Utc::now();
        Task {
            id: TaskId(id.to_string()),
            description: "d".into(),
            repo_path: "/repos/r".into(),
            branch: "HEAD".into(),
            model: "m".into(),
            status,
            created_at: now,
            last_updated_at: now,
            ttl_ms: None,
            not_before: None,
            identity_hint: None,
            origin: None,
            lineage: None,
        }
    }

    fn completed(artifacts: Vec<Artifact>) -> TaskStatus {
        TaskStatus::Completed {
            finished_at: Utc::now(),
            result: secret_result(Some(capture_with(artifacts))),
        }
    }

    async fn restarted(dir: &Path) -> TaskManager {
        let manager = TaskManager::new(0);
        let store = Arc::new(ResultStore::open(dir, DAY).unwrap());
        manager.attach_result_store(store).await;
        manager
    }

    async fn stored(dir: &Path, status: TaskStatus) -> (TaskManager, TaskId) {
        ResultStore::open(dir, DAY)
            .unwrap()
            .persist(&task("t1", status))
            .unwrap();
        (restarted(dir).await, TaskId("t1".into()))
    }

    async fn state_of(manager: &TaskManager, id: &TaskId) -> ArtifactState {
        manager.artifact_lookup(id).await.unwrap().1[0].state()
    }

    #[tokio::test]
    async fn the_wait_for_model_access_keeps_its_first_time_until_cleared() {
        let manager = TaskManager::new(0);
        let id = TaskId("w1".into());
        assert_eq!(manager.waiting_for_model_since(&id), None);
        manager.mark_waiting_for_model(&id);
        let first = manager.waiting_for_model_since(&id).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        manager.mark_waiting_for_model(&id);
        assert_eq!(manager.waiting_for_model_since(&id), Some(first));
        manager
            .insert_for_test(task("w1", completed(vec![artifact(None)])))
            .await;
        let overview = manager.artifact_overview().await;
        assert_eq!(overview[0].waiting_since, Some(first));
        manager.clear_waiting_for_model(&id);
        assert_eq!(manager.waiting_for_model_since(&id), None);
        assert_eq!(manager.artifact_overview().await[0].waiting_since, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_verdict_releases_the_artifact_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let quarantined = artifact(None);
        let (manager, id) = stored(dir.path(), completed(vec![quarantined.clone()])).await;
        assert_eq!(state_of(&manager, &id).await, ArtifactState::Quarantined);
        let before = manager.artifact_expiry(&id).unwrap();
        let verdict = verdict_for(&quarantined, Decision::Released);
        let applied = manager
            .apply_artifact_verdict(&id, "patch", verdict.clone())
            .await
            .unwrap();
        assert_eq!(applied.state(), ArtifactState::Released);
        assert_eq!(state_of(&manager, &id).await, ArtifactState::Released);
        assert_eq!(manager.artifact_expiry(&id), Some(before));
        drop(manager);
        let again = restarted(dir.path()).await;
        let (terminal, artifacts) = again.artifact_lookup(&id).await.unwrap();
        assert!(terminal);
        assert_eq!(artifacts[0].verdict(), Some(&verdict));
        assert_eq!(
            artifacts[0].released_bytes().unwrap(),
            quarantined.bytes_for_audit().unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_tasks_artifact_can_be_judged_too() {
        let dir = tempfile::tempdir().unwrap();
        let quarantined = artifact(None);
        let status = TaskStatus::Failed {
            finished_at: Utc::now(),
            error: "e".into(),
            diagnostics: secret_diagnostics(
                "BuildRegressed",
                Some(capture_with(vec![quarantined.clone()])),
            ),
        };
        let (manager, id) = stored(dir.path(), status).await;
        manager
            .apply_artifact_verdict(&id, "patch", verdict_for(&quarantined, Decision::Rejected))
            .await
            .unwrap();
        drop(manager);
        let again = restarted(dir.path()).await;
        assert_eq!(state_of(&again, &id).await, ArtifactState::Rejected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_targets_and_wrong_hashes_release_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let quarantined = artifact(None);
        let (manager, id) = stored(dir.path(), completed(vec![quarantined.clone()])).await;
        let good = verdict_for(&quarantined, Decision::Released);
        let nobody = TaskId("nobody".into());
        for (task_id, artifact_id) in [(&nobody, "patch"), (&id, "other")] {
            let refused = manager
                .apply_artifact_verdict(task_id, artifact_id, good.clone())
                .await;
            assert_eq!(refused.unwrap_err(), ReleaseError::NotFound);
        }
        let mut swapped = good.clone();
        swapped.sha256 = crate::artifacts::sha256_hex(b"swapped");
        let refused = manager.apply_artifact_verdict(&id, "patch", swapped).await;
        assert_eq!(refused.unwrap_err(), ReleaseError::HashMismatch);
        assert_eq!(state_of(&manager, &id).await, ArtifactState::Quarantined);
        assert!(manager.artifact_lookup(&nobody).await.is_none());
        assert!(manager.artifact_expiry(&nobody).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_without_a_capture_has_nothing_to_release() {
        let dir = tempfile::tempdir().unwrap();
        let cancelled = TaskStatus::Cancelled {
            finished_at: Utc::now(),
            iterations_completed: 0,
        };
        let (manager, id) = stored(dir.path(), cancelled).await;
        let verdict = verdict_for(&artifact(None), Decision::Released);
        let refused = manager.apply_artifact_verdict(&id, "patch", verdict).await;
        assert_eq!(refused.unwrap_err(), ReleaseError::NotFound);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_verdict_that_cannot_be_written_is_reported_as_not_durable() {
        let dir = tempfile::tempdir().unwrap();
        let quarantined = artifact(None);
        let (manager, id) = stored(dir.path(), completed(vec![quarantined.clone()])).await;
        let record = dir.path().join(RESULTS_DIR).join("t1.artifacts.json");
        let original = std::fs::read(&record).unwrap();
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        let verdict = verdict_for(&quarantined, Decision::Released);
        let refused = manager.apply_artifact_verdict(&id, "patch", verdict).await;
        assert!(
            matches!(refused, Err(ReleaseError::NotDurable(_))),
            "{refused:?}"
        );
        assert_eq!(state_of(&manager, &id).await, ArtifactState::Quarantined);
        drop(manager);
        std::fs::remove_dir(&record).unwrap();
        std::fs::write(&record, original).unwrap();
        let again = restarted(dir.path()).await;
        assert_eq!(state_of(&again, &id).await, ArtifactState::Quarantined);
    }

    #[tokio::test]
    async fn without_a_result_store_a_verdict_applies_in_memory_and_nothing_expires() {
        let manager = TaskManager::new(0);
        let quarantined = artifact(None);
        let finished = task("t2", completed(vec![quarantined.clone()]));
        manager
            .runner
            .tasks
            .write()
            .await
            .insert(finished.id.clone(), finished.clone());
        let verdict = verdict_for(&quarantined, Decision::Released);
        manager
            .apply_artifact_verdict(&finished.id, "patch", verdict)
            .await
            .unwrap();
        assert_eq!(
            state_of(&manager, &finished.id).await,
            ArtifactState::Released
        );
        assert_eq!(manager.artifact_expiry(&finished.id), None);
    }
}
