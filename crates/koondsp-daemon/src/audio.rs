// SPDX-License-Identifier: GPL-3.0-or-later
//! PipeWire backend: routes the system's sound through the DSP engine.
//!
//! Two connected streams form a filter, the way PipeWire's own `filter-chain` module does it. The
//! first one is a virtual sink that applications play to, the second one plays the processed
//! sound. When the sink has received a buffer, it triggers the second stream within the same
//! cycle, so the pair adds no buffering.
//!
//! The sink is marked as a *smart filter*. WirePlumber 0.5 and later then places it between
//! applications and whatever output is the default. The hardware thus stays selectable in the
//! desktop's sound settings, its volume control keeps working, and if this service ends, sound
//! goes straight to the hardware again.

mod devices;

use std::{
    cell::RefCell,
    convert::Infallible,
    error::Error,
    io::Cursor,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use koondsp_core::{DEFAULT_SAMPLE_RATE, engine::Engine};
use koondsp_ipc::AudioStatus;
use pipewire::{
    self as pw,
    context::ContextRc,
    core::{CoreRc, PW_ID_CORE},
    loop_::Timeout,
    main_loop::MainLoopRc,
    properties::properties,
    spa::{
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS},
        },
        pod::{ChoiceValue, Object, Pod, Property, Value, serialize::PodSerializer},
        sys as spa_sys,
        utils::{Choice, ChoiceEnum, ChoiceFlags, Direction},
    },
    stream::{Stream, StreamFlags, StreamListener, StreamRc},
};

use koondsp_daemon::{health::Monitor, session::Session};

use crate::service::lock;
use devices::Devices;

const SINK_NAME: &str = "koondsp";
const PLAYBACK_NAME: &str = "koondsp.playback";
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

const CHANNELS: usize = 2;
const SAMPLE_BYTES: usize = size_of::<f32>();
const FRAME_BYTES: usize = CHANNELS * SAMPLE_BYTES;

/// Processes sound for as long as the program runs. Whenever PipeWire is not there or goes away,
/// this waits for it to come back.
pub fn run(session: &Arc<Mutex<Session>>) -> ! {
    pw::init();
    let mut last_error = String::new();
    loop {
        let Err(e) = run_connection(session);
        lock(session).set_audio_status(AudioStatus::Unavailable);
        // While PipeWire is down this repeats, which the journal need not.
        let error = e.to_string();
        if error != last_error {
            eprintln!("koondsp-daemon: PipeWire: {error}");
            last_error = error;
        }
        thread::sleep(RETRY_INTERVAL);
    }
}

/// Runs until the connection fails.
fn run_connection(session: &Arc<Mutex<Session>>) -> Result<Infallible, Box<dyn Error>> {
    let main_loop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;

    let failure = Rc::new(RefCell::new(None));
    let _core_listener = core
        .add_listener_local()
        .error({
            let failure = Rc::clone(&failure);
            move |id, _, result, message| {
                if id == PW_ID_CORE {
                    *failure.borrow_mut() = Some(format!("{message} ({result})"));
                } else {
                    eprintln!("koondsp-daemon: PipeWire object {id}: {message} ({result})");
                }
            }
        })
        .register();

    let devices = Devices::watch(&core)?;
    let (engine, monitor) = {
        let mut session = lock(session);
        (session.connect_engine(), session.monitor())
    };
    let filter = Filter::new(&core, engine, monitor)?;
    eprintln!("koondsp-daemon: connected to PipeWire");
    lock(session).set_audio_status(AudioStatus::Running);

    loop {
        let timeout = devices.time_until_settled();
        main_loop
            .loop_()
            .iterate(timeout.map_or(Timeout::Infinite, Timeout::Finite));
        if let Some(message) = failure.borrow_mut().take() {
            return Err(message.into());
        }
        // Before the outputs, whose profiles may need something prepared for the new rate.
        lock(session).set_sample_rate(filter.sample_rate.load(Relaxed));
        if let Some((outputs, active)) = devices.take_settled(filter.playback.node_id()) {
            lock(session).set_outputs(outputs, active);
        }
    }
}

/// The pair of streams. Field order matters: listeners must go before the streams they use.
struct Filter {
    _sink_listener: StreamListener<()>,
    _playback_listener: StreamListener<()>,
    _sink: StreamRc,
    playback: StreamRc,
    /// Written by the event loop, read by the real-time thread.
    sample_rate: Arc<AtomicU32>,
}

impl Filter {
    fn new(core: &CoreRc, mut engine: Engine, monitor: Arc<Monitor>) -> Result<Self, pw::Error> {
        let sink = StreamRc::new(
            core.clone(),
            "Kōon DSP sink",
            properties! {
                *pw::keys::MEDIA_CLASS => "Audio/Sink",
                *pw::keys::NODE_NAME => SINK_NAME,
                *pw::keys::NODE_DESCRIPTION => "Kōon DSP Virtual Sink",
                "node.virtual" => "true",
                "node.link-group" => SINK_NAME,
                // Both streams must always run on the same clock.
                "node.group" => SINK_NAME,
                "filter.smart" => "true",
                "filter.smart.name" => SINK_NAME,
            },
        )?;
        let playback = StreamRc::new(
            core.clone(),
            "Kōon DSP playback",
            properties! {
                *pw::keys::MEDIA_CLASS => "Stream/Output/Audio",
                *pw::keys::NODE_NAME => PLAYBACK_NAME,
                *pw::keys::NODE_DESCRIPTION => "Kōon DSP",
                "node.virtual" => "true",
                "node.link-group" => SINK_NAME,
                // Both streams must always run on the same clock.
                "node.group" => SINK_NAME,
                // Lets the hardware sleep while nothing is playing.
                "node.passive" => "true",
            },
        )?;

        let sample_rate = Arc::new(AtomicU32::new(DEFAULT_SAMPLE_RATE as u32));

        let sink_listener = sink
            .add_local_listener::<()>()
            .param_changed({
                let sample_rate = Arc::clone(&sample_rate);
                move |_, (), id, param| {
                    if let Some(rate) = param.and_then(|p| negotiated_rate(id, p)) {
                        sample_rate.store(rate, Relaxed);
                    }
                }
            })
            .process({
                let playback = playback.clone();
                move |sink, ()| {
                    if playback.trigger_process().is_err() {
                        // Not connected yet. Return the buffers, or the sink would run out.
                        while sink.dequeue_buffer().is_some() {}
                    }
                }
            })
            .register()?;
        let playback_listener = playback
            .add_local_listener::<()>()
            .process({
                let sink = sink.clone();
                let sample_rate = Arc::clone(&sample_rate);
                move |playback, ()| {
                    let rate = f64::from(sample_rate.load(Relaxed));
                    process(&mut engine, rate, &sink, playback, &monitor);
                }
            })
            .register()?;

        let flags = StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS;
        let (format, buffers) = (stereo_format(), buffer_count());
        let pod = |bytes| Pod::from_bytes(bytes).expect("it was serialized just now");
        let params = || [pod(&format), pod(&buffers)];
        sink.connect(Direction::Input, None, flags, &mut params())?;
        playback.connect(
            Direction::Output,
            None,
            flags | StreamFlags::TRIGGER,
            &mut params(),
        )?;

        Ok(Self {
            _sink_listener: sink_listener,
            _playback_listener: playback_listener,
            _sink: sink,
            playback,
            sample_rate,
        })
    }
}

/// Moves one buffer through the engine. Runs on the real-time thread: no locks, no allocation,
/// no logging.
fn process(
    engine: &mut Engine,
    sample_rate: f64,
    sink: &Stream,
    playback: &Stream,
    monitor: &Monitor,
) {
    // If several buffers have piled up, only the newest is on time.
    let mut dropped = 0;
    let mut input = sink.dequeue_buffer();
    while let Some(newer) = sink.dequeue_buffer() {
        input = Some(newer);
        dropped += 1;
    }
    let Some(mut output) = playback.dequeue_buffer() else {
        // What has arrived cannot be played.
        monitor.record(sample_rate, 0, Duration::ZERO, u32::from(input.is_some()));
        return;
    };
    let Some(target) = output.datas_mut().first_mut() else {
        return;
    };

    let mut written = 0;
    let mut processed = 0;
    // Reading the clock is not a system call here, and does not block.
    let start = Instant::now();
    if let Some(input) = &mut input
        && let Some(source) = input.datas_mut().first_mut()
    {
        let chunk = source.chunk();
        let (start, size) = (chunk.offset() as usize, chunk.size() as usize);
        if let (Some(from), Some(to)) = (source.data(), target.data()) {
            let from = from.get(start..).unwrap_or_default();
            let from = &from[..size.min(from.len())];
            let frames = (from.len() / FRAME_BYTES).min(to.len() / FRAME_BYTES);
            engine.process(
                sample_rate,
                frames,
                |i| read_frame(&from[i * FRAME_BYTES..]),
                |i, frame| write_frame(&mut to[i * FRAME_BYTES..], frame),
            );
            written = frames * FRAME_BYTES;
            processed = frames;
        }
    }
    monitor.record(sample_rate, processed, start.elapsed(), dropped);

    let chunk = target.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = FRAME_BYTES as i32;
    *chunk.size_mut() = written as u32;
}

fn read_frame(bytes: &[u8]) -> [f32; CHANNELS] {
    [0, 1].map(|channel| {
        let start = channel * SAMPLE_BYTES;
        f32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ])
    })
}

fn write_frame(bytes: &mut [u8], frame: [f32; CHANNELS]) {
    for (target, sample) in bytes
        .as_chunks_mut::<SAMPLE_BYTES>()
        .0
        .iter_mut()
        .zip(frame)
    {
        target.copy_from_slice(&sample.to_le_bytes());
    }
}

/// Interleaved stereo. Without a sample rate, the streams adopt that of the graph, so nothing is
/// resampled on the way to the hardware.
fn stereo_format() -> Vec<u8> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_channels(CHANNELS as u32);
    let mut position = [0; MAX_CHANNELS];
    position[0] = spa_sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa_sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);

    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Format,
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    })
}

/// Asks for more than the single buffer that streams get by default. The sink's buffer is given
/// back only after the sink has finished its part of the cycle. With just one, it would have
/// nowhere to put the sound of the next cycle, and every other one would be lost.
fn buffer_count() -> Vec<u8> {
    let range = ChoiceEnum::Range {
        default: 4,
        min: 2,
        max: 8,
    };
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property::new(
            spa_sys::SPA_PARAM_BUFFERS_buffers,
            Value::Choice(ChoiceValue::Int(Choice(ChoiceFlags::empty(), range))),
        )],
    })
}

fn serialize(object: Object) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .expect("writing to memory cannot fail")
        .0
        .into_inner()
}

fn negotiated_rate(id: u32, param: &Pod) -> Option<u32> {
    if id != ParamType::Format.as_raw() {
        return None;
    }
    let mut info = AudioInfoRaw::new();
    info.parse(param).ok()?;
    Some(info.rate()).filter(|rate| *rate > 0)
}
