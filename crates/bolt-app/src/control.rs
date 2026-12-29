//! Changes channel away from the interface thread, because closing a stream
//! and freeing the tuner takes time.

use std::cell::Cell;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use bolt_enigma2::{Client, Stopper};
use bolt_media::output::AudioQueue;
use bolt_media::player::{Player, SoundChoice, Viewer};
use bolt_media::subtitle;

struct Tune {
    client: Client,
    channel: String,
    sound: SoundChoice,
    subtitle: subtitle::Choice,
}

pub struct Control {
    /// Channels to change to. Nothing means to stop.
    send: Option<Sender<Option<Tune>>>,
    viewer: Arc<Mutex<Option<Viewer>>>,
    /// Whether the receiver may be put in standby to free its tuner.
    free_tuner: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Control {
    pub fn new(audio: Option<Arc<AudioQueue>>, free_tuner: bool) -> Self {
        let (send, receive) = channel();
        let viewer = Arc::new(Mutex::new(None));
        let free_tuner = Arc::new(AtomicBool::new(free_tuner));
        let thread = {
            let (viewer, free_tuner) = (viewer.clone(), free_tuner.clone());
            std::thread::spawn(move || run(&receive, &viewer, audio, &free_tuner))
        };
        Self {
            send: Some(send),
            viewer,
            free_tuner,
            thread: Some(thread),
        }
    }

    /// Applies from the next attempt to open a stream, including retries.
    pub fn set_free_tuner(&self, allowed: bool) {
        self.free_tuner.store(allowed, Ordering::SeqCst);
    }

    pub fn tune(
        &self,
        client: Client,
        channel: String,
        sound: SoundChoice,
        subtitle: subtitle::Choice,
    ) {
        if let Some(send) = &self.send {
            // Fails only if the thread panicked, which it will have reported.
            let _ = send.send(Some(Tune {
                client,
                channel,
                sound,
                subtitle,
            }));
        }
    }

    /// Ends the stream without starting another.
    pub fn stop(&self) {
        if let Some(send) = &self.send {
            // As in `tune`.
            let _ = send.send(None);
        }
    }

    pub fn viewer(&self) -> Option<Viewer> {
        self.viewer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.send = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(
    requests: &Receiver<Option<Tune>>,
    viewer: &Mutex<Option<Viewer>>,
    audio: Option<Arc<AudioQueue>>,
    free_tuner: &Arc<AtomicBool>,
) {
    let mut player: Option<Player> = None;
    while let Ok(mut request) = requests.recv() {
        // When zapping quickly, only the last channel matters.
        while let Ok(newer) = requests.try_recv() {
            request = newer;
        }
        // The old stream has to end first: the receiver may have one tuner.
        drop(player.take());
        let Some(request) = request else {
            *viewer.lock().unwrap_or_else(PoisonError::into_inner) = None;
            continue;
        };
        let Tune {
            client,
            channel,
            sound,
            subtitle,
        } = request;
        let free_tuner = free_tuner.clone();
        let again = Cell::new(false);
        let started = Player::start(
            Box::new(move |connected| {
                client
                    .check_ready(again.replace(true))
                    .map_err(|e| e.to_string())?;
                let connected = |stopper: Stopper| {
                    connected(Box::new(move || stopper.stop()));
                };
                let stream = if free_tuner.load(Ordering::SeqCst) {
                    client.open_stream_freeing_tuner(&channel, connected)
                } else {
                    client.open_stream(&channel, connected)
                };
                stream
                    .map(|stream| Box::new(stream) as Box<dyn Read + Send>)
                    .map_err(|e| e.to_string())
            }),
            audio.clone(),
            sound,
            subtitle,
        );
        *viewer.lock().unwrap_or_else(PoisonError::into_inner) = Some(started.viewer());
        player = Some(started);
    }
}
