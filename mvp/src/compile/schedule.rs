use std::{path::PathBuf, sync::atomic::AtomicBool};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use typeriary_poc_privacy_gateway::{
    compiler::Perspective,
    gateway::InferenceBackend,
    queue::{JobTarget, NewJobV2, QueueV2, ScheduledRun},
    vault::Vault,
};

use crate::{
    compile::{
        CompileRange,
        budget::{PROMPT_VERSION_PHASE2, TokenBudget},
        resolve_local_date_label, resolve_local_midnight_ms,
        summary::{LayeredSummaryOptions, SummaryProgress, compile_layered_in_range},
    },
    config::{BackendMode, DailyReviewTarget, GuiConfig, LastLocalTarget},
    inference::{coordination::CompileCoordinator, routing::ExecutionSource},
    store::{MemoryStore, StoredCompilation},
};

pub const DEFAULT_SCHEDULE_ID: &str = "daily_review_default";
pub const DEFAULT_TRIGGER_TOLERANCE_MS: u64 = 15 * 60 * 1000;
pub const DEFAULT_SCHEDULE_LEASE_MS: i64 = 180_000;

/// Reason a scheduled daily review tick did not execute (RFC-001 §7.3).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkipReason {
    Disabled,
    NotDue,
    AlreadyRanToday,
    MissedWindow,
    NoActiveCommits,
    CompileBusy,
    TargetUnavailable { detail: String },
    AuthMissing,
    TargetBusy,
    EngineConflict { detail: String },
    InvalidScheduleTime,
}

impl SkipReason {
    pub fn as_code(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NotDue => "not_due",
            Self::AlreadyRanToday => "already_ran_today",
            Self::MissedWindow => "missed_window",
            Self::NoActiveCommits => "no_active_commits",
            Self::CompileBusy => "compile_busy",
            Self::TargetUnavailable { .. } => "target_unavailable",
            Self::AuthMissing => "auth_missing",
            Self::TargetBusy => "target_busy",
            Self::EngineConflict { .. } => "engine_conflict",
            Self::InvalidScheduleTime => "invalid_schedule_time",
        }
    }

    pub fn display_reason(&self) -> String {
        match self {
            Self::TargetUnavailable { detail } => format!("target_unavailable: {detail}"),
            Self::EngineConflict { detail } => format!("engine_conflict: {detail}"),
            other => other.as_code().to_owned(),
        }
    }
}

/// Outcome of a single scheduler evaluation tick (RFC-001 §7.3).
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ScheduleTickOutcome {
    Disabled,
    NotDue,
    AlreadyRanToday,
    Skipped {
        reason: SkipReason,
        local_date: String,
    },
    Executed {
        job_id: String,
        compilation: StoredCompilation,
    },
}

/// Backend handle resolved for a scheduled daily review run without mutating `config.mode`,
/// changing translation target, auto-installing builtin runtimes, or unloading shared Strata.
pub struct ResolvedScheduleBackend {
    pub backend: Box<dyn InferenceBackend>,
    pub backend_kind: String,
    pub service_identity: Option<String>,
    pub model_id: Option<String>,
    pub routing_revision: u64,
    pub auth_scope: String,
    pub budget: TokenBudget,
}

/// Resolves a backend for the requested `DailyReviewTarget` policy.
pub trait ScheduleBackendResolver {
    fn resolve(
        &self,
        config: &GuiConfig,
        target: DailyReviewTarget,
    ) -> std::result::Result<ResolvedScheduleBackend, SkipReason>;
}

/// Parameters for one scheduler tick.
pub struct ScheduleTickParams<'a> {
    pub schedule_id: &'a str,
    pub now_ms: u64,
    pub tz_offset_ms: Option<i64>,
    pub tz_name: &'a str,
    pub trigger_tolerance_ms: u64,
    /// Passed explicitly to enforce RFC-001 §7.3 lock-invariance: locked state NEVER prevents
    /// execution, never unlocks the desktop, and never bypasses `PrivacyGateway`.
    pub privacy_locked: bool,
    pub cancel_flag: Option<&'a AtomicBool>,
}

impl Default for ScheduleTickParams<'_> {
    fn default() -> Self {
        Self {
            schedule_id: DEFAULT_SCHEDULE_ID,
            now_ms: 0,
            tz_offset_ms: None,
            tz_name: "local",
            trigger_tolerance_ms: DEFAULT_TRIGGER_TOLERANCE_MS,
            privacy_locked: false,
            cancel_flag: None,
        }
    }
}

/// Strictly parses `HH:MM` (24-hour clock).
pub fn parse_local_time_hhmm(value: &str) -> Result<(u32, u32)> {
    let trimmed = value.trim();
    let Some((hh, mm)) = trimmed.split_once(':') else {
        bail!("daily_review.local_time must use HH:MM format");
    };
    ensure!(
        hh.len() == 2
            && mm.len() == 2
            && hh.bytes().all(|b| b.is_ascii_digit())
            && mm.bytes().all(|b| b.is_ascii_digit()),
        "daily_review.local_time must use HH:MM format"
    );
    let hour: u32 = hh.parse()?;
    let minute: u32 = mm.parse()?;
    ensure!(
        hour <= 23 && minute <= 59,
        "daily_review.local_time out of range"
    );
    Ok((hour, minute))
}

/// Computes the scheduled trigger timestamp (Unix ms) on `now_ms`'s local calendar day.
pub fn scheduled_trigger_ms(now_ms: u64, hour: u32, minute: u32, tz_offset_ms: Option<i64>) -> u64 {
    let midnight = resolve_local_midnight_ms(now_ms, tz_offset_ms);
    midnight
        .saturating_add(u64::from(hour).saturating_mul(3_600_000))
        .saturating_add(u64::from(minute).saturating_mul(60_000))
}

/// Validates RFC-001 §7.3 target policy rules WITHOUT mutating `config.mode`,
/// changing translation target, auto-installing runtimes, or unloading shared Strata.
pub fn validate_target_policy(
    config: &GuiConfig,
    target: DailyReviewTarget,
) -> std::result::Result<BackendMode, SkipReason> {
    match target {
        DailyReviewTarget::FollowMain => Ok(config.mode),
        DailyReviewTarget::Builtin { preset } => match config.mode {
            BackendMode::BuiltinLocal => {
                if config.builtin.preset != preset {
                    return Err(SkipReason::EngineConflict {
                        detail: format!(
                            "scheduled builtin preset {} conflicts with active builtin preset {}",
                            preset.as_str(),
                            config.builtin.preset.as_str()
                        ),
                    });
                }
                Ok(BackendMode::BuiltinLocal)
            }
            BackendMode::ExternalLocal => Err(SkipReason::EngineConflict {
                detail:
                    "external local engine is active; scheduled builtin review will not replace it"
                        .into(),
            }),
            BackendMode::RemoteApi => match &config.last_local_target {
                Some(LastLocalTarget::Builtin { preset: active }) if *active == preset => {
                    Ok(BackendMode::BuiltinLocal)
                }
                Some(LastLocalTarget::Builtin { preset: active }) => {
                    Err(SkipReason::EngineConflict {
                        detail: format!(
                            "scheduled builtin preset {} conflicts with last local preset {}",
                            preset.as_str(),
                            active.as_str()
                        ),
                    })
                }
                Some(LastLocalTarget::External { .. }) => Err(SkipReason::EngineConflict {
                    detail:
                        "external local engine is selected as last local target; refusing to switch"
                            .into(),
                }),
                None => Err(SkipReason::TargetUnavailable {
                    detail: format!(
                        "builtin preset {} is not installed/selected",
                        preset.as_str()
                    ),
                }),
            },
        },
        DailyReviewTarget::ExternalLocal => {
            match config.mode {
                BackendMode::BuiltinLocal => {
                    return Err(SkipReason::EngineConflict {
                        detail: "builtin local engine is active; scheduled external review will not replace it".into(),
                    });
                }
                BackendMode::RemoteApi => {
                    if !matches!(
                        config.last_local_target,
                        Some(LastLocalTarget::External { .. })
                    ) {
                        return Err(SkipReason::EngineConflict {
                            detail: "last local target is not external local; refusing to change local selection".into(),
                        });
                    }
                }
                BackendMode::ExternalLocal => {}
            }
            if config.external_local.base_url.trim().is_empty()
                || config.external_local.model.trim().is_empty()
            {
                return Err(SkipReason::TargetUnavailable {
                    detail: "external local endpoint or model not configured".into(),
                });
            }
            if config.external_local.local_confirmed_identity.is_none() {
                return Err(SkipReason::TargetUnavailable {
                    detail: "external local service identity not confirmed".into(),
                });
            }
            Ok(BackendMode::ExternalLocal)
        }
        DailyReviewTarget::RemoteApi => {
            if config.remote_api.endpoint.trim().is_empty()
                || config.remote_api.model.trim().is_empty()
            {
                return Err(SkipReason::TargetUnavailable {
                    detail: "remote API endpoint or model not configured".into(),
                });
            }
            match (
                config.remote_api.api_key.as_deref(),
                config.remote_api.api_key_origin.as_deref(),
            ) {
                (Some(k), Some(o)) if !k.trim().is_empty() && !o.trim().is_empty() => {
                    Ok(BackendMode::RemoteApi)
                }
                _ => Err(SkipReason::AuthMissing),
            }
        }
    }
}

/// Phase 2 §7.3 daily automatic review scheduler.
///
/// Enforces:
/// - Default off (`Disabled` without lease or DB write).
/// - Atomic per-`(schedule_id, local_date)` deduplication via `QueueV2::try_register_scheduled_run`
///   so duplicate ticks, process restarts, and clock rollbacks never run twice on the same day.
/// - Fixed `[local_midnight_ms(trigger_ms), trigger_ms]` window (later commits wait for next run).
/// - Skips without acquiring `CompileCoordinator` lease (never pauses translation on skip!).
/// - Runs identically while desktop `privacy_lock` is locked without unlocking or bypassing `PrivacyGateway`.
#[derive(Clone, Debug)]
pub struct DailyReviewScheduler {
    data_dir: PathBuf,
    coordinator: CompileCoordinator,
}

impl DailyReviewScheduler {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let dir = data_dir.into();
        let coordinator = CompileCoordinator::new(dir.clone());
        Self {
            data_dir: dir,
            coordinator,
        }
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    pub fn coordinator(&self) -> &CompileCoordinator {
        &self.coordinator
    }

    pub fn last_scheduled_run(
        &self,
        queue_v2: &QueueV2,
        schedule_id: &str,
        local_date: &str,
    ) -> Result<Option<ScheduledRun>> {
        queue_v2.scheduled_run(schedule_id, local_date)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &self,
        config: &GuiConfig,
        store: &MemoryStore,
        vault: &mut Vault,
        queue_v2: &QueueV2,
        resolver: &dyn ScheduleBackendResolver,
        params: ScheduleTickParams<'_>,
        on_progress: impl FnMut(SummaryProgress),
    ) -> Result<ScheduleTickOutcome> {
        if !config.daily_review.enabled {
            return Ok(ScheduleTickOutcome::Disabled);
        }

        let local_date = resolve_local_date_label(params.now_ms, params.tz_offset_ms);
        let Ok((hour, minute)) = parse_local_time_hhmm(&config.daily_review.local_time) else {
            return Ok(ScheduleTickOutcome::Skipped {
                reason: SkipReason::InvalidScheduleTime,
                local_date,
            });
        };

        // Dedup check BEFORE due check so clock rollbacks on the same local date never re-trigger.
        if queue_v2
            .scheduled_run(params.schedule_id, &local_date)?
            .is_some()
        {
            return Ok(ScheduleTickOutcome::AlreadyRanToday);
        }

        let midnight_ms = resolve_local_midnight_ms(params.now_ms, params.tz_offset_ms);
        let trigger_ms = scheduled_trigger_ms(params.now_ms, hour, minute, params.tz_offset_ms);

        if params.now_ms < trigger_ms {
            return Ok(ScheduleTickOutcome::NotDue);
        }

        // No boot catch-up: missed windows outside tolerance are recorded as skipped.
        if params.now_ms.saturating_sub(trigger_ms) > params.trigger_tolerance_ms {
            let reason = SkipReason::MissedWindow;
            let _ = queue_v2.try_register_scheduled_run(
                params.schedule_id,
                &local_date,
                None,
                "skipped",
                Some(reason.as_code()),
                Some(midnight_ms as i64),
                Some(trigger_ms as i64),
                params.now_ms as i64,
            );
            return Ok(ScheduleTickOutcome::Skipped { reason, local_date });
        }

        // Fix window strictly to [local_midnight_ms(trigger_ms), trigger_ms].
        // Commits arriving after trigger_ms are left for the next run.
        let active_commits =
            store.active_commits_in_range(Some(midnight_ms), Some(trigger_ms), None)?;
        if active_commits.is_empty() {
            let reason = SkipReason::NoActiveCommits;
            let _ = queue_v2.try_register_scheduled_run(
                params.schedule_id,
                &local_date,
                None,
                "skipped",
                Some(reason.as_code()),
                Some(midnight_ms as i64),
                Some(trigger_ms as i64),
                params.now_ms as i64,
            );
            return Ok(ScheduleTickOutcome::Skipped { reason, local_date });
        }

        // Existing active compile lease -> skip WITHOUT interrupting it or pausing translation.
        if self.coordinator.current_lease().is_some() {
            let reason = SkipReason::CompileBusy;
            let _ = queue_v2.try_register_scheduled_run(
                params.schedule_id,
                &local_date,
                None,
                "skipped",
                Some(reason.as_code()),
                Some(midnight_ms as i64),
                Some(trigger_ms as i64),
                params.now_ms as i64,
            );
            return Ok(ScheduleTickOutcome::Skipped { reason, local_date });
        }

        // Validate target policy without mutating config or touching translation target.
        if let Err(reason) = validate_target_policy(config, config.daily_review.target) {
            let _ = queue_v2.try_register_scheduled_run(
                params.schedule_id,
                &local_date,
                None,
                "skipped",
                Some(&reason.display_reason()),
                Some(midnight_ms as i64),
                Some(trigger_ms as i64),
                params.now_ms as i64,
            );
            return Ok(ScheduleTickOutcome::Skipped { reason, local_date });
        }

        // Resolve backend (checks availability, auth, busy state).
        let resolved = match resolver.resolve(config, config.daily_review.target) {
            Ok(b) => b,
            Err(reason) => {
                let _ = queue_v2.try_register_scheduled_run(
                    params.schedule_id,
                    &local_date,
                    None,
                    "skipped",
                    Some(&reason.display_reason()),
                    Some(midnight_ms as i64),
                    Some(trigger_ms as i64),
                    params.now_ms as i64,
                );
                return Ok(ScheduleTickOutcome::Skipped { reason, local_date });
            }
        };

        let job_id = format!("daily-{}-{}", params.schedule_id, local_date);

        // Atomic cross-process dedup gate via UNIQUE(schedule_id, local_date).
        let registered = queue_v2.try_register_scheduled_run(
            params.schedule_id,
            &local_date,
            Some(&job_id),
            "running",
            None,
            Some(midnight_ms as i64),
            Some(trigger_ms as i64),
            params.now_ms as i64,
        )?;
        if !registered {
            return Ok(ScheduleTickOutcome::AlreadyRanToday);
        }

        // Acquire exclusive CompileCoordinator lease ONLY when an actual run starts.
        // Note: `params.privacy_locked` is intentionally NOT checked — locked execution is invariant.
        let lease_guard = match self
            .coordinator
            .acquire(&job_id, ExecutionSource::ScheduledDaily)
        {
            Ok(guard) => guard,
            Err(_) => {
                let reason = SkipReason::CompileBusy;
                let _ = queue_v2.update_scheduled_run_status(
                    params.schedule_id,
                    &local_date,
                    Some(&job_id),
                    "skipped",
                    Some(reason.as_code()),
                );
                return Ok(ScheduleTickOutcome::Skipped { reason, local_date });
            }
        };

        let result = self.execute_job(
            config,
            store,
            vault,
            queue_v2,
            resolved,
            &job_id,
            ExecutionSource::ScheduledDaily,
            midnight_ms,
            trigger_ms,
            params.now_ms,
            params.tz_offset_ms,
            params.tz_name,
            params.cancel_flag,
            on_progress,
        );

        drop(lease_guard);

        match result {
            Ok(compilation) => {
                let status = if compilation.is_complete {
                    "done"
                } else {
                    "partial"
                };
                let _ = queue_v2.update_scheduled_run_status(
                    params.schedule_id,
                    &local_date,
                    Some(&job_id),
                    status,
                    None,
                );
                Ok(ScheduleTickOutcome::Executed {
                    job_id,
                    compilation,
                })
            }
            Err(err) => {
                let _ = queue_v2.update_scheduled_run_status(
                    params.schedule_id,
                    &local_date,
                    Some(&job_id),
                    "failed",
                    Some(&err.to_string()),
                );
                Err(err)
            }
        }
    }

    /// Explicit user-initiated catch-up for a skipped/missed daily review (runs as `ManualGui`,
    /// never impersonates `ScheduledDaily`, never bypasses `PrivacyGateway` or `CompileCoordinator`).
    #[allow(clippy::too_many_arguments)]
    pub fn manual_catch_up(
        &self,
        config: &GuiConfig,
        store: &MemoryStore,
        vault: &mut Vault,
        queue_v2: &QueueV2,
        resolver: &dyn ScheduleBackendResolver,
        now_ms: u64,
        tz_offset_ms: Option<i64>,
        tz_name: &str,
        cancel_flag: Option<&AtomicBool>,
        on_progress: impl FnMut(SummaryProgress),
    ) -> Result<ScheduleTickOutcome> {
        let local_date = resolve_local_date_label(now_ms, tz_offset_ms);
        let midnight_ms = resolve_local_midnight_ms(now_ms, tz_offset_ms);
        let active_commits =
            store.active_commits_in_range(Some(midnight_ms), Some(now_ms), None)?;
        if active_commits.is_empty() {
            return Ok(ScheduleTickOutcome::Skipped {
                reason: SkipReason::NoActiveCommits,
                local_date,
            });
        }
        if let Err(reason) = validate_target_policy(config, config.daily_review.target) {
            return Ok(ScheduleTickOutcome::Skipped { reason, local_date });
        }
        let resolved = match resolver.resolve(config, config.daily_review.target) {
            Ok(b) => b,
            Err(reason) => {
                return Ok(ScheduleTickOutcome::Skipped { reason, local_date });
            }
        };
        let job_id = format!("catchup-{local_date}-{now_ms}");
        let lease_guard = match self
            .coordinator
            .acquire(&job_id, ExecutionSource::ManualGui)
        {
            Ok(guard) => guard,
            Err(_) => {
                return Ok(ScheduleTickOutcome::Skipped {
                    reason: SkipReason::CompileBusy,
                    local_date,
                });
            }
        };
        let result = self.execute_job(
            config,
            store,
            vault,
            queue_v2,
            resolved,
            &job_id,
            ExecutionSource::ManualGui,
            midnight_ms,
            now_ms,
            now_ms,
            tz_offset_ms,
            tz_name,
            cancel_flag,
            on_progress,
        );
        drop(lease_guard);
        match result {
            Ok(compilation) => Ok(ScheduleTickOutcome::Executed {
                job_id,
                compilation,
            }),
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_job(
        &self,
        config: &GuiConfig,
        store: &MemoryStore,
        vault: &mut Vault,
        queue_v2: &QueueV2,
        resolved: ResolvedScheduleBackend,
        job_id: &str,
        execution_source: ExecutionSource,
        range_start_ms: u64,
        range_end_ms: u64,
        now_ms: u64,
        tz_offset_ms: Option<i64>,
        tz_name: &str,
        cancel_flag: Option<&AtomicBool>,
        on_progress: impl FnMut(SummaryProgress),
    ) -> Result<StoredCompilation> {
        let revisions = store.revisions()?;
        let privacy_revision = vault.privacy_revision()?;
        let target = JobTarget {
            target_kind: resolved.backend_kind.clone(),
            service_identity: resolved
                .service_identity
                .clone()
                .unwrap_or_else(|| resolved.backend_kind.clone()),
            model_id: resolved
                .model_id
                .clone()
                .unwrap_or_else(|| "unknown".into()),
            routing_revision: resolved.routing_revision,
            auth_scope: resolved.auth_scope.clone(),
        };
        let deadline_ms = (now_ms as i64).saturating_add(DEFAULT_SCHEDULE_LEASE_MS);
        let source_str = match execution_source {
            ExecutionSource::ScheduledDaily => "scheduled_daily",
            ExecutionSource::ManualGui => "manual_gui",
            ExecutionSource::Cli => "cli",
            ExecutionSource::Mcp => "mcp",
        };
        let new_job = NewJobV2 {
            job_id: job_id.to_owned(),
            purpose: "daily_review".into(),
            execution_source: source_str.into(),
            target: target.clone(),
            range_start_ms: range_start_ms as i64,
            range_end_ms: range_end_ms as i64,
            tz_name: tz_name.to_owned(),
            project_filter: None,
            perspective: "daily".into(),
            prompt_version: PROMPT_VERSION_PHASE2.into(),
            privacy_revision,
            source_revision: revisions.source_revision,
            source_refs_json: "[]".into(),
            deadline_ms,
            created_at_ms: now_ms as i64,
        };
        queue_v2.enqueue(&new_job)?;
        let claimed = queue_v2
            .claim(&target, now_ms as i64, DEFAULT_SCHEDULE_LEASE_MS)?
            .ok_or_else(|| anyhow::anyhow!("failed to claim scheduled queue-v2 job {job_id}"))?;

        let custom_prompt = config.prompts.for_perspective(Perspective::Daily);
        let compile_result = compile_layered_in_range(
            store,
            vault,
            resolved.backend.as_ref(),
            LayeredSummaryOptions {
                perspective: Perspective::Daily,
                range: CompileRange {
                    since_ms: Some(range_start_ms),
                    until_ms: Some(range_end_ms),
                },
                register_peers: config.register_peers,
                custom_prompt,
                budget: resolved.budget,
                tokenizer: None,
                backend_kind: &resolved.backend_kind,
                service_identity: resolved.service_identity.as_deref(),
                model_id: resolved.model_id.as_deref(),
                prompt_version: PROMPT_VERSION_PHASE2,
                tz_name,
                tz_offset_ms,
                project_filter: None,
                privacy_revision: Some(privacy_revision),
                expected_destructive_revision: Some(revisions.destructive_revision),
                cancel_flag,
                allow_reuse: true,
                lease_ms: Some(DEFAULT_SCHEDULE_LEASE_MS),
            },
            |_| Ok(()),
            on_progress,
        );

        match compile_result {
            Ok(layered) => {
                let _ = queue_v2.complete(
                    job_id,
                    &target,
                    claimed.lease_generation,
                    crate::unix_time_ms().max(now_ms) as i64,
                    &serde_json::json!({ "compilation_id": layered.compilation.id }).to_string(),
                );
                Ok(layered.compilation)
            }
            Err(err) => {
                let _ = queue_v2.mark_failed(
                    job_id,
                    &target,
                    claimed.lease_generation,
                    &err.to_string(),
                );
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::{
        config::{
            BuiltinPreset, ConfigUpdate, DailyReviewUpdate, ExternalLocalUpdate, RemoteApiUpdate,
        },
        store::NewCommit,
    };
    use typeriary_poc_privacy_gateway::{
        compiler::{Compilation, PreparedCompilation},
        gateway::{BackendResult, MockBackend},
        vault::EntityKind,
    };

    struct StubResolver {
        calls: Arc<AtomicUsize>,
        result: std::result::Result<&'static str, SkipReason>,
        seen_privacy_check: Option<Arc<AtomicBool>>,
    }

    impl ScheduleBackendResolver for StubResolver {
        fn resolve(
            &self,
            config: &GuiConfig,
            target: DailyReviewTarget,
        ) -> std::result::Result<ResolvedScheduleBackend, SkipReason> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let backend_kind = self.result.clone()?;
            let (model_id, service_identity) = match target {
                DailyReviewTarget::Builtin { preset } => {
                    (preset.as_str().to_owned(), "builtin:gen1".to_owned())
                }
                DailyReviewTarget::ExternalLocal => (
                    config.external_local.model.clone(),
                    config
                        .external_local
                        .local_confirmed_identity
                        .clone()
                        .unwrap_or_else(|| "ext:local".into()),
                ),
                DailyReviewTarget::RemoteApi => (
                    config.remote_api.model.clone(),
                    "https://93.184.216.34:443".into(),
                ),
                DailyReviewTarget::FollowMain => (
                    config.builtin.preset.as_str().to_owned(),
                    "follow:main".into(),
                ),
            };
            let _ = &self.seen_privacy_check;
            Ok(ResolvedScheduleBackend {
                backend: Box::new(MockBackend::default()),
                backend_kind: backend_kind.to_owned(),
                service_identity: Some(service_identity),
                model_id: Some(model_id),
                routing_revision: config.routing_revision,
                auth_scope: "test".into(),
                budget: TokenBudget::conservative_default(),
            })
        }
    }

    fn commit(ts: u64, text: &str) -> NewCommit {
        NewCommit {
            timestamp_ms: ts,
            dwell_ms: None,
            app: "Weixin.exe".into(),
            window_title: "工作群".into(),
            peer_name: Some("张三".into()),
            session_id: 1,
            origin: "Typing".into(),
            reason: "SendClear".into(),
            text: text.into(),
        }
    }

    #[test]
    fn dedups_duplicate_ticks_restarts_and_clock_rollbacks_and_fixes_window() -> Result<()> {
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let day_start = 1_766_534_400_000u64; // 00:00 UTC
        let trigger_ms = day_start + 21 * 3_600_000; // 21:00 UTC
        store.insert_commit(&commit(day_start + 3_600_000, "BEFORE_CUTOFF 今日完成"))?;
        store.insert_commit(&commit(trigger_ms + 60_000, "AFTER_CUTOFF 留给下次"))?;
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let queue_path = dir.path().join("queue-v2.sqlite3");
        let queue_v2 = QueueV2::open(&queue_path)?;
        let cfg = GuiConfig::default().updated(ConfigUpdate {
            daily_review: Some(DailyReviewUpdate {
                enabled: Some(true),
                local_time: Some("21:00".into()),
                target: Some(DailyReviewTarget::FollowMain),
            }),
            ..Default::default()
        })?;
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = StubResolver {
            calls: Arc::clone(&calls),
            result: Ok("builtin_local"),
            seen_privacy_check: None,
        };
        let scheduler = DailyReviewScheduler::new(dir.path());

        // 1. Before trigger -> NotDue, translation NOT paused.
        let before = scheduler.tick(
            &cfg,
            &store,
            &mut vault,
            &queue_v2,
            &resolver,
            ScheduleTickParams {
                now_ms: trigger_ms - 1_000,
                tz_offset_ms: Some(0),
                tz_name: "UTC",
                ..Default::default()
            },
            |_| {},
        )?;
        assert!(matches!(before, ScheduleTickOutcome::NotDue));
        assert!(!scheduler.coordinator().is_translation_paused_by_compile());

        // 2. At trigger -> Executed with fixed [day_start, trigger_ms] window (excludes AFTER_CUTOFF).
        let exec = scheduler.tick(
            &cfg,
            &store,
            &mut vault,
            &queue_v2,
            &resolver,
            ScheduleTickParams {
                now_ms: trigger_ms + 5_000,
                tz_offset_ms: Some(0),
                tz_name: "UTC",
                ..Default::default()
            },
            |_| {},
        )?;
        let ScheduleTickOutcome::Executed { compilation, .. } = exec else {
            panic!("expected Executed, got {exec:?}");
        };
        assert_eq!(compilation.range_start_ms, Some(day_start));
        assert_eq!(compilation.range_end_ms, Some(trigger_ms));
        assert!(compilation.report_markdown.contains("BEFORE_CUTOFF"));
        assert!(!compilation.report_markdown.contains("AFTER_CUTOFF"));
        assert!(!scheduler.coordinator().is_translation_paused_by_compile());

        // 3. Duplicate tick -> AlreadyRanToday.
        let dup = scheduler.tick(
            &cfg,
            &store,
            &mut vault,
            &queue_v2,
            &resolver,
            ScheduleTickParams {
                now_ms: trigger_ms + 60_000,
                tz_offset_ms: Some(0),
                tz_name: "UTC",
                ..Default::default()
            },
            |_| {},
        )?;
        assert!(matches!(dup, ScheduleTickOutcome::AlreadyRanToday));

        // 4. Reopen QueueV2 & scheduler (simulated process restart) + clock rollback to 20:59 -> AlreadyRanToday!
        drop(queue_v2);
        let reopened_q = QueueV2::open(&queue_path)?;
        let restarted = DailyReviewScheduler::new(dir.path());
        let rollback = restarted.tick(
            &cfg,
            &store,
            &mut vault,
            &reopened_q,
            &resolver,
            ScheduleTickParams {
                now_ms: trigger_ms - 60_000,
                tz_offset_ms: Some(0),
                tz_name: "UTC",
                ..Default::default()
            },
            |_| {},
        )?;
        assert!(matches!(rollback, ScheduleTickOutcome::AlreadyRanToday));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn validates_all_four_target_policies_without_mutating_config_or_translation() -> Result<()> {
        let base_builtin = GuiConfig::default();
        assert_eq!(
            validate_target_policy(&base_builtin, DailyReviewTarget::FollowMain),
            Ok(BackendMode::BuiltinLocal)
        );
        assert_eq!(
            validate_target_policy(
                &base_builtin,
                DailyReviewTarget::Builtin {
                    preset: BuiltinPreset::Qwen35_9B
                }
            ),
            Ok(BackendMode::BuiltinLocal)
        );
        assert!(matches!(
            validate_target_policy(
                &base_builtin,
                DailyReviewTarget::Builtin {
                    preset: BuiltinPreset::Qwen35_4B
                }
            ),
            Err(SkipReason::EngineConflict { .. })
        ));
        assert!(matches!(
            validate_target_policy(&base_builtin, DailyReviewTarget::ExternalLocal),
            Err(SkipReason::EngineConflict { .. })
        ));

        let ext_cfg = GuiConfig::default().updated(ConfigUpdate {
            mode: Some(BackendMode::ExternalLocal),
            external_local: Some(ExternalLocalUpdate {
                base_url: Some("http://127.0.0.1:8080/v1".into()),
                model: Some("strata-9b".into()),
                local_confirmed_identity: Some("strata:pid:1".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert_eq!(
            validate_target_policy(&ext_cfg, DailyReviewTarget::ExternalLocal),
            Ok(BackendMode::ExternalLocal)
        );
        assert!(matches!(
            validate_target_policy(
                &ext_cfg,
                DailyReviewTarget::Builtin {
                    preset: BuiltinPreset::Qwen35_9B
                }
            ),
            Err(SkipReason::EngineConflict { .. })
        ));

        // RemoteApi target without key -> AuthMissing; with key -> allowed without mutating mode.
        let remote_no_key = GuiConfig::default().updated(ConfigUpdate {
            remote_api: Some(RemoteApiUpdate {
                endpoint: Some("https://93.184.216.34/v1".into()),
                model: Some("remote-m".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert_eq!(
            validate_target_policy(&remote_no_key, DailyReviewTarget::RemoteApi),
            Err(SkipReason::AuthMissing)
        );

        let remote_with_key = remote_no_key.updated(ConfigUpdate {
            remote_api: Some(RemoteApiUpdate {
                api_key: Some("sk-remote-ok".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert_eq!(
            validate_target_policy(&remote_with_key, DailyReviewTarget::RemoteApi),
            Ok(BackendMode::RemoteApi)
        );
        // Main engine mode remains BuiltinLocal!
        assert_eq!(remote_with_key.mode, BackendMode::BuiltinLocal);
        Ok(())
    }

    #[test]
    fn skips_without_pausing_translation_and_runs_identically_while_privacy_locked() -> Result<()> {
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let day_start = 1_766_534_400_000u64;
        let trigger_ms = day_start + 21 * 3_600_000;
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        vault.register(EntityKind::Person, "张三", &[])?;
        let queue_v2 = QueueV2::in_memory()?;
        let scheduler = DailyReviewScheduler::new(dir.path());
        let cfg = GuiConfig::default().updated(ConfigUpdate {
            daily_review: Some(DailyReviewUpdate {
                enabled: Some(true),
                local_time: Some("21:00".into()),
                target: Some(DailyReviewTarget::FollowMain),
            }),
            ..Default::default()
        })?;
        let resolver = StubResolver {
            calls: Arc::new(AtomicUsize::new(0)),
            result: Ok("builtin_local"),
            seen_privacy_check: None,
        };

        // Empty window -> skipped, no lease acquired, translation NOT paused.
        let empty = scheduler.tick(
            &cfg,
            &store,
            &mut vault,
            &queue_v2,
            &resolver,
            ScheduleTickParams {
                now_ms: trigger_ms + 1_000,
                tz_offset_ms: Some(0),
                tz_name: "UTC",
                privacy_locked: true,
                ..Default::default()
            },
            |_| {},
        )?;
        assert!(matches!(
            empty,
            ScheduleTickOutcome::Skipped {
                reason: SkipReason::NoActiveCommits,
                ..
            }
        ));
        assert!(!scheduler.coordinator().is_translation_paused_by_compile());

        // Missed window outside tolerance -> skipped (no boot catch-up!), no lease acquired.
        let q2 = QueueV2::in_memory()?;
        store.insert_commit(&commit(day_start + 1_000, "联系张三核对 sk-secretValue123"))?;
        let missed = scheduler.tick(
            &cfg,
            &store,
            &mut vault,
            &q2,
            &resolver,
            ScheduleTickParams {
                now_ms: trigger_ms + DEFAULT_TRIGGER_TOLERANCE_MS + 60_000,
                tz_offset_ms: Some(0),
                tz_name: "UTC",
                privacy_locked: true,
                ..Default::default()
            },
            |_| {},
        )?;
        assert!(matches!(
            missed,
            ScheduleTickOutcome::Skipped {
                reason: SkipReason::MissedWindow,
                ..
            }
        ));
        assert!(!scheduler.coordinator().is_translation_paused_by_compile());

        // Privacy-locked execution runs identically AND still routes through PrivacyGateway!
        struct SpyBackend(Arc<std::sync::Mutex<String>>);
        impl InferenceBackend for SpyBackend {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
                *self.0.lock().unwrap() = request.sessions().join("\n");
                MockBackend::default().compile(request)
            }
        }
        struct SpyResolver(Arc<std::sync::Mutex<String>>);
        impl ScheduleBackendResolver for SpyResolver {
            fn resolve(
                &self,
                config: &GuiConfig,
                _target: DailyReviewTarget,
            ) -> std::result::Result<ResolvedScheduleBackend, SkipReason> {
                Ok(ResolvedScheduleBackend {
                    backend: Box::new(SpyBackend(Arc::clone(&self.0))),
                    backend_kind: "builtin_local".into(),
                    service_identity: Some("builtin:gen1".into()),
                    model_id: Some("qwen3.5-9b".into()),
                    routing_revision: config.routing_revision,
                    auth_scope: "test".into(),
                    budget: TokenBudget::conservative_default(),
                })
            }
        }
        let q3 = QueueV2::in_memory()?;
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let locked_run = scheduler.tick(
            &cfg,
            &store,
            &mut vault,
            &q3,
            &SpyResolver(Arc::clone(&seen)),
            ScheduleTickParams {
                now_ms: trigger_ms + 1_000,
                tz_offset_ms: Some(0),
                tz_name: "UTC",
                privacy_locked: true,
                ..Default::default()
            },
            |_| {},
        )?;
        assert!(matches!(locked_run, ScheduleTickOutcome::Executed { .. }));
        let sent = seen.lock().unwrap().clone();
        assert!(sent.contains("[P1]"));
        assert!(sent.contains("[SECRET]"));
        assert!(!sent.contains("张三"));
        assert!(!sent.contains("sk-secretValue123"));
        // Lease is cleanly released after completion.
        assert!(!scheduler.coordinator().is_translation_paused_by_compile());

        // Manual catch-up works even after missed window!
        let catchup = scheduler.manual_catch_up(
            &cfg,
            &store,
            &mut vault,
            &q2,
            &SpyResolver(Arc::new(std::sync::Mutex::new(String::new()))),
            trigger_ms + DEFAULT_TRIGGER_TOLERANCE_MS + 60_000,
            Some(0),
            "UTC",
            None,
            |_| {},
        )?;
        assert!(matches!(catchup, ScheduleTickOutcome::Executed { .. }));
        Ok(())
    }
}
