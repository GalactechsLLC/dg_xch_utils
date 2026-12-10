use bus::{Bus, BusReader};
#[cfg(feature = "color")]
use colored::*;
use log::{Level, Log, Metadata, Record, SetLoggerError};
use parking_lot::{Mutex, RwLock};
use serde::de::Error as SerdeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;
use time::{OffsetDateTime, format_description::FormatItem, macros::format_description};

const TIMESTAMP_FORMAT_LOCAL: &[FormatItem] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:3]");
const TIMESTAMP_FORMAT_OFFSET: &[FormatItem] = format_description!(
    "[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:3][offset_hour sign:mandatory]:[offset_minute]"
);
const TIMESTAMP_FORMAT_UTC: &[FormatItem] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:3]Z");
const TIMESTAMP_FORMAT_SIMPLE: &[FormatItem] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:2]");
const BUFFER_SIZE: usize = 1024;

pub enum TimestampFormat {
    Local,
    Offset,
    UTC,
    Simple,
    Relative,
}

pub struct DruidGardenLogger {
    pub use_colors: bool,
    pub show_thread: bool,
    pub show_timestamp: bool,
    pub show_level: bool,
    pub show_target: bool,
    pub current_level: Level,
    pub timestamp_format: TimestampFormat,
    pub target_levels: Vec<(String, Level)>,
    pub start_instant: Instant,
    pub printed_error: AtomicBool,
    pub buffer: Arc<RwLock<VecDeque<LogEvent>>>,
    pub buffer_thread: Arc<JoinHandle<()>>,
    pub bus: Mutex<Bus<LogEvent>>,
}

pub struct DruidGardenLoggerBuilder {
    use_colors: bool,
    show_thread: bool,
    show_timestamp: bool,
    show_level: bool,
    show_target: bool,
    current_level: Level,
    timestamp_format: TimestampFormat,
    target_levels: Vec<(String, Level)>,
}

impl Default for DruidGardenLoggerBuilder {
    fn default() -> Self {
        Self {
            use_colors: true,
            show_thread: false,
            show_timestamp: true,
            show_level: true,
            show_target: true,
            timestamp_format: TimestampFormat::Local,
            current_level: Level::Debug,
            target_levels: vec![],
        }
    }
}

impl DruidGardenLoggerBuilder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn use_colors(mut self, use_colors: bool) -> Self {
        self.use_colors = use_colors;
        self
    }
    pub fn show_thread(mut self, show_thread: bool) -> Self {
        self.show_thread = show_thread;
        self
    }
    pub fn show_timestamp(mut self, show_timestamp: bool) -> Self {
        self.show_timestamp = show_timestamp;
        self
    }
    pub fn show_level(mut self, show_level: bool) -> Self {
        self.show_level = show_level;
        self
    }
    pub fn show_target(mut self, show_target: bool) -> Self {
        self.show_target = show_target;
        self
    }
    pub fn timestamp_format(mut self, timestamp_format: TimestampFormat) -> Self {
        self.timestamp_format = timestamp_format;
        self
    }
    pub fn current_level(mut self, current_level: Level) -> Self {
        self.current_level = current_level;
        self
    }
    pub fn with_target_level(mut self, target: &str, current_level: Level) -> Self {
        self.target_levels.push((target.to_string(), current_level));
        self
    }
    pub fn build(mut self) -> DruidGardenLogger {
        self.target_levels.sort_by(|a, b| a.0.cmp(&b.0));
        let mut bus = Bus::new(BUFFER_SIZE);
        let buffer = Arc::new(RwLock::new(VecDeque::new()));
        let thread_buffer_ref = buffer.clone();
        let thread_buffer_rx = bus.add_rx();
        let background_run = Arc::new(AtomicBool::new(true));
        let thread_run = background_run.clone();
        ctrlc::set_handler(move || {
            eprintln!("Termination signal received.");
            thread_run.store(false, Ordering::SeqCst);
        })
        .expect("failed to set Ctrl-C handler");
        DruidGardenLogger {
            use_colors: self.use_colors,
            show_thread: self.show_thread,
            show_timestamp: self.show_timestamp,
            show_level: self.show_level,
            show_target: self.show_target,
            current_level: self.current_level,
            timestamp_format: self.timestamp_format,
            target_levels: self.target_levels,
            start_instant: Instant::now(),
            printed_error: AtomicBool::new(false),
            buffer,
            buffer_thread: Arc::new(std::thread::spawn(move || {
                let mut err_count = 0;
                let mut thread_buffer_rx = thread_buffer_rx;
                let run = background_run;
                loop {
                    if !run.load(Ordering::SeqCst) {
                        break;
                    }
                    match thread_buffer_rx.recv() {
                        Ok(v) => {
                            err_count = 0;
                            let mut lock = thread_buffer_ref.write();
                            push_buffer_event(&mut lock, v);
                        }
                        Err(e) => {
                            err_count += 1;
                            if err_count > 5 {
                                eprintln!("Failed to receive buffer too many times: {e:?}");
                                break;
                            }
                        }
                    }
                }
            })),
            bus: Mutex::new(bus),
        }
    }
    pub fn init(self) -> Result<Arc<DruidGardenLogger>, SetLoggerError> {
        self.build().init()
    }
}

impl DruidGardenLogger {
    pub fn build() -> DruidGardenLoggerBuilder {
        DruidGardenLoggerBuilder::new()
    }
    pub fn init(self) -> Result<Arc<Self>, SetLoggerError> {
        let logger = Arc::new(self);
        // SAFETY: We call `Arc::into_raw(logger.clone())` to create a raw pointer from a cloned Arc.
        // 1. The clone bumps the strong count so that the inner value remains allocated even after converting
        //    the clone to a raw pointer.
        // 2. We then dereference this raw pointer to obtain a &'static reference. This is valid because the
        //    original `logger` is still live and maintained by its Arc, ensuring the data will not be dropped.
        // 3. We intentionally leak the cloned Arc (never converting it back), which is acceptable here since
        //    the global logger is meant to live for the entire duration of the program.
        // Thus, the resulting &'static reference is safe to use with `log::set_logger`.
        let static_logger: &'static Self = unsafe { &*Arc::into_raw(logger.clone()) };
        log::set_logger(static_logger).map(|_| {
            log::set_max_level(logger.current_level.to_level_filter());
            logger
        })
    }
    pub fn subscribe(&self) -> BusReader<LogEvent> {
        self.bus.lock().add_rx()
    }
}

fn push_buffer_event(buffer: &mut VecDeque<LogEvent>, event: LogEvent) {
    // Evict before inserting so a full history does not double its allocation.
    while buffer.len() >= BUFFER_SIZE {
        buffer.pop_front();
    }
    buffer.push_back(event);
}

fn serialize_level<S>(level: &Level, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(match level {
        Level::Error => "error",
        Level::Warn => "warn",
        Level::Info => "info",
        Level::Debug => "debug",
        Level::Trace => "trace",
    })
}

fn deserialize_level<'de, D>(deserializer: D) -> Result<Level, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    match s.to_lowercase().as_str() {
        "error" => Ok(Level::Error),
        "warn" | "warning" => Ok(Level::Warn),
        "info" => Ok(Level::Info),
        "debug" => Ok(Level::Debug),
        "trace" => Ok(Level::Trace),
        _ => Err(D::Error::custom(format!("Unknown log level: {s}"))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEvent {
    #[serde(
        serialize_with = "serialize_level",
        deserialize_with = "deserialize_level"
    )]
    pub level: Level,
    pub target: String,
    pub message: String,
    pub timestamp: OffsetDateTime,
}

impl Log for DruidGardenLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        match self
            .target_levels
            .iter()
            .find(|(pattern, _)| metadata.target().starts_with(pattern))
        {
            Some((_, level)) => metadata.level().to_level_filter() <= level.to_level_filter(),
            None => metadata.level().to_level_filter() <= self.current_level.to_level_filter(),
        }
    }

    fn log(&self, record: &Record) {
        let log_event = LogEvent {
            level: record.level(),
            target: if record.target().is_empty() {
                record.module_path().unwrap_or_default()
            } else {
                record.target()
            }
            .to_string(),
            message: record.args().to_string(),
            timestamp: match self.timestamp_format {
                TimestampFormat::Local | TimestampFormat::Offset => {
                    match OffsetDateTime::now_local() {
                        Ok(local) => local,
                        Err(_) => {
                            if !self.printed_error.load(Ordering::SeqCst) {
                                self.printed_error.store(true, Ordering::SeqCst);
                                let timestamp_error =
                                    "Failed to detect Local Offset, Defaulting to UTC";
                                #[cfg(feature = "color")]
                                let timestamp_error = timestamp_error.yellow().to_string();
                                println!("{timestamp_error}")
                            }
                            OffsetDateTime::now_utc()
                        }
                    }
                }
                _ => OffsetDateTime::now_utc(),
            },
        };
        if self.enabled(record.metadata()) {
            let timestamp = if self.show_timestamp {
                match self.timestamp_format {
                    TimestampFormat::Offset => log_event
                        .timestamp
                        .format(&TIMESTAMP_FORMAT_OFFSET)
                        .expect("Expected TIMESTAMP_FORMAT_OFFSET to be valid"),
                    TimestampFormat::Local => log_event
                        .timestamp
                        .format(&TIMESTAMP_FORMAT_LOCAL)
                        .expect("Expected TIMESTAMP_FORMAT_LOCAL to be valid"),
                    TimestampFormat::UTC => log_event
                        .timestamp
                        .format(&TIMESTAMP_FORMAT_UTC)
                        .expect("Expected TIMESTAMP_FORMAT_UTC to be valid"),
                    TimestampFormat::Simple => log_event
                        .timestamp
                        .format(&TIMESTAMP_FORMAT_SIMPLE)
                        .expect("Expected TIMESTAMP_FORMAT_SIMPLE to be valid"),
                    TimestampFormat::Relative => {
                        let duration = Instant::now().duration_since(self.start_instant);
                        let total_seconds = duration.as_secs();
                        let hours = total_seconds / 3600;
                        let minutes = (total_seconds % 3600) / 60;
                        let seconds = total_seconds % 60;
                        let millis = duration.subsec_millis();
                        format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03} ")
                    }
                }
            } else {
                String::new()
            };
            let level_str = match log_event.level {
                Level::Error => "ERROR",
                Level::Warn => "WARN ",
                Level::Info => "INFO ",
                Level::Debug => "DEBUG",
                Level::Trace => "TRACE",
            };
            let level_prefix = Cow::Borrowed(level_str);
            #[cfg(feature = "color")]
            let level_prefix: Cow<'_, str> = if self.use_colors {
                match record.level() {
                    Level::Error => level_str.red().to_string(),
                    Level::Warn => level_str.yellow().to_string(),
                    Level::Info => level_str.cyan().to_string(),
                    Level::Debug => level_str.purple().to_string(),
                    Level::Trace => level_str.magenta().to_string(),
                }
                .into()
            } else {
                level_prefix
            };
            let target_module = if self.show_target {
                &log_event.target
            } else {
                ""
            };
            let thread = if self.show_thread {
                let cur = std::thread::current();
                match cur.name() {
                    Some(name) => format!("({name}) "),
                    None => format!("({:?}) ", cur.id()),
                }
            } else {
                String::new()
            };
            println!(
                "{} {}{}[{}] {}",
                timestamp,
                level_prefix,
                thread,
                target_module,
                record.args()
            );
        }
        if let Err(e) = self.bus.lock().try_broadcast(log_event) {
            eprintln!("Failed to Send Log Event to Buffer: {e:?}")
        }
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::TryRecvError;

    fn logger(bus_capacity: usize) -> DruidGardenLogger {
        DruidGardenLogger {
            use_colors: false,
            show_thread: false,
            show_timestamp: false,
            show_level: true,
            show_target: true,
            current_level: Level::Error,
            timestamp_format: TimestampFormat::UTC,
            target_levels: Vec::new(),
            start_instant: Instant::now(),
            printed_error: AtomicBool::new(false),
            buffer: Arc::new(RwLock::new(VecDeque::new())),
            // No process-wide logger or Ctrl-C handler is installed by these tests.
            buffer_thread: Arc::new(std::thread::spawn(|| {})),
            bus: Mutex::new(Bus::new(bus_capacity)),
        }
    }

    fn event(message: String) -> LogEvent {
        LogEvent {
            level: Level::Info,
            target: "test".to_owned(),
            message,
            timestamp: OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn first_matching_target_prefix_controls_console_filtering() {
        let mut logger = logger(1);
        logger.target_levels = vec![
            ("app".to_owned(), Level::Warn),
            ("app".to_owned(), Level::Trace),
            ("app::detail".to_owned(), Level::Trace),
        ];
        let enabled = |target, level| {
            logger.enabled(&Metadata::builder().target(target).level(level).build())
        };
        assert!(enabled("app::detail", Level::Warn));
        assert!(!enabled("app::detail", Level::Info));
        assert!(enabled("application", Level::Warn));
        assert!(!enabled("other", Level::Warn));
        assert!(enabled("other", Level::Error));
    }

    #[test]
    fn filtered_records_still_reach_all_subscribers_with_module_fallback() {
        let logger = logger(1);
        let mut first = logger.subscribe();
        let mut second = logger.subscribe();
        let record = Record::builder()
            .level(Level::Info)
            .target("")
            .module_path(Some("app::module"))
            .args(format_args!("message 42"))
            .build();
        assert!(!logger.enabled(record.metadata()));
        logger.log(&record);
        for reader in [&mut first, &mut second] {
            let event = reader.try_recv().unwrap();
            assert_eq!(event.level, Level::Info);
            assert_eq!(event.target, "app::module");
            assert_eq!(event.message, "message 42");
            assert_eq!(event.timestamp.offset(), time::UtcOffset::UTC);
            assert!(matches!(reader.try_recv(), Err(TryRecvError::Empty)));
        }
    }

    #[test]
    fn a_full_bus_drops_the_new_event_for_every_subscriber() {
        let logger = logger(1);
        let mut fast = logger.subscribe();
        let mut slow = logger.subscribe();
        let log_message = |message| {
            logger.log(
                &Record::builder()
                    .level(Level::Info)
                    .target("test")
                    .args(format_args!("{message}"))
                    .build(),
            );
        };
        log_message("first");
        assert_eq!(fast.try_recv().unwrap().message, "first");
        log_message("dropped");
        assert_eq!(slow.try_recv().unwrap().message, "first");
        assert!(matches!(fast.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(slow.try_recv(), Err(TryRecvError::Empty)));
        log_message("after drain");
        assert_eq!(fast.try_recv().unwrap().message, "after drain");
        assert_eq!(slow.try_recv().unwrap().message, "after drain");
    }

    #[test]
    fn history_keeps_the_newest_events_without_growing_when_full() {
        let mut buffer = VecDeque::new();
        for index in 0..BUFFER_SIZE {
            push_buffer_event(&mut buffer, event(index.to_string()));
        }
        let capacity = buffer.capacity();
        for index in BUFFER_SIZE..BUFFER_SIZE * 3 {
            push_buffer_event(&mut buffer, event(index.to_string()));
        }
        assert_eq!(buffer.capacity(), capacity);
        assert_eq!(buffer.len(), BUFFER_SIZE);
        for (index, event) in buffer.iter().enumerate() {
            assert_eq!(event.message, (BUFFER_SIZE * 2 + index).to_string());
        }
    }

    #[test]
    fn history_trims_an_externally_expanded_buffer() {
        let mut buffer: VecDeque<_> = (0..BUFFER_SIZE + 10)
            .map(|index| event(index.to_string()))
            .collect();
        push_buffer_event(&mut buffer, event("newest".to_owned()));
        assert_eq!(buffer.len(), BUFFER_SIZE);
        assert_eq!(buffer.front().unwrap().message, "11");
        assert_eq!(buffer.back().unwrap().message, "newest");
    }
}
