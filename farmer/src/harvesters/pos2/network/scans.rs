//! Parallelize only DGXP quality reads. A batch ends at a repeated device,
//! a different format, or the point's memory limit. Proofs remain serial.
use super::*;
use dg_xch_plotter::packed::layered_reader_bytes;
use dg_xch_plotter::reader::ChallengeBuffers;
use std::collections::VecDeque;
use std::iter::Peekable;
use std::sync::{Mutex, Weak};
use tokio::sync::OwnedSemaphorePermit;

pub(super) type Drive = Arc<tokio::sync::Mutex<()>>;

#[derive(Default)]
pub(super) struct Drives(Mutex<HashMap<u64, Weak<tokio::sync::Mutex<()>>>>);

impl Drives {
    // Share gates across simultaneous signage points and inventory refreshes.
    pub(super) fn assign(
        &self,
        plots: &mut HashMap<String, Arc<FarmingPlot>>,
    ) -> Result<(), Error> {
        let mut drives = self
            .0
            .lock()
            .map_err(|_| Error::other("drive registry poisoned"))?;
        drives.retain(|_, gate| gate.strong_count() != 0);
        for plot in plots.values_mut() {
            if !plot.info.is_layered() {
                continue;
            }
            let Some(device) = device(&plot.path.path) else {
                continue;
            };
            let slot = drives.entry(device).or_default();
            let gate = slot.upgrade().unwrap_or_default();
            *slot = Arc::downgrade(&gate);
            Arc::get_mut(plot)
                .ok_or_else(|| Error::other("shared plot during discovery"))?
                .drive = Some(gate);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(std::fs::metadata(path).ok()?.dev())
}

#[cfg(not(unix))]
fn device(_: &Path) -> Option<u64> {
    None
}

#[derive(Clone)]
pub(super) struct Context {
    pub point: Arc<NewSignagePointHarvester>,
    pub constants: ConsensusConstants,
    pub limits: PlotLimits,
    pub search: SearchLimits,
    pub cancelled: Arc<AtomicBool>,
    pub permit: Arc<OwnedSemaphorePermit>,
    pub counters: Arc<Counters>,
    pub parallelism: usize,
}

pub(super) struct Scan {
    pub plot: Arc<FarmingPlot>,
    pub challenge: Bytes32,
    pub disk: DiskHarvester,
    offset: u16,
    chains: std::vec::IntoIter<Chain>,
}

impl Scan {
    fn open(
        ctx: &Context,
        plot: Arc<FarmingPlot>,
        challenge: Bytes32,
        spare: ChallengeBuffers,
    ) -> Result<Self, Error> {
        let mut limits = ctx.limits;
        if plot.drive.is_some() {
            limits.memory_bytes = layered_reader_bytes(plot.info.k, plot.info.group_size);
        }
        let mut disk = DiskHarvester::open_with_buffers(
            &plot.path.path,
            ctx.constants.is_testnet,
            limits,
            &ctx.cancelled,
            spare,
        )?;
        if disk.info() != &plot.info {
            return Err(Error::other("PoS2 plot changed since discovery"));
        }
        disk.prepare_group_challenge(challenge, &ctx.cancelled)?;
        // Only the proof solver may use the full budget after scans join.
        disk.limits = ctx.limits;
        Ok(Self {
            plot,
            challenge,
            disk,
            offset: 0,
            chains: Default::default(),
        })
    }

    // Stop at the first eligible quality. Keep at most one member's bounded
    // chain list, including when a group has many thousands of members.
    fn advance(
        &mut self,
        ctx: &Context,
        pause: &AtomicBool,
    ) -> Result<Option<(Chain, Bytes32)>, Error> {
        loop {
            check_cancelled(&ctx.cancelled)?;
            for chain in self.chains.by_ref() {
                check_cancelled(&ctx.cancelled)?;
                let quality = quality_hash(&chain.fragments, self.plot.info.strength);
                if eligible(
                    &ctx.constants,
                    &ctx.point,
                    self.plot.pool_contract_puzzle_hash,
                    self.plot.info.strength,
                    quality,
                )? {
                    // Let peers finish at most their current member before a
                    // serial proof can use the whole budget.
                    pause.store(true, Ordering::Relaxed);
                    return Ok(Some((chain, quality)));
                }
            }
            if self.offset == self.plot.info.group_size || pause.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let index = self
                .plot
                .info
                .index
                .checked_add(self.offset)
                .ok_or_else(|| Error::other("invalid plot group member index"))?;
            self.offset += 1;
            match self.disk.select_group_member(index).and_then(|()| {
                self.disk
                    .qualities(self.challenge, ctx.search, &ctx.cancelled)
            }) {
                Ok(chains) => self.chains = chains.into_iter(),
                Err(error) => {
                    check_cancelled(&ctx.cancelled)?;
                    ctx.counters.recovery_errors.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        "PoS2 quality search failed for {} member {index}: {error}",
                        self.plot.path.path.display()
                    );
                }
            }
        }
    }
}

enum Input {
    Open(Arc<FarmingPlot>, Bytes32, ChallengeBuffers),
    Resume(Box<Scan>),
}

type Pending = (Box<Scan>, Option<(Chain, Bytes32)>);

enum Outcome {
    Pending(Pending),
    Finished(ChallengeBuffers),
}

impl Context {
    async fn search(&self, input: Input, pause: Arc<AtomicBool>) -> Result<Outcome, Error> {
        let plot = match &input {
            Input::Open(plot, ..) => plot,
            Input::Resume(scan) => &scan.plot,
        };
        let gate = match &plot.drive {
            Some(drive) => Some(drive.clone().lock_owned().await),
            None => None,
        };
        let ctx = self.clone();
        tokio::task::spawn_blocking(move || {
            // Both permits outlive cancellation until blocking I/O returns.
            let _gate = gate;
            let _permit = &ctx.permit;
            check_cancelled(&ctx.cancelled)?;
            let mut scan = match input {
                Input::Resume(scan) => *scan,
                Input::Open(plot, challenge, spare) => {
                    ctx.counters.filter_passes.fetch_add(1, Ordering::Relaxed);
                    match Scan::open(&ctx, plot.clone(), challenge, spare) {
                        Ok(scan) => scan,
                        Err(error) => {
                            check_cancelled(&ctx.cancelled)?;
                            ctx.counters.recovery_errors.fetch_add(1, Ordering::Relaxed);
                            warn!(
                                "PoS2 quality search failed for {}: {error}",
                                plot.path.path.display()
                            );
                            return Ok(Outcome::Finished(ChallengeBuffers::default()));
                        }
                    }
                }
            };
            let hit = scan.advance(&ctx, &pause)?;
            if hit.is_none() && scan.offset == scan.plot.info.group_size {
                Ok(Outcome::Finished(scan.disk.plot.into_challenge_buffers()))
            } else {
                Ok(Outcome::Pending((Box::new(scan), hit)))
            }
        })
        .await
        .map_err(Error::other)?
    }
}

type Job = (Arc<FarmingPlot>, Bytes32);

fn batch(
    input: &mut Peekable<impl Iterator<Item = Job>>,
    parallelism: usize,
    budget: u64,
) -> Vec<Job> {
    let Some(first) = input.next() else {
        return Vec::new();
    };
    let mut jobs = vec![first];
    if parallelism == 1 || jobs[0].0.drive.is_none() {
        return jobs;
    }
    let required = |p: &FarmingPlot| layered_reader_bytes(p.info.k, p.info.group_size);
    let mut available = budget.saturating_sub(required(&jobs[0].0));
    while jobs.len() < parallelism {
        let Some(job) = input.next_if(|(plot, _)| {
            required(plot) <= available
                && plot.drive.as_ref().is_some_and(|next| {
                    jobs.iter()
                        .all(|(p, _)| p.drive.as_ref().is_some_and(|d| !Arc::ptr_eq(d, next)))
                })
        }) else {
            break;
        };
        available -= required(&job.0);
        jobs.push(job);
    }
    jobs
}

#[derive(Default)]
pub(super) struct Batch {
    ready: VecDeque<Result<Pending, Error>>,
    spare: Vec<ChallengeBuffers>,
}

impl Batch {
    pub(super) fn resume(&mut self, scan: Scan) {
        self.ready.push_front(Ok((Box::new(scan), None)));
    }

    pub(super) async fn next(
        &mut self,
        ctx: &Context,
        input: &mut Peekable<impl Iterator<Item = Job>>,
    ) -> Result<Option<(Scan, Chain, Bytes32)>, Error> {
        loop {
            check_cancelled(&ctx.cancelled)?;
            if let Some(next) = self.ready.pop_front() {
                let (scan, hit) = next?;
                if let Some((chain, quality)) = hit {
                    return Ok(Some((*scan, chain, quality)));
                }
                match ctx.search(Input::Resume(scan), Arc::default()).await? {
                    Outcome::Pending(next) => self.ready.push_front(Ok(next)),
                    Outcome::Finished(buffers) if self.ready.is_empty() => self.spare.push(buffers),
                    Outcome::Finished(_) => {}
                }
                continue;
            }

            let jobs = batch(input, ctx.parallelism, ctx.limits.memory_bytes);
            if jobs.is_empty() {
                return Ok(None);
            }
            let pause = Arc::new(AtomicBool::new(false));
            self.spare.truncate(jobs.len());
            let tasks = jobs.into_iter().map(|(plot, challenge)| {
                ctx.search(
                    Input::Open(plot, challenge, self.spare.pop().unwrap_or_default()),
                    pause.clone(),
                )
            });
            // join_all yields results in discovery order regardless of drive speed.
            for result in futures_util::future::join_all(tasks).await {
                match result {
                    Ok(Outcome::Pending(next)) => self.ready.push_back(Ok(next)),
                    Ok(Outcome::Finished(buffers)) => self.spare.push(buffers),
                    Err(error) => self.ready.push_back(Err(error)),
                }
            }
            // A solver can use the entire memory budget. Keep the active
            // member for its local proof check, release all idle buffers.
            if !self.ready.is_empty() {
                self.spare.clear();
                for (scan, _) in self.ready.iter_mut().skip(1).flatten() {
                    scan.disk.plot.release_challenge_buffers();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(dir: &Path) -> (Arc<FarmingPlot>, Arc<FarmingPlot>, ConsensusConstants) {
        let (source, keys, mut constants) = super::super::tests::single_group(dir);
        constants.hard_fork2_height = 0;
        constants.number_zero_bits_plot_filter_v2 = 0;
        let path = dir.join("packed.dgplot");
        dg_xch_plotter::packed::transcode_layered(&source, &path, &AtomicBool::new(false)).unwrap();
        let ordinary = FarmingPlot::open(source, &keys, &constants).unwrap();
        let mut layered = FarmingPlot::open(path, &keys, &constants).unwrap();
        layered.drive = Some(Arc::default());
        (Arc::new(ordinary), Arc::new(layered), constants)
    }

    #[test]
    #[cfg(unix)]
    fn discovery_reuses_the_device_gate_across_refreshes_only_for_layered_plots() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir_in(dir.path()).unwrap();
        let gates = Drives::default();
        let discover = |path| {
            let (standard, layered, _) = fixture(path);
            let mut plots = HashMap::from([("a".into(), standard), ("b".into(), layered)]);
            gates.assign(&mut plots).unwrap();
            assert!(plots["a"].drive.is_none());
            plots["b"].drive.clone().unwrap()
        };
        let before = discover(dir.path());
        let after = discover(other.path());
        assert!(Arc::ptr_eq(&before, &after));
    }

    #[test]
    fn batches_are_ordered_and_stop_at_device_format_and_memory_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let (standard, a, _) = fixture(dir.path());
        let other = tempfile::tempdir().unwrap();
        let (_, b, _) = fixture(other.path());
        let required = layered_reader_bytes(a.info.k, a.info.group_size);
        for (lanes, bytes, sizes) in [
            (1, 3 * required, vec![1, 1, 1, 1, 1, 1]),
            (2, 2 * required - 1, vec![1, 1, 1, 1, 1, 1]),
            (3, 3 * required, vec![2, 1, 1, 2]),
            (2, 2 * required, vec![2, 1, 1, 2]),
        ] {
            let mut input = [&a, &b, &a, &standard, &b, &a]
                .into_iter()
                .enumerate()
                .map(|(i, plot)| (plot.clone(), Bytes32::from([i as u8; 32])))
                .peekable();
            let mut seen = Vec::new();
            for n in sizes {
                let jobs = batch(&mut input, lanes, bytes);
                assert_eq!(jobs.len(), n);
                seen.extend(jobs.into_iter().map(|(_, c)| c.const_bytes()[0]));
            }
            assert_eq!(seen, [0, 1, 2, 3, 4, 5]);
            assert!(input.next().is_none());
        }
    }

    async fn context(constants: ConsensusConstants) -> Context {
        Context {
            point: Arc::new(NewSignagePointHarvester {
                challenge_hash: [0; 32].into(),
                sp_hash: [7; 32].into(),
                difficulty: 0,
                sub_slot_iters: constants.sub_slot_iters_starting,
                signage_point_index: 17,
                pool_difficulties: Vec::new(),
                filter_prefix_bits: 0,
                peak_height: 100,
                last_tx_height: 99,
                filter_challenge: Some([8; 32].into()),
            }),
            constants,
            limits: PlotLimits::default(),
            search: SearchLimits {
                max_hashes: 100_000_000,
                max_results: 32,
            },
            cancelled: Arc::default(),
            permit: Arc::new(Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap()),
            counters: Arc::default(),
            parallelism: 2,
        }
    }

    #[tokio::test]
    async fn another_device_can_scan_while_first_is_busy_and_cancellation_stops_waiting_scan() {
        let dir = tempfile::tempdir().unwrap();
        let (_, a, constants) = fixture(dir.path());
        let other = tempfile::tempdir().unwrap();
        let (_, b, _) = fixture(other.path());
        let ctx = context(constants).await;
        let held = a.drive.clone().unwrap().lock_owned().await;
        let mut input = [a, b]
            .into_iter()
            .map(|p| (p, Bytes32::default()))
            .peekable();
        let mut batch = Batch::default();
        let run = batch.next(&ctx, &mut input);
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("first scan must wait for its drive"),
            _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("second scan did not start"),
            _ = async {
                while ctx.counters.filter_passes.load(Ordering::Relaxed) == 0 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        ctx.cancelled.store(true, Ordering::Release);
        drop(held);
        assert_eq!(run.await.err().unwrap().kind(), ErrorKind::Interrupted);
        assert_eq!(ctx.counters.filter_passes.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn paused_member_and_remaining_chains_are_consumed_once_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (_, a, constants) = fixture(dir.path());
        let ctx = context(constants).await;
        let mut scan = Scan::open(&ctx, a, Bytes32::default(), Default::default()).unwrap();
        let pause = AtomicBool::new(true);
        assert!(scan.advance(&ctx, &pause).unwrap().is_none());
        assert_eq!(scan.offset, 0);
        let chains = [Chain { fragments: [3; 16] }, Chain { fragments: [7; 16] }];
        scan.chains = Vec::from(chains).into_iter();
        scan.offset = 1;
        let mut batch = Batch::default();
        batch.resume(scan);
        let mut input = std::iter::empty().peekable();
        for expected in chains {
            let (scan, chain, quality) = batch.next(&ctx, &mut input).await.unwrap().unwrap();
            assert_eq!(chain, expected);
            assert_eq!(
                quality,
                quality_hash(&chain.fragments, scan.plot.info.strength)
            );
            batch.resume(scan);
        }
        assert!(batch.next(&ctx, &mut input).await.unwrap().is_none());
    }
}
