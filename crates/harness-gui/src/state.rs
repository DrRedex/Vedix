//! Pure UI-thread ephemeral state (`UiLocalState`) and bounded per-frame stream draining.
//!
//! Keeping draft inputs, dirty source code buffers, expanded transparency toggles, log filters,
//! and `egui_commonmark::CommonMarkCache` on the UI thread ensures 60+ FPS interactivity without
//! waiting for `tokio` roundtrips.

use std::collections::{HashMap, HashSet, VecDeque};

use egui_commonmark::CommonMarkCache;
use harness_core::{
    ArtifactId, IterationId, MessageId, PriorArtDisposition, ProjectId, TaskCriticalityTier,
    ThreadId,
};

use crate::bridge::{
    AppSnapshot, LogEntry, LogLevel, ParametricSourceSnapshot, StageCardsSnapshot, StreamBuffers,
    TransparencyBlockId,
};
use crate::comparison_view::ComparisonDiffMode;
use crate::viewport::EntityId;

/// Maximum number of token deltas drained from the lock-free queue per UI frame.
pub const MAX_TOKEN_DELTAS_PER_FRAME: usize = 128;
/// Maximum number of verification log entries copied into UI local cache per frame.
pub const MAX_LOGS_PER_FRAME: usize = 256;
/// Maximum number of verification log entries retained on the UI thread.
pub const MAX_UI_LOG_HISTORY: usize = 10_000;

/// Local editable source buffer keyed by [`ArtifactId`], tracking dirty state against CAS content.
#[derive(Debug, Clone)]
pub struct SourceEditorBuffer {
    pub text: String,
    pub dirty: bool,
    pub base_hash: String,
}

/// Active log level filters for the Bottom Dock Verification/Solver Logs tab.
#[derive(Debug, Clone)]
pub struct LogFilterState {
    pub search_query: String,
    pub show_debug: bool,
    pub show_info: bool,
    pub show_warn: bool,
    pub show_error: bool,
    pub auto_scroll: bool,
}

impl Default for LogFilterState {
    fn default() -> Self {
        Self {
            search_query: String::new(),
            show_debug: false,
            show_info: true,
            show_warn: true,
            show_error: true,
            auto_scroll: true,
        }
    }
}

impl LogFilterState {
    /// Pre-normalizes the search query once per frame to avoid per-row allocations.
    #[must_use]
    pub fn normalized_query(&self) -> Option<String> {
        let trimmed = self.search_query.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_ascii_lowercase())
        }
    }

    /// Returns `true` if `entry` matches the active level toggles and pre-lowercased search query.
    #[must_use]
    pub fn matches_with_query(&self, entry: &LogEntry, query_lower: Option<&str>) -> bool {
        let level_ok = match entry.level {
            LogLevel::Debug => self.show_debug,
            LogLevel::Info => self.show_info,
            LogLevel::Warn => self.show_warn,
            LogLevel::Error => self.show_error,
        };
        if !level_ok {
            return false;
        }
        let Some(q) = query_lower else {
            return true;
        };
        entry.message.to_ascii_lowercase().contains(q)
            || entry.source.to_ascii_lowercase().contains(q)
    }

    /// Returns `true` if `entry` matches the active level toggles and case-insensitive search.
    #[must_use]
    pub fn matches(&self, entry: &LogEntry) -> bool {
        let query_lower = self.normalized_query();
        self.matches_with_query(entry, query_lower.as_deref())
    }
}

/// Ephemeral user-edited state for Stage 0–3 structured Human Gate Approval Cards.
#[derive(Debug, Clone, Default)]
pub struct StageCardDraftState {
    pub synced_stage0_hash: Option<String>,
    pub synced_stage1_hash: Option<String>,
    pub synced_stage2_hash: Option<String>,
    pub synced_stage3_hash: Option<String>,

    /// Stage 0 raw idea input & sign-off checklist.
    pub stage0_idea_input: String,
    pub stage0_locked_reqs: HashSet<String>,
    pub stage0_locked_constraints: HashSet<String>,
    pub stage0_notes: String,

    /// Stage 1 prior-art disposition overrides & BibTeX preview toggle.
    pub stage1_dispositions: HashMap<String, PriorArtDisposition>,
    pub stage1_show_bibtex: bool,
    pub stage1_rationale: String,

    /// Stage 2 selected concept ID & rationale.
    pub stage2_selected_concept_id: String,
    pub stage2_rationale: String,

    /// Stage 3 Criticality Matrix user overrides & ICD JSON preview toggle.
    pub stage3_tier_overrides: HashMap<String, TaskCriticalityTier>,
    pub stage3_override_reasons: HashMap<String, String>,
    pub stage3_show_icd: bool,
    pub stage3_rationale: String,

    /// Optional custom version tag when revising an upstream stage card triggers `branch_iteration`.
    pub upstream_branch_tag: String,
}

impl StageCardDraftState {
    /// Seeds card draft selections whenever a new Stage 0–3 artifact revision arrives.
    pub fn sync_from_snapshot(&mut self, cards: &StageCardsSnapshot) {
        if self.synced_stage0_hash != cards.stage0_hash {
            self.synced_stage0_hash = cards.stage0_hash.clone();
            self.stage0_locked_reqs.clear();
            self.stage0_locked_constraints.clear();
            if let Some(s0) = &cards.stage0_intake {
                for req in &s0.functional_requirements {
                    self.stage0_locked_reqs.insert(req.id.clone());
                }
                for con in &s0.non_functional_constraints {
                    if con.hard_limit {
                        self.stage0_locked_constraints.insert(con.id.clone());
                    }
                }
            }
        }

        if self.synced_stage1_hash != cards.stage1_hash {
            self.synced_stage1_hash = cards.stage1_hash.clone();
            self.stage1_dispositions.clear();
            if let Some(s1) = &cards.stage1_prior_art {
                for row in &s1.comparison_table {
                    self.stage1_dispositions
                        .insert(row.cite_key.clone(), row.recommendation);
                }
            }
        }

        if self.synced_stage2_hash != cards.stage2_hash {
            self.synced_stage2_hash = cards.stage2_hash.clone();
            if let Some(s2) = &cards.stage2_tradeoffs {
                self.stage2_selected_concept_id = s2.recommended_concept_id.clone();
            } else {
                self.stage2_selected_concept_id.clear();
            }
        }

        if self.synced_stage3_hash != cards.stage3_hash {
            self.synced_stage3_hash = cards.stage3_hash.clone();
            self.stage3_tier_overrides.clear();
            self.stage3_override_reasons.clear();
            if let Some(s3) = &cards.stage3_feasibility {
                for entry in &s3.criticality_matrix {
                    self.stage3_tier_overrides
                        .insert(entry.task_id.clone(), entry.assigned_tier);
                }
            }
        }
    }
}

/// Ephemeral UI-thread state owned by [`crate::HarnessApp`].
pub struct UiLocalState {
    /// Last observed navigation scope so switching project/iteration/thread resets stale UI state.
    pub tracked_project_id: Option<ProjectId>,
    pub tracked_iteration_id: Option<IterationId>,
    pub tracked_thread_id: Option<ThreadId>,

    /// Draft chat composer text per thread.
    pub chat_drafts: HashMap<ThreadId, String>,
    /// Stage 0–3 structured approval card drafts (including Criticality Matrix overrides).
    pub stage_cards: StageCardDraftState,
    /// Optional revision rationale input in the Stage Gate Bar.
    pub revision_rationale: String,
    /// Pending new branch tag input in the Stage Gate Bar.
    pub branch_version_tag: String,
    /// Expanded Quick Decision Ledger toggle in the Left Rail.
    pub decision_ledger_open: bool,

    /// Set of expanded inline Transparency Blocks in `ActiveThread`.
    pub expanded_transparency: HashSet<TransparencyBlockId>,
    /// Tracks which transparency payloads have already been requested from the backend.
    pub requested_transparency: HashSet<TransparencyBlockId>,

    /// Live in-flight streaming assistant/tool text keyed by `(ThreadId, MessageId)`.
    pub in_flight_streams: HashMap<(ThreadId, MessageId), String>,

    /// Local editable parametric source buffers keyed by `ArtifactId`.
    pub source_buffers: HashMap<ArtifactId, SourceEditorBuffer>,

    /// Local bounded mirror of verification/solver logs drained incrementally via `last_seen_seq`.
    pub logs: VecDeque<LogEntry>,
    pub last_seen_log_seq: u64,
    pub log_filter: LogFilterState,

    /// Highlighted entities synchronized between Viewport, Chat, and Parametric Source.
    pub highlighted_entities: Vec<EntityId>,

    /// Persistent `egui_commonmark` cache (never recreated per frame).
    pub markdown_cache: CommonMarkCache,

    /// Iteration comparison base/target selection and diff presentation state.
    pub comparison_base_iteration_id: Option<IterationId>,
    pub comparison_target_iteration_id: Option<IterationId>,
    pub comparison_diff_mode: ComparisonDiffMode,
    pub comparison_selected_source: usize,
    /// Requests the comparison tab be focused after the next dock render.
    pub focus_iteration_comparison: bool,
}

impl Default for UiLocalState {
    fn default() -> Self {
        Self {
            tracked_project_id: None,
            tracked_iteration_id: None,
            tracked_thread_id: None,
            chat_drafts: HashMap::new(),
            stage_cards: StageCardDraftState::default(),
            revision_rationale: String::new(),
            branch_version_tag: "v1.1".to_owned(),
            decision_ledger_open: true,
            expanded_transparency: HashSet::new(),
            requested_transparency: HashSet::new(),
            in_flight_streams: HashMap::new(),
            source_buffers: HashMap::new(),
            logs: VecDeque::with_capacity(512),
            last_seen_log_seq: 0,
            log_filter: LogFilterState::default(),
            highlighted_entities: Vec::new(),
            markdown_cache: CommonMarkCache::default(),
            comparison_base_iteration_id: None,
            comparison_target_iteration_id: None,
            comparison_diff_mode: ComparisonDiffMode::Unified,
            comparison_selected_source: 0,
            focus_iteration_comparison: false,
        }
    }
}

impl UiLocalState {
    /// Drains bounded batches from `streams` without blocking.
    ///
    /// Returns `true` if more buffered items remain and the caller should request another repaint.
    pub fn drain_streams(&mut self, streams: &StreamBuffers) -> bool {
        let mut drained_tokens = 0usize;
        while drained_tokens < MAX_TOKEN_DELTAS_PER_FRAME {
            let Some(delta) = streams.token_deltas.pop() else {
                break;
            };
            let entry = self
                .in_flight_streams
                .entry((delta.thread_id, delta.message_id))
                .or_default();
            entry.push_str(&delta.chunk);
            drained_tokens += 1;
        }

        let mut drained_logs = 0usize;
        let mut log_lock_contended = false;
        match streams
            .verification_logs
            .try_copy_since(self.last_seen_log_seq, MAX_LOGS_PER_FRAME)
        {
            Some(batch) => {
                drained_logs = batch.len();
                for entry in batch {
                    self.last_seen_log_seq = self.last_seen_log_seq.max(entry.seq);
                    if self.logs.len() >= MAX_UI_LOG_HISTORY {
                        self.logs.pop_front();
                    }
                    self.logs.push_back(entry);
                }
            }
            None => {
                // Retry next frame so a transient solver lock never strands buffered log lines.
                log_lock_contended = true;
            }
        }

        drained_tokens == MAX_TOKEN_DELTAS_PER_FRAME
            || drained_logs == MAX_LOGS_PER_FRAME
            || log_lock_contended
    }

    /// Clears local log history and attempts a non-blocking clear of the shared ring buffer,
    /// preserving monotonic `last_seen_log_seq` so subsequent pushes are never skipped or duplicated.
    pub fn clear_logs(&mut self, streams: &StreamBuffers) {
        self.logs.clear();
        streams.verification_logs.clear();
    }

    /// Clears iteration comparison selection without touching source buffers.
    pub fn reset_comparison_state(&mut self) {
        self.comparison_base_iteration_id = None;
        self.comparison_target_iteration_id = None;
        self.comparison_diff_mode = ComparisonDiffMode::Unified;
        self.comparison_selected_source = 0;
        self.focus_iteration_comparison = false;
    }

    /// Reconciles local UI state when a new [`AppSnapshot`] arrives.
    pub fn on_snapshot_updated(&mut self, snapshot: &AppSnapshot) {
        let project_changed = self.tracked_project_id != snapshot.active_project_id;
        let scope_changed =
            project_changed || self.tracked_iteration_id != snapshot.active_iteration_id;
        let thread_changed = self.tracked_thread_id != snapshot.active_thread_id;

        if project_changed {
            self.reset_comparison_state();
        }

        if scope_changed {
            self.tracked_project_id = snapshot.active_project_id;
            self.tracked_iteration_id = snapshot.active_iteration_id;
            self.highlighted_entities.clear();
            self.revision_rationale.clear();
            self.expanded_transparency.clear();
            self.requested_transparency.clear();

            // Retain only in-flight streams belonging to threads in the newly active iteration.
            let valid_threads: HashSet<ThreadId> = snapshot.threads.iter().map(|t| t.id).collect();
            self.in_flight_streams
                .retain(|(tid, _), _| valid_threads.contains(tid));

            // Prune clean source buffers from other iterations while preserving any unsaved dirty edits.
            let valid_artifacts: HashSet<ArtifactId> =
                snapshot.artifacts.iter().map(|a| a.id).collect();
            self.source_buffers
                .retain(|aid, buf| buf.dirty || valid_artifacts.contains(aid));
        }

        if thread_changed {
            self.tracked_thread_id = snapshot.active_thread_id;
            self.expanded_transparency.clear();
            self.requested_transparency.clear();
        }

        // Clear in-flight stream entries whose messages have now been persisted into the thread.
        if let Some(thread_snap) = &snapshot.active_thread {
            let persisted: HashSet<MessageId> =
                thread_snap.messages.iter().map(|m| m.message.id).collect();
            self.in_flight_streams
                .retain(|(_, msg_id), _| !persisted.contains(msg_id));
        }

        // Sync parametric source buffer only if clean or not yet loaded for this artifact.
        if let Some(src) = &snapshot.active_source {
            self.sync_source_buffer(src);
        }

        // Seed Stage 0–3 structured gate card drafts when new artifacts land.
        self.stage_cards.sync_from_snapshot(&snapshot.stage_cards);
    }

    fn sync_source_buffer(&mut self, src: &ParametricSourceSnapshot) {
        let base_hash = src.blake3_hash.as_str();
        match self.source_buffers.get_mut(&src.artifact_id) {
            Some(buf) => {
                if !buf.dirty && buf.base_hash != base_hash {
                    buf.text = src.content.to_string();
                    buf.base_hash = base_hash.to_owned();
                }
            }
            None => {
                self.source_buffers.insert(
                    src.artifact_id,
                    SourceEditorBuffer {
                        text: src.content.to_string(),
                        dirty: false,
                        base_hash: base_hash.to_owned(),
                    },
                );
            }
        }
    }
}
