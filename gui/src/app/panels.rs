//! The plotting run, destination, review, hardware, farm map and tour views.

use super::*;
use crate::backend::AccountView;
use crate::plotting::{
    Advice, Gpu, Hardware, Pace, PaceBook, PlotRun, PlotStage, Review, ReviewRequest, SizeSource,
    Volume, advise, advise_known, format_bytes, format_duration, plots_that_fit, progress,
    recommend, volume_for,
};
use std::time::{Duration, Instant};

pub(super) struct TourStep {
    pub page: Page,
    pub title: &'static str,
    pub body: &'static str,
}

pub(super) const TOUR: [TourStep; 7] = [
    TourStep {
        page: Page::Overview,
        title: "A look around, with example data",
        body: "These are the real screens filled with an example farm. Nothing you click is sent anywhere, and you need no wallet or keys.",
    },
    TourStep {
        page: Page::Hardware,
        title: "See what this machine can run",
        body: "Hardware lists the processors, memory and graphics cards found, and suggests plotting settings that fit them.",
    },
    TourStep {
        page: Page::Plots,
        title: "Choose where plots go",
        body: "Pick a drive from the list. Each one shows its free space and how many plots fit, so you never fill a drive by accident.",
    },
    TourStep {
        page: Page::Plots,
        title: "Review before anything is written",
        body: "Queueing opens a review: the room on the drive, the memory needed and how long the batch should take. Nothing starts until you confirm.",
    },
    TourStep {
        page: Page::Plots,
        title: "Follow a run",
        body: "A run shows how many plots are on disk, the measured pace, the time remaining and which step the current plot is in.",
    },
    TourStep {
        page: Page::Plots,
        title: "When something goes wrong",
        body: "A stopped job says what happened and the next safe thing to do, with the exact message one click away.",
    },
    TourStep {
        page: Page::Farm,
        title: "Your farm at a glance",
        body: "The farm map shows your drives, the farmer and the node it follows. Click a part to open it. That is the tour.",
    },
];

fn demo_volume(mount: &str, source: &str, total_tib: u64, free_gib: u64) -> Volume {
    Volume {
        mount: PathBuf::from(mount),
        source: source.into(),
        filesystem: "ext4".into(),
        total: total_tib << 40,
        free: free_gib << 30,
    }
}

/// The example farm the tour shows. `step` picks the moment: a healthy run, or one that stopped.
pub(super) fn demo_state(settings: &Settings, step: usize) -> State {
    let now = Instant::now();
    let key = PaceBook::key(28, 2, true);
    let mut pace = PaceBook::default();
    pace.kinds.insert(
        key.clone(),
        Pace {
            seconds_per_plot: 4.3,
            bytes_per_plot: crate::plotting::K28_STRENGTH2_BYTES,
            plots: 212,
        },
    );
    let failed = TOUR
        .get(step)
        .is_some_and(|step| step.title.contains("wrong"));
    // The steps about choosing a drive show the form, so no run is in the way there.
    let running = TOUR
        .get(step)
        .is_some_and(|step| !step.title.contains("Choose") && !step.title.contains("Review"));
    let started = now.checked_sub(Duration::from_secs(912)).unwrap_or(now);
    let last = now.checked_sub(Duration::from_secs(2)).unwrap_or(now);
    let mut run = PlotRun::new(key, started);
    run.completed = 212;
    run.last_event = last;
    run.last_completion = Some(last);
    run.stage = PlotStage::Plotting;
    if failed {
        run.failed = 1;
        run.stage = PlotStage::Stopped;
        run.finished = Some(last);
        run.last_error = Some(
            "native Rust CUDA #0 Example GPU: GPU job stopped: No space left on device (os error 28)"
                .into(),
        );
    }
    let volumes = vec![
        demo_volume("/mnt/garden-1", "/dev/sda1", 16, 9_480),
        demo_volume(
            "/mnt/garden-2",
            "/dev/sdb1",
            16,
            if failed { 0 } else { 1_240 },
        ),
        demo_volume("/mnt/garden-3", "/dev/sdc1", 8, 310),
        demo_volume("/", "/dev/nvme0n1p2", 1, 420),
    ];
    let inventory = (0..2_400u32)
        .map(|plot| {
            (
                PathBuf::from(format!(
                    "/mnt/garden-{}/plot-k28-example-{plot:05}.gplot",
                    1 + plot % 3
                )),
                "PoS2 · k28 · strength 2 · 1002832556 bytes".to_string(),
            )
        })
        .collect();
    let mut node = dg_xch_core::blockchain::blockchain_state::BlockchainState::default();
    node.sync.synced = true;
    node.peak = Some(dg_xch_core::blockchain::block_record::BlockRecord {
        header_hash: Default::default(),
        prev_hash: Default::default(),
        height: 9_779_380,
        weight: 1,
        total_iters: 1,
        signage_point_index: 0,
        challenge_vdf_output:
            dg_xch_core::blockchain::class_group_element::ClassgroupElement::get_default_element(),
        infused_challenge_vdf_output: None,
        reward_infusion_new_challenge: Default::default(),
        challenge_block_info_hash: Default::default(),
        sub_slot_iters: 1,
        pool_puzzle_hash: Default::default(),
        farmer_puzzle_hash: Default::default(),
        required_iters: 1,
        deficit: 0,
        overflow: false,
        prev_transaction_block_height: 0,
        timestamp: None,
        prev_transaction_block_hash: None,
        fees: None,
        reward_claims_incorporated: None,
        finished_challenge_slot_hashes: None,
        finished_infused_challenge_slot_hashes: None,
        finished_reward_slot_hashes: None,
        sub_epoch_summary_included: None,
    });
    node.genesis_challenge_initialized = true;
    node.space = 21u128 << 60;
    node.difficulty = 11_520;
    let account = AccountView {
        account: dg_xch_wallet::accounts::Account {
            version: 1,
            id: "example".into(),
            name: "Example wallet".into(),
            network: settings.network.clone(),
            salt: [0; 16],
            nonce: [0; 24],
            encrypted_key: Vec::new(),
        },
        unlocked: true,
        snapshot: Some(dg_xch_wallet::accounts::WalletSnapshot {
            synced: true,
            confirmed: 3_750_000_000_000,
            spendable: 3_750_000_000_000,
            height: Some(9_779_380),
            ..Default::default()
        }),
        error: None,
        updated: Some(now),
    };
    State {
        chain_profile: None,
        settings: None,
        accounts: vec![account],
        node: Some(node),
        node_updated: Some(now),
        farmer_running: true,
        farmer_stats: "Signage point: 41\nLast point: 3 seconds ago\nPlots loaded: 0 classic PoS1, 2400 PoS2".into(),
        plot_job: running.then(|| if failed {
            "native Rust CUDA #0 Example GPU: GPU job stopped: No space left on device (os error 28)".into()
        } else {
            "Running native Rust CUDA #0 Example GPU".into()
        }),
        plot_active: running && !failed,
        plot_queued: if failed || !running { 0 } else { 187 },
        plot_history: vec![
            "native Rust CUDA #0 Example GPU: complete: /mnt/garden-2/plot-k28-example.gplot (1002832556 bytes)".into(),
        ],
        plot_run: running.then_some(run),
        pace,
        volumes,
        hardware: Some(Hardware {
            cpu_threads: 32,
            ram_total: Some(64 << 30),
            ram_available: Some(41 << 30),
            gpus: vec![Gpu {
                backend: "CUDA",
                ordinal: 0,
                name: "Example GPU (16 GiB)".into(),
                vendor: 0x10de,
            }],
            notes: Vec::new(),
        }),
        memory_history: (0..150u64)
            .map(|sample| (41 << 30) + (((sample * 7) % 23) << 26) - ((sample / 50) << 29))
            .collect(),
        inventory,
        ..State::default()
    }
}

fn advice_box(ui: &mut Ui, advice: &Advice, detail: Option<&str>) {
    alert_frame(ui, true, |ui| {
        ui.vertical(|ui| {
            ui.strong(&advice.condition);
            ui.label(format!("Next: {}", advice.action));
            if let Some(detail) = detail {
                egui::CollapsingHeader::new("Exact message")
                    .id_salt(("advice_detail", detail))
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(detail).monospace()).wrap());
                    });
            }
        });
    });
}

/// The specific next step for a failed action, when the failure is one we recognise.
pub(super) fn notice_advice(ui: &mut Ui, detail: &str) {
    if let Some(advice) = advise_known(detail) {
        ui.label(format!("Next: {}", advice.action));
    }
}

fn space_bar(ui: &mut Ui, used_fraction: f32, width: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 8.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 4.0, ui.visuals().faint_bg_color);
    let mut filled = rect;
    filled.set_width(rect.width() * used_fraction.clamp(0.0, 1.0));
    ui.painter().rect_filled(
        filled,
        4.0,
        if used_fraction > 0.95 {
            ui.visuals().warn_fg_color
        } else {
            crate::theme::GREEN
        },
    );
}

fn used_fraction(volume: &Volume) -> f32 {
    if volume.total == 0 {
        0.0
    } else {
        1.0 - volume.free as f32 / volume.total as f32
    }
}

impl Desktop {
    /// Send a command to the backend, unless the tour is showing example data.
    pub(super) fn send(&self, command: Command) {
        send(&self.backend, self.tour, command);
    }

    pub(super) fn start_tour(&mut self) {
        self.tour = Some(0);
        self.page = TOUR[0].page;
        self.plot_review = None;
        // The example farm's drive and batch, put back when the tour ends.
        self.plot_output = "/mnt/garden-1".into();
        self.plot_count = 100;
        self.plot_gpu = true;
        self.message.clear();
    }

    pub(super) fn tour_go(&mut self, step: usize, state: &State) {
        self.tour = Some(step);
        self.page = TOUR[step].page;
        self.plot_review = TOUR[step]
            .title
            .starts_with("Review")
            .then(|| self.review(state));
    }

    pub(super) fn tour_banner(&mut self, ui: &mut Ui, state: &State) {
        let Some(step) = self.tour else {
            return;
        };
        let (mut back, mut next, mut end) = (false, false, false);
        egui::Frame::new()
            .fill(ui.visuals().selection.bg_fill.gamma_multiply(0.35))
            .stroke(egui::Stroke::new(1.5, crate::theme::GREEN))
            .corner_radius(10)
            .inner_margin(14)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        crate::theme::GREEN,
                        format!("Tour · {} of {}", step + 1, TOUR.len()),
                    );
                    ui.strong(TOUR[step].title);
                });
                ui.label(TOUR[step].body);
                ui.horizontal(|ui| {
                    back = ui
                        .add_enabled(step > 0, egui::Button::new("Back"))
                        .clicked();
                    if step + 1 < TOUR.len() {
                        next = primary_button(ui, "Next").clicked();
                        end = ui.button("End tour").clicked();
                    } else {
                        end = primary_button(ui, "Finish").clicked();
                    }
                    ui.weak("Example data. Nothing here is sent.");
                });
            });
        ui.add_space(12.0);
        let keys = ui.input(|input| {
            (
                input.key_pressed(egui::Key::ArrowLeft),
                input.key_pressed(egui::Key::ArrowRight),
                input.key_pressed(egui::Key::Escape),
            )
        });
        self.tour_move(state, back || keys.0, next || keys.1, end || keys.2);
    }

    fn tour_move(&mut self, state: &State, back: bool, next: bool, end: bool) {
        let Some(step) = self.tour else {
            return;
        };
        if back && step > 0 {
            self.tour_go(step - 1, state);
        } else if next && step + 1 < TOUR.len() {
            self.tour_go(step + 1, state);
        } else if end {
            self.tour = None;
            self.tour_state = None;
            self.plot_review = None;
            self.page = Page::Overview;
            self.plot_output = self
                .settings
                .plot_directories
                .first()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            self.plot_count = 1;
            self.plot_gpu = false;
        }
    }

    fn memory_budget(&self) -> u64 {
        if self.cpu_batch() && self.auto_cpu_batch_memory {
            dg_xch_plotter::cpu::batch_limits(u32::from(self.plot_count)).memory_bytes
        } else {
            self.plot_memory_mib * 1024 * 1024
        }
    }

    /// What queueing the plots on the form would need, from the drive list as it stands.
    pub(super) fn review(&self, state: &State) -> Review {
        self.review_at(state, false)
    }

    /// `live` reads the destination's free space now instead of using the last background sample.
    fn review_at(&self, state: &State, live: bool) -> Review {
        let destination = PathBuf::from(self.plot_output.trim());
        let volume = volume_for(&destination, &state.volumes);
        // The tour's drives are not on this machine.
        let exists = if self.tour.is_some() {
            volume.is_some()
        } else {
            destination.is_dir()
        };
        Review::from_parts(
            &ReviewRequest {
                destination: &destination,
                count: u32::from(self.plot_count),
                k: self.plot_k,
                strength: self.plot_strength,
                gpu: self.plot_gpu,
                memory_budget: self.memory_budget(),
                memory_available: state.memory_history.last().copied(),
            },
            exists,
            (live && self.tour.is_none())
                .then(|| crate::plotting::space(&destination))
                .flatten()
                .or(volume.map(|volume| (volume.free, volume.total))),
            &state.pace,
        )
    }

    fn queue_plots(&mut self, state: &State, grouped: bool) {
        let requests = match self.plot_requests(grouped) {
            Ok(requests) => requests,
            Err(error) => return self.feedback(error, true),
        };
        if state.plot_queued + usize::from(self.plot_count) > 100 {
            return self.feedback(
                "The queue holds up to 100 waiting plots. Choose a smaller batch.",
                true,
            );
        }
        let memory_bytes = self.memory_budget();
        let jobs = requests
            .into_iter()
            .map(|request| Command::Plot {
                request,
                output: PathBuf::from(self.plot_output.trim()),
                limits: PlotLimits {
                    memory_bytes,
                    max_entries: usize::try_from(
                        (1u64 << self.plot_k) + (1u64 << self.plot_k) / 8 + 65_536,
                    )
                    .unwrap_or(usize::MAX),
                    max_work: self.plot_max_work,
                },
                gpu: self.plot_gpu,
            })
            .collect();
        self.send(Command::BatchPlots(jobs));
        if !grouped && let Some(next) = self.plot_index.checked_add(self.plot_count) {
            self.plot_index = next;
        }
    }

    /// Open the review for the plots on the form. Nothing is queued until it is confirmed.
    pub(super) fn open_review(&mut self, state: &State, grouped: bool) {
        match self.plot_requests(grouped) {
            Ok(_) => {
                self.review_note.clear();
                self.plot_review = Some(self.review(state));
            }
            Err(error) => self.feedback(error, true),
        }
    }

    pub(super) fn review_modal(&mut self, context: &egui::Context, state: &State) {
        let Some(review) = self.plot_review.clone() else {
            return;
        };
        let grouped = self.settings.constants().is_ok_and(|c| c.uses_chia_hf2());
        let (mut confirm, mut shrink, mut back) = (false, false, false);
        let (mut tour_back, mut tour_next) = (false, false);
        egui::Modal::new(egui::Id::unique("plot_review")).show(context, |ui| {
            ui.set_width((context.content_rect().width() - 64.0).clamp(280.0, 600.0));
            ui.heading("Review before plotting");
            ui.weak("Nothing is written until you confirm.");
            ui.add_space(10.0);
            if !self.review_note.is_empty() {
                ui.colored_label(ui.visuals().warn_fg_color, &self.review_note);
                ui.add_space(6.0);
            }
            compact_grid("plot_review_grid").show(ui, |ui| {
                ui.label("Plots");
                ui.strong(format!(
                    "{} × k{} strength {} on {}",
                    review.count,
                    self.plot_k,
                    self.plot_strength,
                    if self.plot_gpu { "GPU" } else { "CPU" }
                ));
                ui.end_row();
                ui.label("Destination");
                ui.add(egui::Label::new(review.destination.display().to_string()).wrap());
                ui.end_row();
                ui.label("Free space");
                ui.label(match (review.free, review.total) {
                    (Some(free), Some(total)) => {
                        format!("{} free of {}", format_bytes(free), format_bytes(total))
                    }
                    _ => "Not known".into(),
                });
                ui.end_row();
                ui.label("Size of one plot");
                ui.label(match review.per_plot {
                    Some((bytes, SizeSource::Measured)) => {
                        format!("{}, measured on this machine", format_bytes(bytes))
                    }
                    Some((bytes, SizeSource::Published)) => {
                        format!("about {}, the published size", format_bytes(bytes))
                    }
                    None => "Not measured yet".into(),
                });
                ui.end_row();
                ui.label("Room for");
                ui.label(match review.fits {
                    Some(fits) => format!(
                        "{} plots, keeping {} free",
                        format_count(fits),
                        format_bytes(crate::plotting::DESTINATION_RESERVE)
                    ),
                    None => "Not known".into(),
                });
                ui.end_row();
                ui.label("Memory budget");
                ui.label(match review.memory_available {
                    Some(available) => format!(
                        "{} of {} free RAM",
                        format_bytes(review.memory_budget),
                        format_bytes(available)
                    ),
                    None => format_bytes(review.memory_budget),
                });
                ui.end_row();
                ui.label("Expected time");
                ui.label(match (review.duration(), review.seconds_per_plot) {
                    (Some(duration), Some(seconds)) => format!(
                        "about {}, at {seconds:.1} s per plot in your last run",
                        format_duration(duration)
                    ),
                    _ => "Not measured yet. The first plot will measure it.".into(),
                });
                ui.end_row();
            });
            for problem in &review.problems {
                ui.add_space(8.0);
                alert_frame(ui, problem.blocking, |ui| {
                    ui.vertical(|ui| {
                        ui.strong(&problem.condition);
                        ui.label(format!("Next: {}", problem.action));
                    });
                });
            }
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                confirm = ui
                    .add_enabled(
                        !review.blocked(),
                        egui::Button::new(
                            RichText::new(format!("Queue {} plots", review.count))
                                .color(Color32::WHITE),
                        )
                        .fill(crate::theme::PRIMARY),
                    )
                    .on_disabled_hover_text("Deal with the item marked above first.")
                    .clicked();
                if let Some(fits) = review.fits
                    && fits > 0
                    && fits < u64::from(review.count)
                {
                    shrink = ui.button(format!("Queue the {fits} that fit")).clicked();
                }
                back = ui.button("Back").clicked();
            });
            if self.tour.is_some() {
                // The review covers the tour's own controls, so it carries them.
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(crate::theme::GREEN, "Tour");
                    ui.weak("This is an example. Nothing will be queued.");
                    tour_back = ui.button("Previous step").clicked();
                    tour_next = primary_button(ui, "Next step").clicked();
                });
            }
        });
        if tour_back || tour_next {
            self.tour_move(state, tour_back, tour_next, false);
        } else if back || (confirm && self.tour.is_some()) {
            self.plot_review = None;
        } else if shrink {
            if let Some(fits) = review.fits {
                self.plot_count = u16::try_from(fits).unwrap_or(u16::MAX).clamp(1, 100);
                self.plot_review = Some(self.review(state));
            }
        } else if confirm {
            // The drive may have changed while the review was open.
            let now = self.review_at(state, true);
            if review.still_holds(&now) {
                self.plot_review = None;
                self.queue_plots(state, grouped);
            } else {
                self.review_note =
                    "The destination changed while you were reviewing. Check the new figures."
                        .into();
                self.plot_review = Some(now);
            }
        }
    }

    /// The drives a plot could go to, with free space and how many plots fit.
    pub(super) fn destination_picker(&mut self, ui: &mut Ui, state: &State) {
        let per_plot = crate::plotting::expected_plot_bytes(
            self.plot_k,
            self.plot_strength,
            self.plot_gpu,
            &state.pace,
        );
        let typed = PathBuf::from(self.plot_output.trim());
        if let Some(volume) =
            volume_for(&typed, &state.volumes).filter(|_| !typed.as_os_str().is_empty())
        {
            ui.horizontal_wrapped(|ui| {
                space_bar(ui, used_fraction(volume), 120.0);
                ui.label(format!(
                    "{} free of {}",
                    format_bytes(volume.free),
                    format_bytes(volume.total)
                ));
                match per_plot {
                    Some((bytes, source)) => {
                        ui.strong(format!(
                            "Room for {} plots",
                            format_count(plots_that_fit(volume.free, bytes))
                        ))
                        .on_hover_text(match source {
                            SizeSource::Measured => "From the size of the last plot of this kind made here, keeping 1 GiB free.",
                            SizeSource::Published => "From the published size of this kind of plot, keeping 1 GiB free.",
                        });
                    }
                    None => {
                        ui.weak("Plot size not measured yet for this kind of plot.");
                    }
                }
            });
        } else if !typed.as_os_str().is_empty() && !state.volumes.is_empty() {
            ui.weak("Free space is not known for this path.");
        }
        if state.volumes.is_empty() {
            ui.weak("Type the folder for new plots. Drives are listed here where the system reports them.");
            return;
        }
        egui::CollapsingHeader::new(format!("Choose a drive ({})", state.volumes.len()))
            .id_salt("destination_drives")
            .default_open(self.plot_output.trim().is_empty())
            .open(self.tour.is_some().then_some(true))
            .show(ui, |ui| {
                ui.weak("Choosing a drive fills in its folder. You can add a subfolder by typing after it.");
                egui::ScrollArea::vertical()
                    .id_salt("destination_list")
                    .max_height(190.0)
                    .show(ui, |ui| {
                        for volume in &state.volumes {
                            // A configured plot folder on the drive is the natural target.
                            let target = self
                                .settings
                                .plot_directories
                                .iter()
                                .find(|directory| {
                                    volume_for(directory, &state.volumes) == Some(volume)
                                })
                                .cloned()
                                .unwrap_or_else(|| volume.mount.clone());
                            let selected = volume_for(&typed, &state.volumes) == Some(volume)
                                && !typed.as_os_str().is_empty();
                            ui.horizontal_wrapped(|ui| {
                                if selection_button(ui, &target.display().to_string(), selected)
                                    .on_hover_text(format!(
                                        "{} · {}",
                                        volume.source, volume.filesystem
                                    ))
                                    .clicked()
                                {
                                    self.plot_output = target.display().to_string();
                                }
                                space_bar(ui, used_fraction(volume), 70.0);
                                ui.label(format!("{} free", format_bytes(volume.free)));
                                if let Some((bytes, _)) = per_plot {
                                    ui.weak(format!(
                                        "· {} plots",
                                        format_count(plots_that_fit(volume.free, bytes))
                                    ));
                                }
                                if matches!(volume.filesystem.as_str(), "tmpfs" | "ramfs") {
                                    ui.weak("· in RAM");
                                }
                            });
                        }
                    });
            });
    }

    pub(super) fn saved_plots_banner(&mut self, ui: &mut Ui, state: &State) {
        if state.saved_jobs == 0 {
            return;
        }
        let (mut resume, mut discard) = (false, false);
        alert_frame(ui, false, |ui| {
            ui.vertical(|ui| {
                ui.strong(format!(
                    "{} plot{} waiting when the app last closed.",
                    state.saved_jobs,
                    if state.saved_jobs == 1 {
                        " was"
                    } else {
                        "s were"
                    }
                ));
                ui.label("Resume queues the saved plots again with the same keys, destination and limits.");
                ui.horizontal(|ui| {
                    resume = primary_button(ui, "Resume").clicked();
                    discard = ui
                        .button("Discard")
                        .on_hover_text("Forgets the saved queue. No plot file is removed.")
                        .clicked();
                });
            });
        });
        if resume {
            self.send(Command::ResumeSavedPlots);
        } else if discard {
            self.send(Command::DiscardSavedPlots);
        }
        ui.add_space(12.0);
    }

    /// The current or last run: how far it is, how fast, what step it is in and why it waits.
    pub(super) fn plot_progress(&mut self, ui: &mut Ui, state: &State) {
        let Some(run) = &state.plot_run else {
            ui.horizontal(|ui| {
                if state.plot_active {
                    ui.spinner();
                    ui.strong("Running");
                } else {
                    ui.strong("Ready");
                }
                ui.label(format!("{} queued", state.plot_queued));
            });
            return;
        };
        let outstanding =
            u32::try_from(state.plot_queued).unwrap_or(u32::MAX) + u32::from(state.plot_active);
        let now = Instant::now();
        let view = progress(run, outstanding, &state.pace, now);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("{:.0}%", view.fraction * 100.0))
                    .size(34.0)
                    .strong(),
            );
            ui.vertical(|ui| {
                ui.strong(if run.finished.is_some() {
                    if run.failed > 0 && run.completed == 0 {
                        "Run stopped"
                    } else if run.failed > 0 {
                        "Run ended with a stopped job"
                    } else if run.cancelled {
                        "Run cancelled"
                    } else {
                        "Run finished"
                    }
                } else {
                    "Plotting"
                });
                let mut counts = format!(
                    "{} of {} on disk",
                    format_count(run.completed),
                    format_count(view.total)
                );
                if run.failed > 0 {
                    counts.push_str(&format!(" · {} stopped", run.failed));
                }
                if state.plot_queued > 0 {
                    counts.push_str(&format!(" · {} queued", state.plot_queued));
                }
                ui.label(counts);
            });
        });
        let (track, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 10.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(track, 5.0, ui.visuals().extreme_bg_color);
        ui.painter().rect_stroke(
            track,
            5.0,
            ui.visuals().window_stroke,
            egui::StrokeKind::Inside,
        );
        let mut filled = track;
        filled.set_width(track.width() * view.fraction);
        ui.painter().rect_filled(filled, 5.0, crate::theme::GREEN);
        ui.horizontal_wrapped(|ui| {
            match view.seconds_per_plot {
                Some(seconds) => {
                    ui.label(format!("{seconds:.1} s per plot on disk"))
                        .on_hover_text("Wall time from one plot reaching the destination to the next, including checking and moving it.");
                    ui.weak(if view.measured_here {
                        "measured in this run"
                    } else {
                        "from your last run"
                    });
                }
                None => {
                    ui.weak("Pace not measured yet. The first plot on disk measures it.");
                }
            }
            ui.separator();
            match (view.remaining, run.finished) {
                (_, Some(finished)) => {
                    ui.label(format!(
                        "Took {}",
                        format_duration(finished.duration_since(run.started))
                    ));
                }
                (Some(remaining), None) => {
                    ui.label(format!("About {} remaining", format_duration(remaining)));
                }
                (None, None) => {
                    ui.weak("Time remaining not known yet");
                }
            }
            if run.finished.is_none() {
                ui.separator();
                ui.weak(format!(
                    "Running for {}",
                    format_duration(now.duration_since(run.started))
                ));
            }
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            let reached = PlotStage::PIPELINE
                .iter()
                .position(|stage| *stage == run.stage);
            for (index, stage) in PlotStage::PIPELINE.iter().enumerate() {
                let current = reached == Some(index) && run.finished.is_none();
                let passed = reached.is_some_and(|reached| index < reached)
                    || (run.stage == PlotStage::OnDisk && run.finished.is_some());
                let text = RichText::new(stage.label());
                let chip = egui::Frame::new()
                    .fill(if current {
                        crate::theme::PRIMARY
                    } else {
                        ui.visuals().faint_bg_color
                    })
                    .stroke(ui.visuals().window_stroke)
                    .corner_radius(12)
                    .inner_margin(egui::Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.label(if current {
                            text.color(Color32::WHITE).strong()
                        } else if passed {
                            text.color(crate::theme::GREEN)
                        } else {
                            text.weak()
                        });
                    });
                chip.response.on_hover_text(stage.explanation());
                if index + 1 < PlotStage::PIPELINE.len() {
                    // Drawn, because the interface font has no arrow glyph.
                    let (arrow, _) =
                        ui.allocate_exact_size(egui::vec2(18.0, 12.0), egui::Sense::hover());
                    let stroke = egui::Stroke::new(1.5, ui.visuals().weak_text_color());
                    let tip = arrow.right_center();
                    ui.painter()
                        .line_segment([arrow.left_center(), tip], stroke);
                    ui.painter()
                        .line_segment([tip - egui::vec2(5.0, 4.0), tip], stroke);
                    ui.painter()
                        .line_segment([tip - egui::vec2(5.0, -4.0), tip], stroke);
                }
            }
        });
        let waiting = run.waiting.clone().or_else(|| {
            (run.finished.is_none() && !state.plot_active && state.plot_queued > 0)
                .then(|| "starting the next plot".to_string())
        });
        if let Some(reason) = waiting {
            ui.add_space(6.0);
            ui.colored_label(ui.visuals().warn_fg_color, format!("Waiting: {reason}"));
        }
        if let Some(error) = &run.last_error {
            ui.add_space(8.0);
            advice_box(ui, &advise(error), Some(error));
        }
    }

    pub(super) fn hardware(&mut self, ui: &mut Ui, state: &State) {
        heading(
            ui,
            "Hardware",
            "What this machine has, and plotting settings that fit it.",
        );
        if !self.hardware_requested && state.hardware.is_none() {
            self.hardware_requested = true;
            self.send(Command::DetectHardware);
        }
        if ui
            .button("Detect again")
            .on_hover_text("Looks for graphics cards again. Takes a few seconds.")
            .clicked()
        {
            self.send(Command::DetectHardware);
        }
        ui.add_space(12.0);
        let Some(hardware) = &state.hardware else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Looking for processors, memory and graphics cards…");
            });
            return;
        };
        let bytes = |value: Option<u64>| value.map_or_else(|| "Not reported".into(), format_bytes);
        ui.columns(3, |columns| {
            card(
                &mut columns[0],
                "Processor threads",
                &hardware.cpu_threads.to_string(),
            );
            card(&mut columns[1], "Memory", &bytes(hardware.ram_total));
            card(
                &mut columns[2],
                "Memory free now",
                &bytes(hardware.ram_available),
            );
        });
        ui.add_space(16.0);
        section(ui, "Graphics cards", |ui| {
            if hardware.gpus.is_empty() {
                ui.label("None found. Plots will use the processor.");
            }
            for gpu in &hardware.gpus {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&gpu.name);
                    ui.weak(format!("{} device {}", gpu.backend, gpu.ordinal));
                });
            }
            for note in &hardware.notes {
                ui.weak(note);
            }
            if !hardware.gpus.is_empty() {
                ui.weak("Choose the backend and device number in Settings.");
            }
        });
        section(ui, "Suggested settings for k28 plots", |ui| {
            for suggestion in recommend(hardware) {
                ui.strong(suggestion.title);
                ui.label(suggestion.detail);
                ui.add_space(6.0);
            }
            if primary_button(ui, "Go to Plots").clicked() {
                self.page = Page::Plots;
            }
        });
        section(ui, "Free memory, last five minutes", |ui| {
            memory_chart(ui, &state.memory_history, hardware.ram_total);
        });
    }

    /// Drives, farmer and node as one picture. Each part opens its page.
    pub(super) fn farm_map(&mut self, ui: &mut Ui, state: &State) {
        const SHOWN: usize = 6;
        let mut drives: Vec<(&Volume, usize)> = state
            .volumes
            .iter()
            .map(|volume| {
                (
                    volume,
                    state
                        .inventory
                        .iter()
                        .filter(|(path, _)| volume_for(path, &state.volumes) == Some(volume))
                        .count(),
                )
            })
            .filter(|(volume, plots)| {
                *plots > 0
                    || self
                        .settings
                        .plot_directories
                        .iter()
                        .any(|directory| volume_for(directory, &state.volumes) == Some(*volume))
            })
            .collect();
        drives.sort_by_key(|drive| std::cmp::Reverse(drive.1));
        let hidden = drives.len().saturating_sub(SHOWN);
        drives.truncate(SHOWN);
        let rows = drives.len().max(1) as f32;
        let height = (rows * 66.0).max(150.0);
        let width = ui.available_width().min(1100.0);
        let (area, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
        let painter = ui.painter_at(area);
        let visuals = ui.visuals().clone();
        let column = (width - 80.0) / 3.0;
        let block = |left: f32, top: f32, tall: f32| {
            egui::Rect::from_min_size(
                egui::pos2(area.left() + left, area.top() + top),
                egui::vec2(column, tall),
            )
        };
        let farmer = block(column + 40.0, height / 2.0 - 40.0, 80.0);
        let node = block(2.0 * column + 80.0, height / 2.0 - 40.0, 80.0);
        let line = egui::Stroke::new(1.5, visuals.window_stroke.color);
        let live = egui::Stroke::new(2.0, crate::theme::GREEN);
        let node_ok = state.node.is_some() && !node_sample_stale(state, self.settings.poll_seconds);
        painter.line_segment(
            [farmer.right_center(), node.left_center()],
            if state.farmer_running && node_ok {
                live
            } else {
                line
            },
        );
        let mut open = None;
        let font = egui::TextStyle::Body.resolve(ui.style());
        let small = egui::TextStyle::Small.resolve(ui.style());
        let part = |rect: egui::Rect, id: &str, title: &str, detail: &str, good: bool| {
            let response = ui.interact(
                rect,
                ui.scope_id().with(("farm_map", id)),
                egui::Sense::click(),
            );
            painter.rect_filled(
                rect,
                10.0,
                if response.hovered() {
                    visuals.faint_bg_color
                } else {
                    visuals.window_fill
                },
            );
            painter.rect_stroke(
                rect,
                10.0,
                if good { live } else { line },
                egui::StrokeKind::Inside,
            );
            painter.text(
                rect.left_top() + egui::vec2(12.0, 9.0),
                egui::Align2::LEFT_TOP,
                title,
                font.clone(),
                visuals.strong_text_color(),
            );
            painter.text(
                rect.left_top() + egui::vec2(12.0, 29.0),
                egui::Align2::LEFT_TOP,
                detail,
                small.clone(),
                visuals.weak_text_color(),
            );
            response.clicked()
        };
        if drives.is_empty() {
            let empty = block(0.0, height / 2.0 - 40.0, 80.0);
            painter.line_segment([empty.right_center(), farmer.left_center()], line);
            if part(
                empty,
                "no_drives",
                "No plot drives yet",
                "Add plot folders in Settings",
                false,
            ) {
                open = Some(Page::Settings);
            }
        }
        for (row, (volume, plots)) in drives.iter().enumerate() {
            let rect = block(0.0, row as f32 * 66.0 + (height - rows * 66.0) / 2.0, 58.0);
            painter.line_segment(
                [rect.right_center(), farmer.left_center()],
                if state.farmer_running && *plots > 0 {
                    live
                } else {
                    line
                },
            );
            if part(
                rect,
                &volume.mount.display().to_string(),
                &volume.mount.display().to_string(),
                &format!(
                    "{} plots · {} free",
                    format_count(*plots),
                    format_bytes(volume.free)
                ),
                *plots > 0,
            ) {
                open = Some(Page::Plots);
            }
            let mut bar = egui::Rect::from_min_size(
                rect.left_bottom() + egui::vec2(12.0, -9.0),
                egui::vec2(rect.width() - 24.0, 3.0),
            );
            painter.rect_filled(bar, 1.5, visuals.faint_bg_color);
            bar.set_width(bar.width() * used_fraction(volume).clamp(0.0, 1.0));
            painter.rect_filled(bar, 1.5, crate::theme::GREEN);
        }
        if part(
            farmer,
            "farmer",
            "Farmer",
            if state.farmer_running {
                "Running · answering challenges"
            } else {
                "Stopped · start it below"
            },
            state.farmer_running,
        ) {
            open = Some(Page::Farm);
        }
        let node_detail = match &state.node {
            Some(node) if node_ok => match &node.peak {
                Some(peak) => format!(
                    "{} · height {}",
                    node_sync_label(node, false),
                    format_count(peak.height)
                ),
                None => node_sync_label(node, false).to_string(),
            },
            Some(_) => "Showing old data".into(),
            None => "Not connected".into(),
        };
        if part(node, "node", "Node", &node_detail, node_ok) {
            open = Some(Page::Node);
        }
        if hidden > 0 {
            ui.weak(format!(
                "{hidden} more drive{} not drawn. The plot inventory below lists every plot.",
                if hidden == 1 { "" } else { "s" }
            ));
        }
        egui::CollapsingHeader::new("How to read this map")
            .id_salt("farm_map_help")
            .show(ui, |ui| {
                ui.label("Drives hold your plots. The farmer reads them to answer challenges from the node, and the node follows the network.");
                ui.label("A green outline means that part is working. A green line means the two parts it joins are both working; lines show what depends on what, not network cables.");
                ui.label("Click a part to open its page. Up to six drives are drawn, the fullest in plots first.");
            });
        if let Some(page) = open {
            self.page = page;
        }
    }

    /// Ask before closing while plots or the farmer are running: both stop with the window.
    pub(super) fn close_guard(&mut self, context: &egui::Context, state: &State) {
        let plotting = state.plot_active || state.plot_queued > 0;
        // The tour shows sample data, but real work goes on behind it.
        let busy = plotting || state.farmer_running;
        if context.input(|input| input.viewport().close_requested()) && busy && !self.quit_confirmed
        {
            context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_prompt = true;
        }
        if !self.close_prompt {
            return;
        }
        let (mut background, mut quit, mut cancel) = (false, false, false);
        egui::Modal::new(egui::Id::unique("close_guard")).show(context, |ui| {
            ui.set_width((context.content_rect().width() - 64.0).clamp(280.0, 520.0));
            ui.heading("Work is still running");
            ui.add_space(8.0);
            if plotting {
                ui.label(format!(
                    "Plotting: {} plot{} not finished.",
                    state.plot_queued + usize::from(state.plot_active),
                    if state.plot_queued + usize::from(state.plot_active) == 1 { "" } else { "s" }
                ));
            }
            if state.farmer_running {
                ui.label("Farming: the farmer is answering challenges.");
            }
            ui.add_space(8.0);
            ui.label("This work runs inside the app and stops when it quits.");
            if plotting {
                ui.weak("If you quit, the plot in progress is abandoned and its unfinished file removed. Plots still waiting are saved and offered again next time. Finished plots are untouched.");
            }
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                background = primary_button(ui, "Keep running in the background")
                    .on_hover_text("Minimises the window. Plotting and farming carry on.")
                    .clicked();
                quit = ui.button("Stop and quit").clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if background {
            self.close_prompt = false;
            context.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        } else if quit {
            self.quit_confirmed = true;
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if cancel {
            self.close_prompt = false;
        }
    }
}

/// Free memory over time as a line. The values are also listed, for anyone who cannot read a chart.
fn memory_chart(ui: &mut Ui, samples: &[u64], total: Option<u64>) {
    if samples.len() < 2 {
        ui.weak("Collecting samples. The chart appears after a few seconds.");
        return;
    }
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().min(900.0), 110.0),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6.0, ui.visuals().faint_bg_color);
    let top = total
        .unwrap_or(0)
        .max(samples.iter().copied().max().unwrap_or(1))
        .max(1) as f32;
    let points: Vec<egui::Pos2> = samples
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            egui::pos2(
                rect.left()
                    + 6.0
                    + (rect.width() - 12.0) * index as f32 / (samples.len() - 1) as f32,
                rect.bottom() - 6.0 - (rect.height() - 12.0) * (*sample as f32 / top),
            )
        })
        .collect();
    painter.add(egui::Shape::line(
        points,
        egui::Stroke::new(2.0, crate::theme::GREEN),
    ));
    let (low, high, latest) = (
        samples.iter().copied().min().unwrap_or(0),
        samples.iter().copied().max().unwrap_or(0),
        samples.last().copied().unwrap_or(0),
    );
    ui.label(format!(
        "Now {} · lowest {} · highest {}",
        format_bytes(latest),
        format_bytes(low),
        format_bytes(high)
    ));
    ui.weak(match total {
        Some(total) => format!(
            "The top of the chart is all {} of memory.",
            format_bytes(total)
        ),
        None => "The top of the chart is the highest value seen.".into(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_farm_shows_a_run_in_progress_and_a_stopped_one() {
        let settings = Settings::default();
        let running = demo_state(&settings, 4);
        let run = running.plot_run.as_ref().unwrap();
        let view = progress(run, 188, &running.pace, Instant::now());
        assert_eq!((view.done, view.total), (212, 400));
        assert!(view.remaining.is_some());
        assert!(run.last_error.is_none());
        // every example plot sits on one of the example drives
        assert!(running.inventory.iter().all(|(path, _)| {
            volume_for(path, &running.volumes).is_some_and(|v| v.mount != std::path::Path::new("/"))
        }));

        let stopped_step = TOUR
            .iter()
            .position(|step| step.title.contains("wrong"))
            .unwrap();
        let stopped = demo_state(&settings, stopped_step);
        let run = stopped.plot_run.as_ref().unwrap();
        assert!(run.finished.is_some());
        assert!(
            advise(run.last_error.as_deref().unwrap())
                .condition
                .contains("full")
        );
        // the tour visits a page at every step and ends on the farm
        assert_eq!(TOUR.last().unwrap().page, Page::Farm);
    }
}
