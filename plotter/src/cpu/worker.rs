use super::{MAX_THREADS, plot_one, topology};
use crate::{PlotInfo, PlotRequest, PoolBinding};
use dg_xch_pos2::{compute::check_cancelled, plotting::PlotLimits};
use std::{
    io::{self, BufRead, BufReader, Error, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

/// Physical cores for a CPU plot worker and its optional wider matching mask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub cpus: Vec<usize>,
    pub matching: Option<Vec<usize>>,
}

/// Private child command. Only public keys and resource settings cross the
/// command line. A worker generates its own private plot keys.
#[derive(clap::Args)]
pub struct Worker {
    #[arg(long, value_delimiter = ',', required = true)]
    cpus: Vec<usize>,
    #[arg(long, value_delimiter = ',')]
    matching_cpus: Vec<usize>,
    #[arg(long)]
    testnet: bool,
    farmer: String,
    pool: String,
    meta_group: u8,
    memory_bytes: u64,
    max_entries: usize,
    max_work: u64,
    directory: PathBuf,
}

fn bytes<const N: usize>(s: &str) -> io::Result<[u8; N]> {
    let mut out = [0; N];
    hex::decode_to_slice(s, &mut out)
        .map_err(|_| Error::other("invalid CPU worker key or plot ID"))?;
    Ok(out)
}

impl Worker {
    /// Start a k28 strength-2 worker via the current executable's
    /// `plotter cpu-worker` command. Write one byte of value 1 per plot to
    /// stdin and read one hex ID per published file from stdout. Close stdin
    /// to request cancellation and wait for the child before returning.
    pub fn launch(
        request: &PlotRequest,
        directory: &Path,
        limits: PlotLimits,
        placement: &Placement,
    ) -> io::Result<Child> {
        if (request.k, request.strength, request.index) != (28, 2, 0) {
            return Err(Error::new(
                io::ErrorKind::InvalidInput,
                "CPU workers require k28, strength 2 and index zero",
            ));
        }
        let mut command = Command::new(std::env::current_exe()?);
        command.args(["plotter", "cpu-worker", "--cpus"]).arg(
            placement
                .cpus
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(","),
        );
        if let Some(cpus) = &placement.matching {
            command.arg("--matching-cpus").arg(
                cpus.iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        if request.testnet {
            command.arg("--testnet");
        }
        command
            .arg(hex::encode(request.farmer_public_key))
            .arg(match &request.pool {
                PoolBinding::PublicKey(key) => hex::encode(key),
                PoolBinding::Contract(hash) => hex::encode(hash),
            })
            .arg(request.meta_group.to_string())
            .arg(limits.memory_bytes.to_string())
            .arg(limits.max_entries.to_string())
            .arg(limits.max_work.to_string())
            .arg("--")
            .arg(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
    }

    pub fn run(self) -> io::Result<()> {
        if self.cpus.len() > MAX_THREADS {
            return Err(Error::other("CPU worker exceeds plotting thread limit"));
        }
        // Rayon threads inherit the creating thread's mask. Create the
        // matching pool before narrowing affinity for indexing and I/O.
        let matching = if self.matching_cpus.is_empty() {
            None
        } else {
            if self.matching_cpus.len() > MAX_THREADS
                || !self.cpus.iter().all(|cpu| self.matching_cpus.contains(cpu))
            {
                return Err(Error::other("invalid CPU matching mask"));
            }
            topology::pin(&self.matching_cpus)?;
            Some(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(self.matching_cpus.len())
                    .build()
                    .map_err(Error::other)?,
            )
        };
        topology::pin(&self.cpus)?;
        rayon::ThreadPoolBuilder::new()
            .num_threads(self.cpus.len())
            .build_global()
            .map_err(Error::other)?;
        let request = PlotRequest {
            farmer_public_key: bytes(&self.farmer)?,
            pool: if self.pool.len() == 64 {
                PoolBinding::Contract(bytes(&self.pool)?)
            } else {
                PoolBinding::PublicKey(bytes(&self.pool)?)
            },
            meta_group: self.meta_group,
            k: 28,
            strength: 2,
            index: 0,
            testnet: self.testnet,
        };
        let limits = PlotLimits {
            memory_bytes: self.memory_bytes,
            max_entries: self.max_entries,
            max_work: self.max_work,
        };
        // One byte grants one job. EOF cancels even a running job if the
        // parent exits or the desktop clears its queue.
        // Ctrl-C reaches every process of the terminal, this one included.
        let cancelled = crate::interrupt::flag();
        let stop = cancelled;
        let (start, jobs) = mpsc::sync_channel(1);
        thread::Builder::new().spawn(move || {
            let mut input = io::stdin().lock();
            let mut token = [0];
            while input.read_exact(&mut token).is_ok() && token == [1] && start.send(()).is_ok() {}
            stop.store(true, Ordering::Release);
        })?;
        for () in jobs {
            let (_, info) = plot_one(
                &request,
                &self.directory,
                limits,
                cancelled,
                matching.as_ref(),
            )?;
            let mut output = io::stdout().lock();
            writeln!(output, "{}", hex::encode(info.plot_id))?;
            output.flush()?;
        }
        Ok(())
    }
}

// The parent owns every child even if starting a reader thread fails.
// Closing stdin signals cancellation at the normal plot checkpoints.
struct Process(Child);

impl Process {
    fn start(&mut self) -> io::Result<()> {
        self.0
            .stdin
            .as_mut()
            .ok_or_else(|| Error::other("missing worker input"))?
            .write_all(&[1])
    }

    fn stop(&mut self) {
        self.0.stdin.take();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
        let _ = self.0.wait();
    }
}

pub(super) fn run_batch(
    request: &PlotRequest,
    directory: &Path,
    count: u32,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    masks: Vec<Placement>,
    mut report: impl FnMut(u32, &Path, &PlotInfo) -> io::Result<()>,
) -> io::Result<()> {
    thread::scope(|scope| {
        let (send, results) = mpsc::channel();
        let mut children = Vec::new();
        for (index, cpus) in masks.iter().enumerate() {
            check_cancelled(cancelled)?;
            let mut child = Process(Worker::launch(request, directory, limits, cpus)?);
            let output = child
                .0
                .stdout
                .take()
                .ok_or_else(|| Error::other("missing worker output"))?;
            children.push(child);
            let send = send.clone();
            thread::Builder::new().spawn_scoped(scope, move || {
                for line in BufReader::new(output).lines() {
                    if send.send((index, Some(line))).is_err() {
                        return;
                    }
                }
                // A worker exiting successfully with an outstanding job is
                // still a failure. Other live workers may already be idle.
                let _ = send.send((index, None));
            })?;
        }
        drop(send);
        let mut issued = children.len() as u32;
        let mut completed = 0;
        for child in &mut children {
            check_cancelled(cancelled)?;
            child.start()?;
        }
        let mut failure = None;
        loop {
            if failure.is_none() {
                failure = check_cancelled(cancelled).err();
            }
            if failure.is_some() || completed == count {
                for child in &mut children {
                    child.stop();
                }
            }
            let (index, result) = match results.recv_timeout(Duration::from_millis(50)) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let Some(result) = result else {
                let child = &mut children[index];
                child.stop();
                let status = child.0.wait()?;
                if !status.success() || completed < count {
                    failure.get_or_insert_with(|| {
                        Error::other(format!(
                            "CPU worker {index} stopped after {completed}/{count} plots ({status})"
                        ))
                    });
                }
                continue;
            };
            let result = result.and_then(|line| {
                let id: [u8; 32] = bytes(&line)?;
                let path = directory.join(format!("{}.gplot", hex::encode(id)));
                let info = crate::inspect(&path)?;
                if info.plot_id != id {
                    return Err(Error::other("unexpected CPU batch plot identity"));
                }
                completed += 1;
                report(completed, &path, &info)?;
                if issued < count && failure.is_none() {
                    check_cancelled(cancelled)?;
                    children[index].start()?;
                    issued += 1;
                }
                Ok(())
            });
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        if completed != count {
            return Err(Error::other(
                "CPU batch stopped before all plots were published",
            ));
        }
        Ok(())
    })
}
