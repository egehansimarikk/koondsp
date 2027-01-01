// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps the interface and the daemon in step from a background thread.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use koondsp_ipc::{ErrorKind, Health, Meters, Request, Response, State};

/// How often meters and changes made elsewhere are read.
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// The same while the window is hidden and only the tray icon has to be up to date.
const HIDDEN_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How often a missing daemon is looked for.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// How long the end of the application waits for the last requests.
const END_TIMEOUT: Duration = Duration::from_secs(2);

/// Somebody who answers requests: the daemon, or what takes its place.
pub trait Connection {
    /// # Errors
    /// Fails if the other side is gone.
    fn request(&mut self, request: &Request) -> io::Result<Response>;
}

#[cfg(unix)]
impl Connection for koondsp_ipc::Client {
    fn request(&mut self, request: &Request) -> io::Result<Response> {
        Self::request(self, request)
    }
}

/// Looks for the daemon. Called from time to time while there is none.
pub type Connect = Box<dyn FnMut() -> io::Result<Box<dyn Connection>> + Send>;

/// Expects the daemon, sooner or later, to listen at `socket`.
#[cfg(unix)]
pub fn listening_at(socket: Option<std::path::PathBuf>) -> Connect {
    Box::new(move || {
        let socket = socket.as_deref().ok_or(io::ErrorKind::NotFound)?;
        Ok(Box::new(koondsp_ipc::Client::connect(socket)?))
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The daemon's state has changed, or it has just been reached.
    State {
        state: Box<State>,
        /// How many requests the state takes into account. See [`Link::is_current`].
        handled: u64,
    },
    /// What changes all the time.
    Meters(Meters, Health),
    /// The daemon could not do what it was asked.
    Refused {
        kind: ErrorKind,
        message: String,
    },
    Disconnected,
}

/// Handle to the background thread. Dropping it lets the thread finish.
pub struct Link {
    /// `None` after the end.
    requests: RefCell<Option<mpsc::Sender<Request>>>,
    thread: Cell<Option<JoinHandle<()>>>,
    sent: Cell<u64>,
    is_hidden: Arc<AtomicBool>,
}

impl Link {
    /// Starts the thread and returns the receiver for its events.
    pub fn start(connect: Connect) -> (Self, async_channel::Receiver<Event>) {
        let (requests, request_receiver) = mpsc::channel();
        let (events, event_receiver) = async_channel::unbounded();
        let is_hidden = Arc::new(AtomicBool::new(false));
        let hidden = Arc::clone(&is_hidden);
        let thread = thread::spawn(move || {
            let worker = Worker {
                connect,
                events,
                client: None,
                revision: 0,
                pending: VecDeque::new(),
                handled: 0,
                is_hidden: hidden,
            };
            worker.run(&request_receiver);
        });
        let link = Self {
            requests: RefCell::new(Some(requests)),
            thread: Cell::new(Some(thread)),
            sent: Cell::new(0),
            is_hidden,
        };
        (link, event_receiver)
    }

    /// Link without a daemon, whose requests can be inspected.
    #[cfg(test)]
    pub fn recording() -> (Self, mpsc::Receiver<Request>) {
        let (requests, receiver) = mpsc::channel();
        let link = Self {
            requests: RefCell::new(Some(requests)),
            thread: Cell::default(),
            sent: Cell::new(0),
            is_hidden: Arc::default(),
        };
        (link, receiver)
    }

    /// Queues a request. Sounds that change faster than they can be sent are skipped, and only
    /// the latest settings wait for a daemon that is not there.
    pub fn send(&self, request: Request) {
        self.sent.set(self.sent.get() + 1);
        if let Some(requests) = &*self.requests.borrow() {
            // The thread ends only together with the application.
            let _ = requests.send(request);
        }
    }

    /// Delivers what the user has done last, before the application ends. Nothing can be sent
    /// afterwards.
    pub fn finish(&self) {
        // The thread still receives what was sent before.
        self.requests.take();
        let Some(thread) = self.thread.take() else {
            return;
        };
        let start = Instant::now();
        // A daemon that does not answer must not keep the application open.
        while !thread.is_finished() && start.elapsed() < END_TIMEOUT {
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Saves work while nobody is looking at the meters.
    pub fn set_hidden(&self, is_hidden: bool) {
        self.is_hidden.store(is_hidden, Relaxed);
    }

    /// Whether a state takes into account everything that was sent. If not, it is older than
    /// what the user sees, and must not replace it.
    pub fn is_current(&self, handled: u64) -> bool {
        self.sent.get() == handled
    }
}

/// The interface is gone.
struct Closed;

struct Worker {
    connect: Connect,
    events: async_channel::Sender<Event>,
    client: Option<Box<dyn Connection>>,
    /// Of the state that was passed on last.
    revision: u64,
    pending: VecDeque<Request>,
    /// Number of requests that were answered or dropped.
    handled: u64,
    is_hidden: Arc<AtomicBool>,
}

impl Worker {
    fn run(mut self, requests: &mpsc::Receiver<Request>) {
        loop {
            let interval = match self.synchronise() {
                Ok(Ok(())) if self.is_hidden.load(Relaxed) => HIDDEN_POLL_INTERVAL,
                Ok(Ok(())) => POLL_INTERVAL,
                Ok(Err(Closed)) => return,
                Err(_) => {
                    if self.client.take().is_some() && self.emit(Event::Disconnected).is_err() {
                        return;
                    }
                    self.keep_only_settings();
                    RETRY_INTERVAL
                }
            };
            match requests.recv_timeout(interval) {
                Ok(request) => {
                    self.enqueue(request);
                    while let Ok(request) = requests.try_recv() {
                        self.enqueue(request);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn emit(&self, event: Event) -> Result<(), Closed> {
        self.events.send_blocking(event).map_err(|_| Closed)
    }

    fn enqueue(&mut self, request: Request) {
        // A sound that was not sent yet is replaced. Anything in between might refer to it.
        if let (Request::SetPreset { .. }, Some(last @ Request::SetPreset { .. })) =
            (&request, self.pending.back_mut())
        {
            *last = request;
            self.handled += 1;
        } else {
            self.pending.push_back(request);
        }
    }

    /// Forgets requests that would surprise the user if they were carried out much later.
    fn keep_only_settings(&mut self) {
        let before = self.pending.len();
        let (mut preset, mut enabled) = (None, None);
        for request in self.pending.drain(..) {
            match request {
                Request::SetPreset { .. } => preset = Some(request),
                Request::SetEnabled { .. } => enabled = Some(request),
                _ => {}
            }
        }
        self.pending.extend(enabled.into_iter().chain(preset));
        self.handled += (before - self.pending.len()) as u64;
    }

    /// Connects if necessary, delivers what is pending and reads what is new.
    fn synchronise(&mut self) -> io::Result<Result<(), Closed>> {
        if self.client.is_none() {
            self.client = Some((self.connect)()?);
            // Differs from that of every real state.
            self.revision = 0;
        }
        let client = self.client.as_mut().ok_or(io::ErrorKind::NotConnected)?;

        let mut events = Vec::new();
        let mut newest = None;
        while let Some(request) = self.pending.front() {
            // If this fails, the request stays and is repeated on the next connection.
            match client.request(request)? {
                Response::State { state } => newest = Some(state),
                Response::Error { kind, message } => {
                    events.push(Event::Refused { kind, message });
                }
                Response::Live { .. } => {}
            }
            self.pending.pop_front();
            self.handled += 1;
        }
        if let Response::Live {
            revision,
            meters,
            health,
        } = client.request(&Request::Poll)?
        {
            events.push(Event::Meters(meters, health));
            let known = newest.as_ref().map_or(self.revision, |s| s.revision);
            if revision != known
                && let Response::State { state } = client.request(&Request::GetState)?
            {
                newest = Some(state);
            }
        }
        if let Some(state) = newest {
            self.revision = state.revision;
            events.push(Event::State {
                state,
                handled: self.handled,
            });
        }
        Ok(events.into_iter().try_for_each(|event| self.emit(event)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::Preset;

    fn preset(preamp_db: f64) -> Request {
        Request::SetPreset {
            preset: Preset {
                preamp_db,
                filters: Vec::new(),
                ..Preset::default()
            },
        }
    }

    /// Waits for the next event that is not about meters.
    #[cfg(unix)]
    fn next(events: &async_channel::Receiver<Event>) -> Event {
        loop {
            match events.recv_blocking().unwrap() {
                Event::Meters(..) => {}
                event => return event,
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn follows_the_daemon_and_delivers_requests() {
        use koondsp_ipc::{read_message, transport, write_message};
        use std::io::BufReader;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = transport::listen(&socket).unwrap();
        // Serves one client until it deletes a profile, which is refused, then goes away.
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut state = State {
                revision: 7,
                ..State::default()
            };
            loop {
                let request = read_message(&mut reader).unwrap().unwrap();
                let response = match request {
                    Request::Poll => Response::Live {
                        revision: state.revision,
                        meters: Meters::default(),
                        health: Health::default(),
                    },
                    Request::DeleteProfile { .. } => {
                        let response = Response::Error {
                            kind: ErrorKind::NotFound,
                            message: "gone".into(),
                        };
                        write_message(&mut stream, &response).unwrap();
                        // Answers the poll that belongs to it.
                        let _ = read_message::<Request>(&mut reader).unwrap();
                        let response = Response::Live {
                            revision: state.revision,
                            meters: Meters::default(),
                            health: Health::default(),
                        };
                        write_message(&mut stream, &response).unwrap();
                        return;
                    }
                    other => {
                        if let Request::SetPreset { preset } = other {
                            state.preset = preset;
                            state.revision += 1;
                        }
                        Response::State {
                            state: Box::new(state.clone()),
                        }
                    }
                };
                write_message(&mut stream, &response).unwrap();
            }
        });

        let (link, events) = Link::start(listening_at(Some(socket)));
        let Event::State { state, handled } = next(&events) else {
            panic!("the state must come first");
        };
        assert_eq!(state.revision, 7);
        assert!(link.is_current(handled));

        link.send(preset(-3.0));
        assert!(!link.is_current(handled));
        let Event::State { state, handled } = next(&events) else {
            panic!("expected the changed state");
        };
        assert_eq!((state.revision, state.preset.preamp_db), (8, -3.0));
        assert!(link.is_current(handled));

        link.send(Request::DeleteProfile { name: "x".into() });
        let refused = Event::Refused {
            kind: ErrorKind::NotFound,
            message: "gone".into(),
        };
        assert_eq!(next(&events), refused);
        assert_eq!(next(&events), Event::Disconnected);
        server.join().unwrap();
    }

    #[test]
    fn the_last_changes_arrive_before_the_application_ends() {
        /// Takes its time, as if something had to be read from the disk.
        struct Slow(mpsc::Sender<Request>);
        impl Connection for Slow {
            fn request(&mut self, request: &Request) -> io::Result<Response> {
                thread::sleep(Duration::from_millis(30));
                if *request != Request::Poll {
                    self.0.send(request.clone()).unwrap();
                }
                Ok(Response::State {
                    state: Box::default(),
                })
            }
        }

        let (arrived, requests) = mpsc::channel();
        let connect = move || Ok(Box::new(Slow(arrived.clone())) as Box<dyn Connection>);
        let (link, _events) = Link::start(Box::new(connect));
        let select = Request::SelectProfile { name: "a".into() };
        link.send(preset(1.0));
        link.send(select.clone());
        link.send(preset(2.0));
        link.finish();
        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(requests[requests.len() - 2..], [select, preset(2.0)]);
        // Too late, but harmless
        link.send(preset(3.0));
        link.finish();
    }

    #[test]
    fn only_the_latest_settings_wait_for_the_daemon() {
        let (events, _receiver) = async_channel::unbounded();
        let mut worker = Worker {
            connect: Box::new(|| Err(io::ErrorKind::NotFound.into())),
            events,
            client: None,
            revision: 0,
            pending: VecDeque::new(),
            handled: 0,
            is_hidden: Arc::default(),
        };
        let select = || Request::SelectProfile { name: "a".into() };
        let sent = [
            preset(1.0),
            preset(2.0),
            select(),
            Request::SetEnabled { enabled: false },
            preset(3.0),
        ];
        let total = sent.len() as u64;
        for request in sent {
            worker.enqueue(request);
        }
        // The order relative to other requests is kept.
        assert_eq!(worker.pending.len(), 4);
        assert_eq!(worker.pending[0], preset(2.0));
        assert_eq!(worker.pending[1], select());

        worker.keep_only_settings();
        assert_eq!(
            Vec::from(worker.pending.clone()),
            [Request::SetEnabled { enabled: false }, preset(3.0)]
        );
        assert_eq!(worker.handled + worker.pending.len() as u64, total);
    }
}
