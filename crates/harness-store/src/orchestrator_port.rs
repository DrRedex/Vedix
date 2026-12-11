//! [`StageStorePort`] adapter bridging [`HarnessStore`] to `harness-core`'s Stage 0–3 orchestrator.

use async_trait::async_trait;
use harness_core::{
    Artifact, Blake3Hash, Decision, Domain, Iteration, IterationId, Message, OrchestratorError,
    Project, ProjectId, Stage, StageArtifactWrite, StageDecisionWrite, StageMessageWrite,
    StageStorePort, StageVerificationWrite, Thread, ThreadId, ThreadStatus, TransitionOutcome,
    Verification,
};

use crate::error::StoreError;
use crate::params::{NewArtifactBytes, NewDecision, NewMessage, NewVerification};
use crate::store::HarnessStore;

fn map_store_err(err: StoreError) -> OrchestratorError {
    match err {
        StoreError::Fsm(fsm) => OrchestratorError::Fsm(fsm),
        other => OrchestratorError::Store(other.to_string()),
    }
}

#[async_trait]
impl StageStorePort for HarnessStore {
    async fn get_project(&self, id: ProjectId) -> Result<Project, OrchestratorError> {
        HarnessStore::get_project(self, id)
            .await
            .map_err(map_store_err)
    }

    async fn get_iteration(&self, id: IterationId) -> Result<Iteration, OrchestratorError> {
        HarnessStore::get_iteration(self, id)
            .await
            .map_err(map_store_err)
    }

    async fn list_iterations_for_project(
        &self,
        project_id: ProjectId,
    ) -> Result<Vec<Iteration>, OrchestratorError> {
        HarnessStore::list_iterations_for_project(self, project_id)
            .await
            .map_err(map_store_err)
    }

    async fn active_decisions_at_stage(
        &self,
        iteration_id: IterationId,
        up_to_stage: Stage,
    ) -> Result<Vec<Decision>, OrchestratorError> {
        HarnessStore::active_decisions_at_stage(self, iteration_id, up_to_stage)
            .await
            .map_err(map_store_err)
    }

    async fn list_artifacts_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> Result<Vec<Artifact>, OrchestratorError> {
        HarnessStore::list_artifacts_for_iteration(self, iteration_id, stage)
            .await
            .map_err(map_store_err)
    }

    async fn read_cas_bytes(&self, hash: &Blake3Hash) -> Result<Vec<u8>, OrchestratorError> {
        HarnessStore::read_cas_bytes(self, hash)
            .await
            .map_err(map_store_err)
    }

    async fn store_artifact_bytes(
        &self,
        input: StageArtifactWrite,
    ) -> Result<Artifact, OrchestratorError> {
        HarnessStore::store_artifact_bytes(
            self,
            NewArtifactBytes {
                iteration_id: input.iteration_id,
                stage: input.stage,
                domain: input.domain,
                kind: input.kind,
                logical_name: input.logical_name,
                file_path: input.file_path,
                bytes: input.bytes,
                mime_type: input.mime_type,
                metadata_json: input.metadata_json,
            },
        )
        .await
        .map_err(map_store_err)
    }

    async fn list_threads_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> Result<Vec<Thread>, OrchestratorError> {
        HarnessStore::list_threads_for_iteration(self, iteration_id, stage)
            .await
            .map_err(map_store_err)
    }

    async fn create_thread(
        &self,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        title: String,
    ) -> Result<Thread, OrchestratorError> {
        HarnessStore::create_thread(self, iteration_id, stage, domain, title)
            .await
            .map_err(map_store_err)
    }

    async fn update_thread_status(
        &self,
        thread_id: ThreadId,
        status: ThreadStatus,
    ) -> Result<Thread, OrchestratorError> {
        HarnessStore::update_thread_status(self, thread_id, status)
            .await
            .map_err(map_store_err)
    }

    async fn append_message(&self, input: StageMessageWrite) -> Result<Message, OrchestratorError> {
        HarnessStore::append_message(
            self,
            NewMessage {
                thread_id: input.thread_id,
                role: input.role,
                content: input.content,
                model_id: input.model_id,
                token_usage: input.token_usage,
                tool_calls_json: input.tool_calls_json,
            },
        )
        .await
        .map_err(map_store_err)
    }

    async fn commit_decision(
        &self,
        input: StageDecisionWrite,
    ) -> Result<Decision, OrchestratorError> {
        HarnessStore::commit_decision(
            self,
            NewDecision {
                iteration_id: input.iteration_id,
                stage: input.stage,
                domain: input.domain,
                title: input.title,
                rationale: input.rationale,
                constraint_json: input.constraint_json,
                supersedes_decision_id: input.supersedes_decision_id,
            },
        )
        .await
        .map_err(map_store_err)
    }

    async fn advance_iteration_stage(
        &self,
        iteration_id: IterationId,
        required_domains: &[Domain],
    ) -> Result<(Iteration, TransitionOutcome), OrchestratorError> {
        HarnessStore::advance_iteration_stage(self, iteration_id, required_domains)
            .await
            .map_err(map_store_err)
    }

    async fn branch_iteration(
        &self,
        parent_id: IterationId,
        branch_stage: Stage,
        new_version_tag: String,
    ) -> Result<Iteration, OrchestratorError> {
        HarnessStore::branch_iteration(self, parent_id, branch_stage, new_version_tag)
            .await
            .map_err(map_store_err)
    }

    async fn record_verification(
        &self,
        input: StageVerificationWrite,
    ) -> Result<Verification, OrchestratorError> {
        HarnessStore::record_verification(
            self,
            NewVerification {
                artifact_id: input.artifact_id,
                tier: input.tier,
                status: input.status,
                metrics_json: input.metrics_json,
                report_md: input.report_md,
            },
        )
        .await
        .map_err(map_store_err)
    }

    async fn list_verifications_for_iteration(
        &self,
        iteration_id: IterationId,
    ) -> Result<Vec<Verification>, OrchestratorError> {
        HarnessStore::list_verifications_for_iteration(self, iteration_id, None)
            .await
            .map_err(map_store_err)
    }
}
