//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (an output scale ramp, an
//! input and an output buffer). Activation hands back a status block whose
//! second word is the ticket of the last completed command and whose fourth
//! is its result; the title checks it one block later and treats a late
//! command as an overrun. Commands complete when submitted here.
//!
//! Convolution streams are convolved here ([`convolve`]): the title runs
//! them in place on a submix's blocks and puts the result back, so a
//! convolution left silent silences everything that goes through it, not
//! only reverb: the effects an `audImpulseResponseSound` loads into a
//! submix (message 0x578, the title's `FUN_14007cf90`), such as the
//! speakers of the world's TVs and of phones. Responses are in the DSP's
//! frequency-domain blocks, with a reduction table at the end of each
//! channel ([`convolve`] tells how they are read back into taps); a stereo
//! response (option 8) has the stream's response length per channel, one
//! channel after the other. A command's two scales are a ramp over the
//! block's frames applied to every channel; stereo blocks are interleaved
//! unless the stream was activated deinterleaved (option 2).
//! `VICTORY_DSP_CONVOLUTION`: `auto`, the default (blocks, else a guess,
//! else dry); `samples` to convolve any response as plain samples; `dry` to
//! pass blocks through unconvolved; `0` for silence, as before the DSP was
//! emulated. Responses are cut at `VICTORY_DSP_IR_S`
//! seconds (6), since a block is convolved on the title's mixer thread (a
//! 6 s stereo response takes about 0.6 ms per 1024-frame block, 21 ms of
//! sound, in a release build).
//!
//! Other block transforms (mono streams without a response) are not
//! computed: their outputs are silence.
// shortcut: other transforms output zeros; the title's only one (four
// channels of 1024 floats, `FUN_1443b3980`) never reads its output back
// into a mix.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

mod convolve;

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use convolve::{Convolver, Layout, Ramp};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

/// What convolution streams do (`VICTORY_DSP_CONVOLUTION`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Convolve responses whose layout is recognised; others pass dry.
    Auto,
    /// Convolve every response as samples.
    Samples,
    /// Pass blocks through.
    Dry,
    Silent,
}

fn parse_mode(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        None | Some("" | "auto" | "1") => Mode::Auto,
        Some("samples" | "time") => Mode::Samples,
        Some("dry") => Mode::Dry,
        Some("0" | "silent") => Mode::Silent,
        Some(other) => {
            tracing::warn!(
                value = other,
                "VICTORY_DSP_CONVOLUTION: expected auto, samples, dry or 0"
            );
            Mode::Auto
        }
    }
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = parse_mode(std::env::var("VICTORY_DSP_CONVOLUTION").ok().as_deref());
        tracing::info!(?mode, max_ir_s = max_ir_seconds(), "audio DSP convolution");
        mode
    })
}

/// Longest response kept, in seconds (`VICTORY_DSP_IR_S`).
fn max_ir_seconds() -> f32 {
    static S: OnceLock<f32> = OnceLock::new();
    *S.get_or_init(|| {
        std::env::var("VICTORY_DSP_IR_S")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|s| *s > 0.0)
            .unwrap_or(6.0)
    })
}

/// The DSP runs at 48 kHz.
const RATE: f32 = 48_000.0;

/// Activations logged at info level; later ones go to the debug log.
static ACTIVATIONS: AtomicU32 = AtomicU32::new(0);
const LOGGED_ACTIVATIONS: u32 = 48;

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
/// Stereo blocks are one channel after the other (else interleaved).
const DEINTERLEAVED: u32 = 2;
/// The response has two channels (the title's `FUN_14003b770` sets it for
/// responses whose asset has two).
const STEREO_RESPONSE: u32 = 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

pub struct Dsp {
    max_streams: u32,
    max_channels: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    /// Stereo blocks interleaved (activated without option 2).
    interleaved: bool,
    status: Box<Status>,
    work: Work,
    flow: Flow,
    /// Reusable per-block scratch buffers (avoids heap allocations in `XDspSubmitCommand`).
    in_scratch: Vec<f32>,
    out_scratch: Vec<f32>,
}

/// What a stream's commands do with their blocks.
enum Work {
    Silence,
    Dry,
    Convolve(Box<Convolver>),
}

/// What went through a stream, for the log.
#[derive(Default)]
struct Flow {
    /// Its activation number.
    id: u32,
    blocks: u64,
    /// Blocks with any sound in.
    heard: u64,
    peak_in: f32,
    peak_out: f32,
}

impl Flow {
    fn note(&mut self, input: &[f32], output: &[f32]) {
        let peak = |s: &[f32]| s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let (pin, pout) = (peak(input), peak(output));
        self.blocks += 1;
        if pin > 0.0 {
            self.heard += 1;
            if self.heard == 1 && self.id < LOGGED_ACTIVATIONS {
                tracing::info!(
                    stream = self.id,
                    peak_in = pin,
                    peak_out = pout,
                    "audio DSP stream: first block with sound"
                );
            }
        }
        self.peak_in = self.peak_in.max(pin);
        self.peak_out = self.peak_out.max(pout);
    }
}

/// What a convolution stream does with `ir`, logged.
fn convolution_work(desc: &StreamDesc, id: u32) -> Work {
    let (options, frames, channels, ir_floats, ir) = (
        desc.options,
        desc.frames,
        desc.channels,
        desc.ir_floats,
        desc.ir,
    );
    let ir_channels = if options & STEREO_RESPONSE != 0 { 2 } else { 1 };
    let ir: &[f32] = if ir.is_null() || ir_floats == 0 {
        &[]
    } else {
        // SAFETY: the title's response: `ir_floats` floats per channel, a
        // stereo response's channels one after the other.
        unsafe { std::slice::from_raw_parts(ir, ir_floats as usize * ir_channels) }
    };
    let p = frames as usize;
    let analysis = convolve::analyse(ir, ir_channels, p);
    let mode = mode();
    let layout = match mode {
        Mode::Auto => analysis.layout,
        Mode::Samples => Some(match analysis.layout {
            Some(Layout::Samples { planar }) => Layout::Samples { planar },
            _ => Layout::Samples { planar: false },
        }),
        Mode::Dry | Mode::Silent => None,
    };
    let max_taps = (max_ir_seconds() * RATE) as usize;
    let work = match (mode, layout) {
        (Mode::Silent, _) => Work::Silence,
        (_, Some(layout)) if !ir.is_empty() => Work::Convolve(Box::new(Convolver::new(
            ir,
            ir_channels,
            layout,
            p,
            channels as usize,
            max_taps,
        ))),
        // Unrecognised: the sound goes through unconvolved rather than
        // silencing everything on the submix.
        _ => Work::Dry,
    };
    let (what, partitions) = match &work {
        Work::Silence => ("silence", 0),
        Work::Dry => ("dry", 0),
        Work::Convolve(c) => ("convolved", c.partitions()),
    };
    let head: Vec<f32> = ir.iter().take(6).copied().collect();
    macro_rules! log {
        ($level:ident) => {
            tracing::$level!(
                stream = id,
                options,
                frames,
                channels,
                ir_channels,
                ir_floats,
                finite = analysis.finite,
                peak = analysis.peak,
                peak_at = analysis.peak_at,
                ?head,
                layout = ?analysis.layout,
                blocks = ?analysis.blocks,
                partitions,
                ir_ms = partitions as f32 * p as f32 / RATE * 1000.0,
                what,
                "audio DSP convolution stream"
            )
        };
    }
    if id < LOGGED_ACTIVATIONS {
        log!(info);
    } else {
        log!(debug);
    }
    if mode == Mode::Auto && analysis.layout.is_none() && id < LOGGED_ACTIVATIONS {
        tracing::warn!(
            stream = id,
            finite = analysis.finite,
            blocks = ?analysis.blocks,
            "audio DSP: impulse response layout not recognised; this stream passes its sound \
             through unconvolved (VICTORY_DSP_CONVOLUTION=samples to try it as samples)"
        );
    }
    work
}

/// One block of work.
#[repr(C)]
pub struct Command {
    /// The output scale at the first frame and the one it ramps towards.
    begin: f32,
    end: f32,
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::info!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        max_channels,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::debug!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        if channels > dsp.max_channels {
            return E_INVALIDARG;
        }
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let id = ACTIVATIONS.fetch_add(1, Ordering::Relaxed);
    let work = if kind == CONVOLUTION {
        convolution_work(desc, id)
    } else {
        Work::Silence
    };
    let samples = desc.frames as usize * desc.channels as usize;
    let new = Box::new(Stream {
        dsp,
        frames: desc.frames,
        channels: desc.channels,
        interleaved: desc.channels == 2 && options & DEINTERLEAVED == 0,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
        work,
        flow: Flow {
            id,
            ..Flow::default()
        },
        in_scratch: vec![0.0f32; samples],
        out_scratch: vec![0.0f32; samples],
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    let flow = &stream.flow;
    if !matches!(stream.work, Work::Silence) && flow.id < LOGGED_ACTIVATIONS {
        tracing::info!(
            stream = flow.id,
            blocks = flow.blocks,
            with_sound = flow.heard,
            peak_in = flow.peak_in,
            peak_out = flow.peak_out,
            "audio DSP stream deactivated"
        );
    }
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// Completes the command at once: its output block is the input convolved
/// (or passed through, or silence; see the module comment).
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if !command.output.is_null() {
        let frames = stream.frames as usize;
        let samples = frames * stream.channels as usize;
        // SAFETY: the title's output buffer holds one block of the stream,
        // one channel after the other when deinterleaved (the title's
        // `FUN_1443b2a40` reads it back that way), else interleaved.
        let output = unsafe { std::slice::from_raw_parts_mut(command.output, samples) };
        let interleaved = stream.interleaved;
        let has_input = !command.input.is_null();
        if has_input {
            // SAFETY: as the output; copied into `in_scratch` first since `input` may alias `output`.
            let raw_in = unsafe { std::slice::from_raw_parts(command.input, samples) };
            stream.in_scratch.resize(samples, 0.0);
            if interleaved {
                let (left, right) = stream.in_scratch.split_at_mut(frames);
                for (i, pair) in raw_in.chunks_exact(2).enumerate() {
                    left[i] = pair[0];
                    right[i] = pair[1];
                }
            } else {
                stream.in_scratch.copy_from_slice(raw_in);
            }
        }
        stream.out_scratch.resize(samples, 0.0);
        let ramp = Ramp {
            begin: command.begin,
            end: command.end,
        };
        match (&mut stream.work, has_input) {
            (Work::Convolve(conv), true) => {
                conv.process(&stream.in_scratch, &mut stream.out_scratch, ramp);
            }
            (Work::Dry, true) => {
                for ch in 0..stream.channels as usize {
                    let base = ch * frames;
                    let inp = &stream.in_scratch[base..base + frames];
                    let out = &mut stream.out_scratch[base..base + frames];
                    for (i, (o, &v)) in out.iter_mut().zip(inp).enumerate() {
                        *o = v * ramp.at(i, frames);
                    }
                }
            }
            _ => {
                stream.out_scratch.fill(0.0);
            }
        }
        if interleaved {
            let (left, right) = stream.out_scratch.split_at(frames);
            for (i, pair) in output.chunks_exact_mut(2).enumerate() {
                pair[0] = left[i];
                pair[1] = right[i];
            }
        } else {
            output.copy_from_slice(&stream.out_scratch);
        }
        if !matches!(stream.work, Work::Silence) && has_input {
            stream.flow.note(&stream.in_scratch, &stream.out_scratch);
        }
    }
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convolution_stream_as_the_title_drives_it() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                0x80,
                2,
                &mut dsp
            ),
            S_OK
        );
        let ir = vec![0f32; 0x800];
        // Stereo convolution with option 2, as the title asks for.
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0x800,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut output = vec![1f32; 0x800];
        let input = vec![0.5f32; 0x800];
        let command = Command {
            begin: 1.0,
            end: 1.0,
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        // SAFETY: the stream's status block.
        let (completed, result) = unsafe { ((*status).completed, (*status).result) };
        assert_eq!((completed, result), (ticket, S_OK));
        assert!(output.iter().all(|&s| s == 0.0));
        assert_eq!(XDspDeactivate(stream), S_OK);

        // A response that delays by 3 samples and halves, given in place
        // (input and output the same block, as the title's submix does).
        let mut ir = vec![0f32; 0x800];
        ir[3] = 0.5;
        let desc = StreamDesc {
            ir: ir.as_ptr(),
            ..desc
        };
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut block: Vec<f32> = (0..0x800).map(|i| (i % 7) as f32 / 7.0).collect();
        let original = block.clone();
        let command = Command {
            begin: 1.0,
            end: 1.0,
            input: block.as_ptr(),
            output: block.as_mut_ptr(),
            reserved: 0,
        };
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        for channel in 0..2 {
            let (got, sent) = (
                &block[channel * 0x400..][..0x400],
                &original[channel * 0x400..][..0x400],
            );
            assert!(got[..3].iter().all(|v| v.abs() < 1e-5));
            for i in 3..0x400 {
                assert!((got[i] - 0.5 * sent[i - 3]).abs() < 1e-4);
            }
        }
        assert_eq!(XDspDeactivate(stream), S_OK);

        // Mono streams refuse stereo options; transforms are mono only.
        let bad = StreamDesc {
            channels: 1,
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &bad, &mut status, &mut stream),
            E_INVALIDARG
        );
        let transform = StreamDesc {
            kind: 2,
            options: 0,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &transform, &mut status, &mut stream),
            S_OK
        );
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// A stereo response in the DSP's blocks (the left channel passes, the
    /// right delays by 2 and halves), on an interleaved stereo stream, with
    /// a fade over the block.
    #[test]
    fn interleaved_stereo_with_a_stereo_response_and_a_ramp() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                8,
                2,
                &mut dsp
            ),
            S_OK
        );
        let p = 0x200usize;
        let blocks = 4;
        let per = blocks * 2 * p;
        let mut ir = vec![0f32; 2 * per];
        let tau = 2.0 * std::f64::consts::PI;
        for (c, (delay, gain)) in [(0usize, 1.0f64), (2, 0.5)].into_iter().enumerate() {
            for b in 0..p {
                // Block 0: the partition in its second half; block 1: first.
                for (k, at) in [(0usize, p + delay), (1, delay)] {
                    let a = -tau * (at * b) as f64 / (2 * p) as f64;
                    ir[c * per + k * 2 * p + 2 * b] = (gain * a.cos()) as f32;
                    ir[c * per + k * 2 * p + 2 * b + 1] =
                        if b == 0 { 0.0 } else { (gain * a.sin()) as f32 };
                }
            }
        }
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: STEREO_RESPONSE,
            frames: p as u32,
            channels: 2,
            ir_floats: per as u32,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let left = |j: usize| 0.25 + (j % 5) as f32 / 10.0;
        let right = |j: usize| (j % 7) as f32 / 7.0 - 0.5;
        let mut block: Vec<f32> = (0..p).flat_map(|j| [left(j), right(j)]).collect();
        let command = Command {
            begin: 1.0,
            end: 0.0,
            input: block.as_ptr(),
            output: block.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        for j in 0..p {
            let scale = 1.0 - j as f32 / p as f32;
            let want_r = if j >= 2 { 0.5 * right(j - 2) } else { 0.0 };
            assert!((block[2 * j] - left(j) * scale).abs() < 1e-3, "left {j}");
            assert!(
                (block[2 * j + 1] - want_r * scale).abs() < 1e-3,
                "right {j}"
            );
        }
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }
}
