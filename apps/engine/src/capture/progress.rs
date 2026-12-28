use std::{
    collections::VecDeque,
    io::{BufRead, BufReader},
    process::ChildStderr,
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};
#[derive(Default)]
pub(in crate::capture) struct Progress {
    #[cfg(windows)]
    pub backend: Option<&'static str>,
    pub source_ready: bool,
    pub encoder_ready: bool,
    pub frames: u64,
    pub dropped: u64,
    pub duplicated: u64,
    pub time: f64,
    pub updated: Option<Instant>,
    log: VecDeque<String>,
}

impl Progress {
    pub fn watch(stderr: ChildStderr) -> Arc<Mutex<Self>> {
        let progress = Arc::new(Mutex::new(Self::default()));
        let reader = BufReader::new(stderr);
        let stats = progress.clone();
        thread::spawn(move || {
            for line in reader.lines().map_while(Result::ok) {
                stats.lock().unwrap().record(line);
            }
        });

        progress
    }
    pub fn record(&mut self, line: String) {
        match line.split_once('=') {
            #[cfg(windows)]
            Some(("capture_backend", "dxgi")) => self.backend = Some("dxgi"),
            #[cfg(windows)]
            Some(("capture_backend", "wgc")) => self.backend = Some("wgc"),
            Some(("source_ready", "1")) => self.source_ready = true,
            Some(("encoder_ready", "1")) => self.encoder_ready = true,
            Some(("frame", v)) => self.frames = v.parse().unwrap_or(self.frames),
            Some(("drop_frames", v)) => self.dropped = v.parse().unwrap_or(self.dropped),
            Some(("dup_frames", v)) => self.duplicated = v.parse().unwrap_or(self.duplicated),
            Some(("out_time_us", v)) => {
                if let Ok(us) = v.parse::<i64>() {
                    self.time = (us.max(0) as f64) / 1e6;
                    self.updated = Some(Instant::now());
                }
            }
            _ if line.starts_with('[') || !line.contains('=') => {
                if self.log.len() == 12 {
                    self.log.pop_front();
                }
                self.log.push_back(line);
            }
            _ => {}
        }
    }
    pub fn position(&self, interval: f64) -> f64 {
        self.time
            + self
                .updated
                .map_or(0.0, |t| t.elapsed().as_secs_f64().min(interval))
    }
    pub fn message(&self) -> String {
        self.log.iter().cloned().collect::<Vec<_>>().join(" ")
    }
}
