use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use tokio::time::sleep;

use anyhow::Context;
use futures_util::{StreamExt, stream::FuturesUnordered};

use crate::{
    checkpoint::{BlockAnchor, BlockRange, CheckpointStore, plan_next_range},
    config::{ChainConfig, RuntimeConfig},
    database::EventWriter,
    datalens::{
        DatalensBlockQuery, DatalensLogQuery, DatalensLogQueryResult, DatalensLogReader,
        IncompleteReason,
    },
    decoder::EventDecoder,
    planner::chain_dataset,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RunnerReport {
    pub chains_processed: u64,
    pub ranges_queried: u64,
    pub records_read: u64,
    pub records_decoded: u64,
    pub records_written: u64,
    pub checkpoints_advanced: u64,
}

impl RunnerReport {
    fn add_chain_report(&mut self, chain_report: ChainRunReport) {
        self.chains_processed += chain_report.chains_processed;
        self.ranges_queried += chain_report.ranges_queried;
        self.records_read += chain_report.records_read;
        self.records_decoded += chain_report.records_decoded;
        self.records_written += chain_report.records_written;
        self.checkpoints_advanced += chain_report.checkpoints_advanced;
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ChainRunReport {
    chains_processed: u64,
    ranges_queried: u64,
    records_read: u64,
    records_decoded: u64,
    records_written: u64,
    checkpoints_advanced: u64,
    caught_up: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ProcessedRangeReport {
    next_block: u64,
    ranges_queried: u64,
    records_read: u64,
    records_decoded: u64,
    records_written: u64,
    checkpoints_advanced: u64,
    stop_poll: bool,
}

trait RunReport {
    fn ranges_queried(&self) -> u64;

    fn should_sleep_after_run(&self) -> bool {
        self.ranges_queried() == 0
    }
}

impl RunReport for RunnerReport {
    fn ranges_queried(&self) -> u64 {
        self.ranges_queried
    }
}

impl RunReport for ChainRunReport {
    fn ranges_queried(&self) -> u64 {
        self.ranges_queried
    }

    fn should_sleep_after_run(&self) -> bool {
        self.caught_up || self.ranges_queried == 0
    }
}

pub struct IndexerRunner<R, C, D, W> {
    config: RuntimeConfig,
    reader: R,
    checkpoints: C,
    decoder: D,
    writer: W,
}

impl<R, C, D, W> IndexerRunner<R, C, D, W> {
    pub fn new(config: RuntimeConfig, reader: R, checkpoints: C, decoder: D, writer: W) -> Self {
        Self {
            config,
            reader,
            checkpoints,
            decoder,
            writer,
        }
    }
}

impl<R, C, D, W> IndexerRunner<R, C, D, W>
where
    R: DatalensLogReader,
    C: CheckpointStore + Sync,
    D: EventDecoder,
    W: EventWriter,
{
    pub async fn run_loop(&self) -> anyhow::Result<()> {
        let mut runs = self
            .config
            .enabled_chains
            .iter()
            .cloned()
            .map(|chain| self.run_chain_loop(chain))
            .collect::<FuturesUnordered<_>>();

        while let Some(result) = runs.next().await {
            result?;
        }

        Ok(())
    }

    async fn run_chain_loop(&self, chain: ChainConfig) -> anyhow::Result<()> {
        let mut consecutive_failures = 0;
        loop {
            match self.run_chain_once(chain.clone()).await {
                Ok(report) => {
                    consecutive_failures = 0;
                    if let Ok(dataset) = chain_dataset(chain.chain_id) {
                        crate::metrics::record_chain_pass(chain.chain_id, dataset, true, 0);
                    }
                    if should_sleep_after_report(&report) {
                        sleep(self.config.poll_interval).await;
                    }
                }
                Err(error) => {
                    consecutive_failures += 1;
                    if let Ok(dataset) = chain_dataset(chain.chain_id) {
                        crate::metrics::record_chain_pass(
                            chain.chain_id,
                            dataset,
                            false,
                            consecutive_failures,
                        );
                    }
                    let backoff = failure_backoff(self.config.poll_interval, consecutive_failures);
                    log::error!(
                        "ORMP Datalens chain pass failed chain_id={} start_block={} consecutive_failures={} backoff_ms={} error={:#}",
                        chain.chain_id,
                        chain.start_block,
                        consecutive_failures,
                        backoff.as_millis(),
                        error
                    );
                    sleep(backoff).await;
                }
            }
        }
    }

    pub async fn run_once(&self) -> anyhow::Result<RunnerReport> {
        let mut report = RunnerReport::default();
        let mut runs = self
            .config
            .enabled_chains
            .iter()
            .cloned()
            .map(|chain| self.run_chain_once(chain))
            .collect::<FuturesUnordered<_>>();

        while let Some(chain_report) = runs.next().await {
            report.add_chain_report(chain_report?);
        }

        Ok(report)
    }

    async fn run_chain_once(&self, chain: ChainConfig) -> anyhow::Result<ChainRunReport> {
        let dataset = chain_dataset(chain.chain_id)?;
        let mut checkpoint = self
            .checkpoints
            .read_or_create(chain.chain_id, dataset, chain.start_block)
            .await
            .with_context(|| {
                format!(
                    "read or create ORMP checkpoint chain_id={} dataset={} start_block={}",
                    chain.chain_id, dataset, chain.start_block
                )
            })?;
        if chain.finality_mode.uses_reorg_protection()
            && let Some(rollback_block) = self
                .rollback_reorged_anchors(&chain, dataset, checkpoint.next_block)
                .await?
        {
            checkpoint.next_block = rollback_block;
        }
        let latest_block = self
            .reader
            .latest_block(chain.chain_id, chain.finality_mode)
            .await
            .with_context(|| format!("query Datalens chain head for chain {}", chain.chain_id))?;
        let target_block = latest_block.saturating_sub(self.config.datalens.head_buffer_blocks);
        crate::metrics::record_chain_head(chain.chain_id, dataset, latest_block, target_block);
        if checkpoint.next_block > target_block {
            crate::metrics::record_remaining_blocks(chain.chain_id, dataset, 0);
            log::info!(
                "skipping ORMP Datalens chain_id={} dataset={} checkpoint_next_block={} target_block={} latest_block={} head_buffer_blocks={} checkpoint_ahead_of_target=true",
                chain.chain_id,
                dataset,
                checkpoint.next_block,
                target_block,
                latest_block,
                self.config.datalens.head_buffer_blocks,
            );
            return Ok(ChainRunReport {
                caught_up: true,
                ..ChainRunReport::default()
            });
        }

        let mut report = ChainRunReport::default();
        let mut stop_poll = false;
        while checkpoint.next_block <= target_block && !stop_poll {
            let mut range = plan_next_range(&checkpoint, chain.batch_size).with_context(|| {
                format!(
                    "plan ORMP checkpoint range chain_id={} dataset={} checkpoint_next_block={} batch_size={}",
                    chain.chain_id, dataset, checkpoint.next_block, chain.batch_size
                )
            })?;
            range.to_block = range.to_block.min(target_block);

            let range_report = self
                .process_range(&chain, dataset, range, target_block)
                .await?;
            report.ranges_queried += range_report.ranges_queried;
            report.records_read += range_report.records_read;
            report.records_decoded += range_report.records_decoded;
            report.records_written += range_report.records_written;
            report.checkpoints_advanced += range_report.checkpoints_advanced;
            checkpoint.next_block = range_report.next_block;
            stop_poll = range_report.stop_poll;
        }

        if report.ranges_queried > 0 {
            report.chains_processed = 1;
        }
        report.caught_up = true;
        Ok(report)
    }

    async fn process_range(
        &self,
        chain: &ChainConfig,
        dataset: &str,
        range: BlockRange,
        target_block: u64,
    ) -> anyhow::Result<ProcessedRangeReport> {
        log_query_start(chain, dataset, range, target_block);
        let batch_started = Instant::now();
        let result = match self.query_range_once(chain, dataset, range).await {
            Ok(result) => {
                crate::metrics::record_datalens_request(chain.chain_id, dataset, "logs", true);
                result
            }
            Err(error) => {
                crate::metrics::record_datalens_request(chain.chain_id, dataset, "logs", false);
                crate::metrics::record_range_failure(chain.chain_id, dataset);
                return Err(error);
            }
        };
        self.process_successful_range(chain, dataset, range, target_block, batch_started, result)
            .await
    }

    async fn finalized_head(&self, chain_id: u64) -> anyhow::Result<u64> {
        self.reader
            .finalized_head(chain_id)
            .await
            .with_context(|| format!("query Datalens finalized head for chain {chain_id}"))
    }

    async fn query_range_once(
        &self,
        chain: &ChainConfig,
        dataset: &str,
        range: BlockRange,
    ) -> anyhow::Result<DatalensLogQueryResult> {
        self.reader
            .query_logs(DatalensLogQuery {
                chain_id: chain.chain_id,
                from_block: range.from_block,
                to_block: range.to_block,
                contracts: chain.contracts.clone(),
                topics: chain.topics.clone(),
                finality_mode: chain.finality_mode,
            })
            .await
            .with_context(|| {
                format!(
                    "query ORMP Datalens logs chain_id={} dataset={} from_block={} to_block={}",
                    chain.chain_id, dataset, range.from_block, range.to_block
                )
            })
    }

    async fn process_successful_range(
        &self,
        chain: &ChainConfig,
        dataset: &str,
        range: BlockRange,
        target_block: u64,
        batch_started: Instant,
        result: DatalensLogQueryResult,
    ) -> anyhow::Result<ProcessedRangeReport> {
        let records_read = result.logs.len();
        let stop_without_progress = || {
            crate::metrics::record_remaining_blocks(
                chain.chain_id,
                dataset,
                remaining_blocks(target_block, range.from_block),
            );
            ProcessedRangeReport {
                next_block: range.from_block,
                ranges_queried: 1,
                records_read: records_read as u64,
                stop_poll: true,
                ..ProcessedRangeReport::default()
            }
        };
        let Some(served_end) = result.served_end else {
            record_incomplete(chain.chain_id, dataset, result.incomplete_reason);
            log::info!(
                "ORMP Datalens batch served nothing chain_id={} dataset={} from_block={} to_block={} incomplete={:?}",
                chain.chain_id,
                dataset,
                range.from_block,
                range.to_block,
                result.incomplete_reason
            );
            return Ok(stop_without_progress());
        };
        let served_start = result.served_start.with_context(|| {
            format!(
                "Datalens log query served end without start chain_id={} dataset={} from_block={} to_block={}",
                chain.chain_id, dataset, range.from_block, range.to_block
            )
        })?;
        if served_start != range.from_block {
            anyhow::bail!(
                "Datalens log query served start {served_start} does not match from_block {} chain_id={} dataset={} to_block={}",
                range.from_block,
                chain.chain_id,
                dataset,
                range.to_block
            );
        }
        let served_end = served_end.min(range.to_block);
        record_incomplete(chain.chain_id, dataset, result.incomplete_reason);
        let stop_poll = result.incomplete_reason.is_some() || served_end < range.to_block;
        let incomplete_reason = result.incomplete_reason;
        let logs = result.logs;
        let mut events = Vec::new();
        for log in &logs {
            let topic0 = log
                .topics
                .first()
                .map(String::as_str)
                .unwrap_or("<missing>");
            events.extend(self.decoder.decode(log).await.with_context(|| {
                format!(
                    "decode ORMP Datalens log chain_id={} block_number={} transaction_hash={} log_index={} address={} topic0={}",
                    log.chain_id,
                    log.block_number,
                    log.transaction_hash,
                    log.log_index,
                    log.address,
                    topic0
                )
            })?);
        }
        let next_block = served_end.checked_add(1).with_context(|| {
            format!(
                "ORMP checkpoint next block overflow chain_id={} dataset={} served_end={served_end}",
                chain.chain_id, dataset
            )
        })?;
        let served_range = BlockRange {
            from_block: range.from_block,
            to_block: served_end,
        };
        let Some(anchors) = self
            .block_anchors_for_range(chain, dataset, served_range, &logs)
            .await?
        else {
            return Ok(stop_without_progress());
        };
        let written = self
            .writer
            .write_events_and_advance_checkpoint(
                &self.checkpoints,
                &events,
                &anchors,
                chain.chain_id,
                dataset,
                next_block,
            )
            .await
            .with_context(|| {
                format!(
                    "write ORMP events chain_id={} dataset={} from_block={} served_end={served_end} next_block={next_block}",
                    chain.chain_id, dataset, range.from_block
                )
            })?;

        let progress = batch_progress(
            served_range,
            target_block,
            next_block,
            batch_started.elapsed(),
        );
        crate::metrics::record_range_success(crate::metrics::RangeSuccessMetrics {
            chain_id: chain.chain_id,
            dataset,
            blocks_processed: progress.batch_blocks,
            records_read: records_read as u64,
            records_decoded: events.len() as u64,
            records_written: written as u64,
            remaining_blocks: progress.remaining_blocks,
            duration_seconds: batch_started.elapsed().as_secs_f64(),
        });
        log::info!(
            "ORMP Datalens batch completed chain_id={} dataset={} from_block={} to_block={} served_end={served_end} target_block={} records_count={} decoded_count={} written_count={} checkpoint_next_block={} checkpoint_advanced=true stop_poll={stop_poll} incomplete={:?} batch_blocks={} remaining_blocks={} batch_duration_ms={} current_rate_blocks_per_second={:.2} eta_seconds={}",
            chain.chain_id,
            dataset,
            range.from_block,
            range.to_block,
            target_block,
            records_read,
            events.len(),
            written,
            next_block,
            incomplete_reason,
            progress.batch_blocks,
            progress.remaining_blocks,
            progress.batch_duration_ms,
            progress.current_rate_blocks_per_second,
            progress.eta_seconds,
        );

        Ok(ProcessedRangeReport {
            next_block,
            ranges_queried: 1,
            records_read: records_read as u64,
            records_decoded: events.len() as u64,
            records_written: written as u64,
            checkpoints_advanced: 1,
            stop_poll,
        })
    }

    async fn rollback_reorged_anchors(
        &self,
        chain: &ChainConfig,
        dataset: &str,
        checkpoint_next_block: u64,
    ) -> anyhow::Result<Option<u64>> {
        let Some(to_block) = checkpoint_next_block.checked_sub(1) else {
            return Ok(None);
        };
        let finalized = self.finalized_head(chain.chain_id).await?;
        let from_block = chain
            .start_block
            .max(checkpoint_next_block.saturating_sub(self.config.reorg_window_blocks))
            .max(finalized.saturating_add(1));
        if from_block > to_block {
            return Ok(None);
        }
        let anchors = self
            .checkpoints
            .read_block_anchors(chain.chain_id, dataset, from_block, to_block)
            .await
            .with_context(|| {
                format!(
                    "read ORMP block anchors chain_id={} dataset={} from_block={} to_block={}",
                    chain.chain_id, dataset, from_block, to_block
                )
            })?;
        let stored_anchors = anchors
            .into_iter()
            .map(|anchor| (anchor.block_number, anchor))
            .collect::<BTreeMap<_, _>>();
        let current_blocks_result = self
            .reader
            .query_blocks(DatalensBlockQuery {
                chain_id: chain.chain_id,
                from_block,
                to_block,
                finality_mode: chain.finality_mode,
            })
            .await;
        crate::metrics::record_datalens_request(
            chain.chain_id,
            dataset,
            "blocks",
            current_blocks_result.is_ok(),
        );
        let current_blocks = current_blocks_result.with_context(|| {
                format!(
                    "query ORMP Datalens reorg block anchors chain_id={} dataset={} from_block={} to_block={}",
                    chain.chain_id, dataset, from_block, to_block
                )
            })?;
        if !current_blocks.covers(from_block, to_block) {
            record_incomplete(chain.chain_id, dataset, current_blocks.incomplete_reason);
            log::info!(
                "ORMP Datalens reorg check waiting chain_id={} dataset={dataset} from_block={from_block} to_block={to_block} incomplete={:?}",
                chain.chain_id,
                current_blocks.incomplete_reason
            );
            return Ok(None);
        }
        let current_blocks = current_blocks
            .blocks
            .into_iter()
            .map(|block| (block.block_number, block))
            .collect::<HashMap<_, _>>();

        let rollback_block = (from_block..=to_block).find(|block_number| {
            let Some(anchor) = stored_anchors.get(block_number) else {
                return true;
            };
            current_blocks
                .get(block_number)
                .is_none_or(|block| block.block_hash != anchor.block_hash)
        });
        let Some(rollback_block) = rollback_block else {
            return Ok(None);
        };

        log::warn!(
            "rolling back ORMP reorged range chain_id={} dataset={} rollback_block={} checkpoint_next_block={} finality={}",
            chain.chain_id,
            dataset,
            rollback_block,
            checkpoint_next_block,
            chain.finality_mode.as_str(),
        );
        self.checkpoints
            .rollback_legacy_from(chain.chain_id, dataset, rollback_block)
            .await
            .with_context(|| {
                format!(
                    "rollback ORMP legacy rows chain_id={} dataset={} rollback_block={}",
                    chain.chain_id, dataset, rollback_block
                )
            })?;
        crate::metrics::record_reorg_rollback(chain.chain_id, dataset);
        Ok(Some(rollback_block))
    }

    async fn block_anchors_for_range(
        &self,
        chain: &ChainConfig,
        dataset: &str,
        range: BlockRange,
        logs: &[crate::datalens::DatalensLog],
    ) -> anyhow::Result<Option<Vec<BlockAnchor>>> {
        if !chain.finality_mode.uses_reorg_protection() {
            return Ok(Some(block_anchors_from_logs(
                chain.chain_id,
                dataset,
                chain.finality_mode,
                logs,
            )));
        }

        let finalized = self.finalized_head(chain.chain_id).await?;
        let from_block = range.from_block.max(finalized.saturating_add(1));
        if from_block > range.to_block {
            return Ok(Some(Vec::new()));
        }
        let range = BlockRange {
            from_block,
            to_block: range.to_block,
        };

        let blocks_result = self
            .reader
            .query_blocks(DatalensBlockQuery {
                chain_id: chain.chain_id,
                from_block: range.from_block,
                to_block: range.to_block,
                finality_mode: chain.finality_mode,
            })
            .await;
        crate::metrics::record_datalens_request(
            chain.chain_id,
            dataset,
            "blocks",
            blocks_result.is_ok(),
        );
        let blocks = blocks_result.with_context(|| {
                format!(
                    "query ORMP Datalens block anchors chain_id={} dataset={} from_block={} to_block={}",
                    chain.chain_id, dataset, range.from_block, range.to_block
                )
            })?;
        if !blocks.covers(range.from_block, range.to_block) {
            record_incomplete(chain.chain_id, dataset, blocks.incomplete_reason);
            log::info!(
                "ORMP Datalens block anchors waiting chain_id={} dataset={dataset} from_block={} to_block={} incomplete={:?}",
                chain.chain_id,
                range.from_block,
                range.to_block,
                blocks.incomplete_reason
            );
            return Ok(None);
        }

        block_anchors_from_blocks(
            chain.chain_id,
            dataset,
            chain.finality_mode,
            range,
            blocks.blocks,
        )
        .map(Some)
    }
}

fn block_anchors_from_logs(
    chain_id: u64,
    dataset: &str,
    finality: crate::config::FinalityMode,
    logs: &[crate::datalens::DatalensLog],
) -> Vec<BlockAnchor> {
    let mut anchors = BTreeMap::new();
    for log in logs {
        let Some(block_hash) = log.block_hash.as_ref() else {
            continue;
        };
        anchors
            .entry(log.block_number)
            .or_insert_with(|| BlockAnchor {
                chain_id,
                dataset: dataset.to_owned(),
                block_number: log.block_number,
                block_hash: block_hash.clone(),
                parent_hash: log.parent_hash.clone(),
                finality,
            });
    }
    anchors.into_values().collect()
}

fn block_anchors_from_blocks(
    chain_id: u64,
    dataset: &str,
    finality: crate::config::FinalityMode,
    range: BlockRange,
    blocks: Vec<crate::datalens::DatalensBlock>,
) -> anyhow::Result<Vec<BlockAnchor>> {
    let blocks = blocks
        .into_iter()
        .map(|block| (block.block_number, block))
        .collect::<BTreeMap<_, _>>();
    let mut anchors = Vec::new();
    for block_number in range.from_block..=range.to_block {
        let Some(block) = blocks.get(&block_number) else {
            anyhow::bail!(
                "Datalens block query missing block header chain_id={} dataset={} block_number={}",
                chain_id,
                dataset,
                block_number
            );
        };
        anchors.push(BlockAnchor {
            chain_id,
            dataset: dataset.to_owned(),
            block_number,
            block_hash: block.block_hash.clone(),
            parent_hash: block.parent_hash.clone(),
            finality,
        });
    }
    Ok(anchors)
}

fn record_incomplete(chain_id: u64, dataset: &str, reason: Option<IncompleteReason>) {
    let Some(reason) = reason else {
        return;
    };
    crate::metrics::record_incomplete_serve(chain_id, dataset, reason.as_str());
    if !matches!(
        reason,
        IncompleteReason::ProviderError | IncompleteReason::BudgetExhausted
    ) {
        return;
    }
    log::warn!(
        "ORMP Datalens serve stalled chain_id={chain_id} dataset={dataset} incomplete={}",
        reason.as_str()
    );
}

fn log_query_start(chain: &ChainConfig, dataset: &str, range: BlockRange, target_block: u64) {
    log::info!(
        "querying ORMP Datalens logs chain_id={} dataset={} from_block={} to_block={} target_block={} batch_size={} contracts={} topics={} finality={}",
        chain.chain_id,
        dataset,
        range.from_block,
        range.to_block,
        target_block,
        chain.batch_size,
        chain.contracts.len(),
        chain.topics.len(),
        chain.finality_mode.as_str(),
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct BatchProgress {
    batch_blocks: u64,
    remaining_blocks: u64,
    batch_duration_ms: u128,
    current_rate_blocks_per_second: f64,
    eta_seconds: u64,
}

fn remaining_blocks(target_block: u64, next_block: u64) -> u64 {
    target_block
        .checked_sub(next_block)
        .map_or(0, |distance| distance.saturating_add(1))
}

fn batch_progress(
    range: BlockRange,
    target_block: u64,
    next_block: u64,
    duration: Duration,
) -> BatchProgress {
    let batch_blocks = range
        .to_block
        .saturating_sub(range.from_block)
        .saturating_add(1);
    let remaining_blocks = remaining_blocks(target_block, next_block);
    let elapsed_seconds = duration.as_secs_f64().max(0.001);
    let current_rate_blocks_per_second = batch_blocks as f64 / elapsed_seconds;
    let eta_seconds = if remaining_blocks == 0 {
        0
    } else {
        (remaining_blocks as f64 / current_rate_blocks_per_second).ceil() as u64
    };

    BatchProgress {
        batch_blocks,
        remaining_blocks,
        batch_duration_ms: duration.as_millis(),
        current_rate_blocks_per_second,
        eta_seconds,
    }
}

fn should_sleep_after_report<R>(report: &R) -> bool
where
    R: RunReport,
{
    report.should_sleep_after_run()
}

fn failure_backoff(poll_interval: Duration, consecutive_failures: u64) -> Duration {
    let multiplier = 1_u128 << consecutive_failures.saturating_sub(1).min(10);
    let millis = poll_interval.as_millis().max(1).saturating_mul(multiplier);
    Duration::from_millis(millis.min(60_000) as u64)
}

#[cfg(test)]
mod tests {
    use super::remaining_blocks;

    #[test]
    fn remaining_blocks_includes_the_target_without_overflow() {
        assert_eq!(remaining_blocks(25, 25), 1);
        assert_eq!(remaining_blocks(25, 26), 0);
        assert_eq!(remaining_blocks(u64::MAX, 0), u64::MAX);
    }
}
