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
    pub input_paused: Arc<AtomicBool>,
}

impl EventLoop {
    pub fn new() -> Result<Self> {
        let (tx, rx) = unbounded();
        let input_paused = Arc::new(AtomicBool::new(false));

        // Input thread.
        {
            let tx = tx.clone();
            let paused = input_paused.clone();
            thread::spawn(move || {
                loop {
                    if paused.load(Ordering::Relaxed) {
                        // Don't poll or read while a child owns the terminal.
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    if let Ok(true) = event::poll(Duration::from_millis(200)) {
                        // Re-check after poll: poll doesn't consume input, so if
                        // we were just paused, skip the read and leave the byte
                        // in the buffer for the child process.
                        if paused.load(Ordering::Relaxed) {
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
        })
    }
}
