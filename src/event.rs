use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender, unbounded};
use crossterm::event::{self, Event as CtEvent};

pub enum AppEvent {
    Input(CtEvent),
    FsChanged(Vec<PathBuf>),
    Tick,
    /// Nucleo has new match results ready; call search.tick().
    SearchUpdate,
    /// Background indexer finished walking the filesystem.
    IndexDone(u64),
    PreviewReady {
        generation: u64,
        path: PathBuf,
        lines: Vec<String>,
    },
    ContentSearchDone {
        generation: u64,
        matches: Vec<crate::search::SearchMatch>,
    },
    OperationProgress(crate::app::OperationProgress),
    OperationDone(crate::app::OperationResult),
}

pub struct EventLoop {
    pub rx: Receiver<AppEvent>,
    pub tx: Sender<AppEvent>,
    /// When set, the input thread stops touching stdin so a suspended child
    /// process (e.g. `$EDITOR`) has exclusive access to the terminal.
    input_paused: Arc<AtomicBool>,
    /// Set by the input thread once it has actually parked in the paused loop,
    /// so the main thread does not race stdin with the child process.
    input_is_paused: Arc<AtomicBool>,
}

impl EventLoop {
    pub fn new() -> Result<Self> {
        let (tx, rx) = unbounded();
        let input_paused = Arc::new(AtomicBool::new(false));
        let input_is_paused = Arc::new(AtomicBool::new(false));

        // Input thread.
        {
            let tx = tx.clone();
            let paused = input_paused.clone();
            let is_paused = input_is_paused.clone();
            thread::spawn(move || {
                loop {
                    if paused.load(Ordering::Acquire) {
                        is_paused.store(true, Ordering::Release);
                        // Don't poll or read while a child owns the terminal.
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    is_paused.store(false, Ordering::Release);
                    if let Ok(true) = event::poll(Duration::from_millis(50)) {
                        // Re-check after poll: poll doesn't consume input, so if
                        // we were just paused, skip the read and leave the byte
                        // in the buffer for the child process.
                        if paused.load(Ordering::Acquire) {
                            is_paused.store(true, Ordering::Release);
                            continue;
                        }
                        if let Ok(ev) = event::read()
                            && tx.send(AppEvent::Input(ev)).is_err()
                        {
                            break;
                        }
                    } else {
                        // idle tick so app can do periodic work if needed
                        if tx.send(AppEvent::Tick).is_err() {
                            break;
                        }
                    }
                }
            });
        }

        Ok(Self {
            rx,
            tx,
            input_paused,
            input_is_paused,
        })
    }

    /// Pause the input thread and wait until it has stopped polling stdin.
    pub fn pause_input(&self) {
        self.input_paused.store(true, Ordering::Release);
        while !self.input_is_paused.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Resume reading terminal input after a suspended child process exits.
    pub fn resume_input(&self) {
        self.input_paused.store(false, Ordering::Release);
    }
}
