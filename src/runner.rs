//! The single asset-processing worker shared by all modes.
//!
//! Batch, monitor and API modes submit jobs over an mpsc channel and receive
//! progress updates on a per-job reply channel. The worker owns the Immich and AI
//! clients, so the processing pipeline and its concurrency limit exist exactly once.

use crate::{
    args::Args,
    error::{AnalysisError, SubmitError},
    health::mark_activity,
    host_manager::{HostManager, ImageAnalysisResult},
    immich_api::{ApiProvider, AssetRef},
    progress::Indicator,
    prompt_enricher::enrich_prompt_if_needed,
    utils::{
        OverwriteDecision, blocked_marker_text, build_final_description, check_overwrite_policy,
    },
};
use futures::{Stream, StreamExt as _, stream::FuturesUnordered};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

enum JobUpdate {
    Started,
    Finished(Result<ImageAnalysisResult, AnalysisError>),
}

struct Job {
    asset_id: Uuid,
    reply: mpsc::Sender<JobUpdate>,
}

fn job(asset_id: Uuid) -> (Job, mpsc::Receiver<JobUpdate>) {
    let (reply, updates) = mpsc::channel(2);
    (Job { asset_id, reply }, updates)
}

#[derive(Clone)]
enum JobSender {
    Bounded(mpsc::Sender<Job>),
    Unbounded(mpsc::UnboundedSender<Job>),
}

impl JobSender {
    async fn send(&self, job: Job) -> Result<(), SubmitError> {
        match self {
            Self::Bounded(tx) => tx.send(job).await.map_err(|_| SubmitError::WorkerStopped),
            Self::Unbounded(tx) => tx.send(job).map_err(|_| SubmitError::WorkerStopped),
        }
    }

    /// Reserves room for the whole batch before sending, so a rejected batch
    /// leaves the queue untouched.
    fn try_send_batch(&self, jobs: Vec<Job>) -> Result<(), SubmitError> {
        match self {
            Self::Bounded(tx) => {
                let permits = tx.try_reserve_many(jobs.len()).map_err(|err| match err {
                    mpsc::error::TrySendError::Full(()) => SubmitError::QueueFull,
                    mpsc::error::TrySendError::Closed(()) => SubmitError::WorkerStopped,
                })?;
                permits.zip(jobs).for_each(|(permit, job)| permit.send(job));
                Ok(())
            }
            Self::Unbounded(tx) => {
                for job in jobs {
                    tx.send(job).map_err(|_| SubmitError::WorkerStopped)?;
                }
                Ok(())
            }
        }
    }
}

enum JobReceiver {
    Bounded(mpsc::Receiver<Job>),
    Unbounded(mpsc::UnboundedReceiver<Job>),
}

impl Stream for JobReceiver {
    type Item = Job;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match &mut *self {
            Self::Bounded(rx) => rx.poll_recv(cx),
            Self::Unbounded(rx) => rx.poll_recv(cx),
        }
    }
}

/// The result of analyzing a single asset.
pub type PipelineResult = Result<ImageAnalysisResult, AnalysisError>;

/// An asset id paired with its submission or pipeline result.
pub type BatchEntry = (Uuid, Result<PipelineResult, SubmitError>);

/// Cloneable handle every mode uses to submit work to the shared worker.
#[derive(Clone)]
pub struct Runner {
    tx: JobSender,
}

impl Runner {
    /// Spawns the worker task and returns a handle to it.
    ///
    /// A queue capacity of `0` makes the job queue unbounded.
    #[must_use]
    pub fn spawn(args: Args, provider: Arc<ApiProvider>, host_manager: Arc<HostManager>) -> Self {
        let (tx, rx) = if args.queue_capacity == 0 {
            let (tx, rx) = mpsc::unbounded_channel();
            (JobSender::Unbounded(tx), JobReceiver::Unbounded(rx))
        } else {
            let (tx, rx) = mpsc::channel(args.queue_capacity);
            (JobSender::Bounded(tx), JobReceiver::Bounded(rx))
        };
        tokio::spawn(
            Worker {
                args,
                provider,
                host_manager,
            }
            .run(rx),
        );
        Self { tx }
    }

    /// Submits one asset and waits until the worker finishes it.
    ///
    /// # Errors
    /// Returns [`SubmitError::WorkerStopped`] when the job cannot be submitted or the
    /// worker stops before finishing it.
    ///
    /// The inner [`PipelineResult`] is the asset pipeline result.
    pub async fn analyze(&self, asset_id: Uuid) -> Result<PipelineResult, SubmitError> {
        let mut updates = self.submit(asset_id).await?;
        while let Some(update) = updates.recv().await {
            if let JobUpdate::Finished(result) = update {
                return Ok(result);
            }
        }
        Err(SubmitError::WorkerStopped)
    }

    /// Submits a batch, waiting for queue capacity, and collects the results.
    ///
    /// Replies are consumed while later assets are still waiting for queue
    /// capacity, so progress stays live during large batches.
    ///
    /// # Errors
    /// Returns [`SubmitError::WorkerStopped`] when the worker is no longer running.
    pub async fn analyze_batch(
        &self,
        assets: Vec<AssetRef>,
        progress: Indicator,
    ) -> Result<Vec<BatchEntry>, SubmitError> {
        let shared_progress = Mutex::new(progress);
        let mut entries: Vec<(usize, BatchEntry)> = Vec::with_capacity(assets.len());
        let mut pending = FuturesUnordered::new();

        for (index, asset) in assets.into_iter().enumerate() {
            let submit = self.submit(asset.id);
            tokio::pin!(submit);
            let reply = loop {
                tokio::select! {
                    biased;
                    submitted = &mut submit => break submitted?,
                    Some((done, entry)) = pending.next(), if !pending.is_empty() => {
                        entries.push((done, entry));
                    }
                }
            };
            let progress_ref = &shared_progress;
            pending.push(async move { (index, collect_one(asset.id, reply, progress_ref).await) });
        }

        while let Some((done, entry)) = pending.next().await {
            entries.push((done, entry));
        }

        entries.sort_unstable_by_key(|(index, _)| *index);
        Ok(entries.into_iter().map(|(_, entry)| entry).collect())
    }

    /// Submits a batch only when the whole batch fits into the queue.
    ///
    /// # Errors
    /// Returns [`SubmitError::QueueFull`] when the batch does not fit and
    /// [`SubmitError::WorkerStopped`] when the worker is no longer running.
    pub async fn try_analyze_batch(
        &self,
        assets: Vec<AssetRef>,
        progress: Indicator,
    ) -> Result<Vec<BatchEntry>, SubmitError> {
        let mut updates = Vec::with_capacity(assets.len());
        let mut jobs = Vec::with_capacity(assets.len());
        for asset in assets {
            let (new_job, updates_rx) = job(asset.id);
            jobs.push(new_job);
            updates.push((asset.id, updates_rx));
        }
        self.tx.try_send_batch(jobs)?;
        Ok(self.collect(updates, progress).await)
    }

    async fn submit(&self, asset_id: Uuid) -> Result<mpsc::Receiver<JobUpdate>, SubmitError> {
        let (new_job, updates) = job(asset_id);
        self.tx.send(new_job).await?;
        Ok(updates)
    }

    async fn collect(
        &self,
        updates: Vec<(Uuid, mpsc::Receiver<JobUpdate>)>,
        progress: Indicator,
    ) -> Vec<BatchEntry> {
        let shared_progress = Mutex::new(progress);
        futures::future::join_all(
            updates
                .into_iter()
                .map(|(asset_id, reply)| collect_one(asset_id, reply, &shared_progress)),
        )
        .await
    }
}

async fn collect_one(
    asset_id: Uuid,
    mut reply: mpsc::Receiver<JobUpdate>,
    progress: &Mutex<Indicator>,
) -> BatchEntry {
    while let Some(update) = reply.recv().await {
        match update {
            JobUpdate::Started => {
                progress
                    .lock()
                    .await
                    .set_message(&rust_i18n::t!("progress.processing", asset_id = asset_id));
            }
            JobUpdate::Finished(result) => {
                let mut indicator = progress.lock().await;
                record_progress(&mut indicator, asset_id, &result);
                return (asset_id, Ok(result));
            }
        }
    }
    (asset_id, Err(SubmitError::WorkerStopped))
}

fn record_progress(indicator: &mut Indicator, asset_id: Uuid, result: &PipelineResult) {
    match result {
        Ok(_) => {
            indicator.set_message_and_inc(&rust_i18n::t!("progress.finished", asset_id = asset_id));
        }
        Err(
            AnalysisError::AlreadyProcessed { .. }
            | AnalysisError::AssetNotFound { .. }
            | AnalysisError::PermanentlyRejected { .. },
        ) => {
            indicator
                .set_message_and_dec_total(&rust_i18n::t!("progress.skipped", asset_id = asset_id));
        }
        Err(err) => {
            indicator.set_message_and_inc(&rust_i18n::t!(
                "progress.error",
                asset_id = asset_id,
                error = err.user_message()
            ));
        }
    }
}

struct Worker {
    args: Args,
    provider: Arc<ApiProvider>,
    host_manager: Arc<HostManager>,
}

impl Worker {
    async fn run(self, rx: JobReceiver) {
        let max_concurrent = self.args.max_concurrent;
        rx.map(|job| self.process_job(job))
            .buffer_unordered(max_concurrent)
            .for_each(|()| async {})
            .await;
    }

    async fn process_job(&self, job: Job) {
        if job.reply.is_closed() || job.reply.send(JobUpdate::Started).await.is_err() {
            return;
        }
        mark_activity();
        let result = tokio::select! {
            biased;
            () = job.reply.closed() => return,
            result = self.process_asset(job.asset_id) => result,
        };
        let _: Result<(), mpsc::error::SendError<JobUpdate>> =
            job.reply.send(JobUpdate::Finished(result)).await;
    }

    /// The one per-asset pipeline: Smart Search wait, thumbnail download, overwrite
    /// policy, prompt enrichment, analysis, description build and write-back.
    async fn process_asset(&self, asset_id: Uuid) -> Result<ImageAnalysisResult, AnalysisError> {
        let args = &self.args;
        let provider = self.provider.as_ref();
        let host_manager = self.host_manager.as_ref();

        if args.wait_for_smart_search {
            provider
                .wait_for_smart_search_idle(
                    args.smart_search_poll_interval,
                    args.smart_search_progress_log_interval,
                )
                .await;
        }

        let image_data = provider
            .get_thumbnail_bytes(&asset_id, args.thumbnail_size)
            .await?;

        let existing_description =
            match check_overwrite_policy(provider, &asset_id, args.effective_overwrite_policy())
                .await?
            {
                OverwriteDecision::Skip => {
                    return Err(AnalysisError::AlreadyProcessed { asset_id });
                }
                OverwriteDecision::SkipBlocked { reason } => {
                    return Err(AnalysisError::PermanentlyRejected { asset_id, reason });
                }
                OverwriteDecision::AnalyzeFresh => None,
                OverwriteDecision::PreserveExisting(desc) => Some(desc),
            };

        let final_prompt =
            enrich_prompt_if_needed(provider, &args.prompt, args.enrich_prompt, &asset_id)
                .await
                .unwrap_or_else(|| args.prompt.clone());

        let (analysis, rejected) = match host_manager
            .analyze_image(image_data, &final_prompt, asset_id)
            .await
        {
            Ok(analysis) => (analysis, false),
            Err(AnalysisError::ProviderRejected {
                status, message, ..
            }) => (
                ImageAnalysisResult {
                    asset_id,
                    description: blocked_marker_text(status, &message),
                },
                true,
            ),
            Err(err) => return Err(err),
        };

        let final_description = build_final_description(
            &analysis,
            provider,
            args.preserve_human,
            existing_description,
            args.disable_ai_wrapper,
        )
        .await?;

        provider
            .update_description(&analysis.asset_id, &final_description)
            .await?;

        if rejected {
            return Err(AnalysisError::PermanentlyRejected {
                asset_id: analysis.asset_id,
                reason: analysis.description,
            });
        }

        Ok(analysis)
    }
}
