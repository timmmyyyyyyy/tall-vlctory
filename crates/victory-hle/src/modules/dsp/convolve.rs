//! Convolution for the DSP's convolution streams: uniformly partitioned
//! overlap-add with FFTs of twice the stream's block.
//!
//! The title hands the DSP an impulse response straight from its audio
//! assets and convolves blocks in place with it: the reverb submixes
//! (`Convolution_Reverb`, `Convolution_ER`) and the effects that
//! `audImpulseResponseSound`s load into submixes (message 0x578), which may
//! be inserted on a sound's path (speakers of a TV or a phone).
//!
//! The DSP takes responses in the frequency domain, made offline by the
//! SDK's response transform tool (or the same transform on the console), in
//! what this file calls [`Layout::Blocks`]: per channel, one channel after
//! the other, blocks of `P` complex values (real and imaginary
//! interleaved), where block `k` holds bins `0..P` of the `2P`-point FFT of
//! the response's taps `(k - 1) P .. (k + 1) P` (the previous partition,
//! then this one; taps before 0 are zero). The Nyquist bin is left out. A
//! response of `S` partitions takes `S + 2` blocks; a last block that starts
//! with the word `0xFFFFACE1` is a reduction table (which bins of which
//! blocks the hardware may skip), not part of the response. Found by
//! feeding the tool known impulses; see `docs/xbox-api-notes.md`.
//!
//! Each block repeats the partition before it, so the taps are recovered
//! exactly ([`blocks_to_samples`]): the first half of a block, which should
//! be the partition already known, tells the left out Nyquist bin, which is
//! then taken back out of the second half. The taps are convolved like any
//! other ([`Layout::Samples`]). Plain samples (one channel after the other
//! or interleaved) are still taken when asked for
//! (`VICTORY_DSP_CONVOLUTION=samples`) or when a response is not blocks.

/// An in-place iterative radix-2 FFT over split real and imaginary parts.
pub struct Fft {
    n: usize,
    /// Stage-contiguous twiddles for `half = 1, 2, 4, ..., n/2` at offset `half - 1`.
    cos: Vec<f32>,
    sin: Vec<f32>,
    neg_sin: Vec<f32>,
    /// Bit-reversal swap pairs `(i, rev[i])` with `i < rev[i]`.
    swaps: Vec<(u32, u32)>,
}

impl Fft {
    pub fn new(n: usize) -> Fft {
        assert!(n.is_power_of_two() && n >= 2);
        let bits = n.trailing_zeros();
        let swaps: Vec<(u32, u32)> = (0..n as u32)
            .filter_map(|i| {
                let j = i.reverse_bits() >> (32 - bits);
                (i < j).then_some((i, j))
            })
            .collect();
        let mut cos = Vec::with_capacity(n - 1);
        let mut sin = Vec::with_capacity(n - 1);
        let mut neg_sin = Vec::with_capacity(n - 1);
        let mut half = 1usize;
        while half < n {
            for k in 0..half {
                let a = -std::f64::consts::PI * k as f64 / half as f64;
                let s = a.sin() as f32;
                cos.push(a.cos() as f32);
                sin.push(s);
                neg_sin.push(-s);
            }
            half *= 2;
        }
        Fft {
            n,
            cos,
            sin,
            neg_sin,
            swaps,
        }
    }

    /// Forward transform (no scaling); `inverse` conjugates the twiddles
    /// and scales by `1 / n`.
    pub fn run(&self, re: &mut [f32], im: &mut [f32], inverse: bool) {
        let n = self.n;
        assert!(re.len() == n && im.len() == n);
        for &(i, j) in &self.swaps {
            re.swap(i as usize, j as usize);
            im.swap(i as usize, j as usize);
        }
        let sin_tbl = if inverse { &self.neg_sin } else { &self.sin };
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            // SAFETY: runtime check confirmed AVX2 + FMA; `re` and `im` have length `n`.
            unsafe {
                fft_stages_avx2(n, re, im, &self.cos, sin_tbl, inverse);
            }
            return;
        }
        fft_stages_scalar(n, re, im, &self.cos, sin_tbl, inverse);
    }
}

#[inline]
fn fft_stages_small(n: usize, re: &mut [f32], im: &mut [f32], inverse: bool) {
    // Stage 1: len = 2, half = 1, twiddle = (1, 0).
    for start in (0..n).step_by(2) {
        let (ra, rb) = (re[start], re[start + 1]);
        let (ia, ib) = (im[start], im[start + 1]);
        re[start] = ra + rb;
        re[start + 1] = ra - rb;
        im[start] = ia + ib;
        im[start + 1] = ia - ib;
    }
    // Stage 2: len = 4, half = 2, twiddles = (1, 0) and (0, +/-1).
    if n >= 4 {
        if inverse {
            for start in (0..n).step_by(4) {
                let (ra0, rb0) = (re[start], re[start + 2]);
                let (ia0, ib0) = (im[start], im[start + 2]);
                re[start] = ra0 + rb0;
                re[start + 2] = ra0 - rb0;
                im[start] = ia0 + ib0;
                im[start + 2] = ia0 - ib0;

                let (ra1, rb1) = (re[start + 1], re[start + 3]);
                let (ia1, ib1) = (im[start + 1], im[start + 3]);
                re[start + 1] = ra1 - ib1;
                re[start + 3] = ra1 + ib1;
                im[start + 1] = ia1 + rb1;
                im[start + 3] = ia1 - rb1;
            }
        } else {
            for start in (0..n).step_by(4) {
                let (ra0, rb0) = (re[start], re[start + 2]);
                let (ia0, ib0) = (im[start], im[start + 2]);
                re[start] = ra0 + rb0;
                re[start + 2] = ra0 - rb0;
                im[start] = ia0 + ib0;
                im[start + 2] = ia0 - ib0;

                let (ra1, rb1) = (re[start + 1], re[start + 3]);
                let (ia1, ib1) = (im[start + 1], im[start + 3]);
                re[start + 1] = ra1 + ib1;
                re[start + 3] = ra1 - ib1;
                im[start + 1] = ia1 - rb1;
                im[start + 3] = ia1 + rb1;
            }
        }
    }
}

fn fft_stages_scalar(
    n: usize,
    re: &mut [f32],
    im: &mut [f32],
    cos: &[f32],
    sin: &[f32],
    inverse: bool,
) {
    fft_stages_small(n, re, im, inverse);
    let mut half = 4;
    while half < n {
        let len = half * 2;
        let wrs = &cos[half - 1..half - 1 + half];
        let wis = &sin[half - 1..half - 1 + half];
        for start in (0..n).step_by(len) {
            for k in 0..half {
                let (wr, wi) = (wrs[k], wis[k]);
                let (a, b) = (start + k, start + k + half);
                let tr = re[b] * wr - im[b] * wi;
                let ti = re[b] * wi + im[b] * wr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        half = len;
    }
    if inverse {
        let scale = 1.0 / n as f32;
        re.iter_mut().chain(im.iter_mut()).for_each(|v| *v *= scale);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn fft_stages_avx2(
    n: usize,
    re: &mut [f32],
    im: &mut [f32],
    cos: &[f32],
    sin: &[f32],
    inverse: bool,
) {
    use std::arch::x86_64::*;

    fft_stages_small(n, re, im, inverse);

    // Stage 3: len = 8, half = 4 (4-wide SSE/AVX butterfly).
    if n >= 8 {
        let wr = unsafe { _mm_loadu_ps(cos.as_ptr().add(3)) };
        let wi = unsafe { _mm_loadu_ps(sin.as_ptr().add(3)) };
        let rp = re.as_mut_ptr();
        let ip = im.as_mut_ptr();
        for start in (0..n).step_by(8) {
            unsafe {
                let ra = _mm_loadu_ps(rp.add(start));
                let ia = _mm_loadu_ps(ip.add(start));
                let rb = _mm_loadu_ps(rp.add(start + 4));
                let ib = _mm_loadu_ps(ip.add(start + 4));
                let tr = _mm_fmsub_ps(rb, wr, _mm_mul_ps(ib, wi));
                let ti = _mm_fmadd_ps(rb, wi, _mm_mul_ps(ib, wr));
                _mm_storeu_ps(rp.add(start), _mm_add_ps(ra, tr));
                _mm_storeu_ps(ip.add(start), _mm_add_ps(ia, ti));
                _mm_storeu_ps(rp.add(start + 4), _mm_sub_ps(ra, tr));
                _mm_storeu_ps(ip.add(start + 4), _mm_sub_ps(ia, ti));
            }
        }
    }

    // Stages with half >= 8: 8-wide AVX2+FMA butterflies.
    let mut half = 8usize;
    let rp = re.as_mut_ptr();
    let ip = im.as_mut_ptr();
    while half < n {
        let len = half * 2;
        let wrp = unsafe { cos.as_ptr().add(half - 1) };
        let wip = unsafe { sin.as_ptr().add(half - 1) };
        for start in (0..n).step_by(len) {
            let mut k = 0usize;
            while k < half {
                unsafe {
                    let wr = _mm256_loadu_ps(wrp.add(k));
                    let wi = _mm256_loadu_ps(wip.add(k));
                    let ra = _mm256_loadu_ps(rp.add(start + k));
                    let ia = _mm256_loadu_ps(ip.add(start + k));
                    let rb = _mm256_loadu_ps(rp.add(start + k + half));
                    let ib = _mm256_loadu_ps(ip.add(start + k + half));
                    let tr = _mm256_fmsub_ps(rb, wr, _mm256_mul_ps(ib, wi));
                    let ti = _mm256_fmadd_ps(rb, wi, _mm256_mul_ps(ib, wr));
                    _mm256_storeu_ps(rp.add(start + k), _mm256_add_ps(ra, tr));
                    _mm256_storeu_ps(ip.add(start + k), _mm256_add_ps(ia, ti));
                    _mm256_storeu_ps(rp.add(start + k + half), _mm256_sub_ps(ra, tr));
                    _mm256_storeu_ps(ip.add(start + k + half), _mm256_sub_ps(ia, ti));
                }
                k += 8;
            }
        }
        half = len;
    }

    if inverse {
        let scale = 1.0 / n as f32;
        if n >= 8 {
            let vs = _mm256_set1_ps(scale);
            let mut i = 0usize;
            while i < n {
                unsafe {
                    _mm256_storeu_ps(rp.add(i), _mm256_mul_ps(_mm256_loadu_ps(rp.add(i)), vs));
                    _mm256_storeu_ps(ip.add(i), _mm256_mul_ps(_mm256_loadu_ps(ip.add(i)), vs));
                }
                i += 8;
            }
        } else {
            re.iter_mut().chain(im.iter_mut()).for_each(|v| *v *= scale);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn mac_bins_avx2(
    re: &mut [f32],
    im: &mut [f32],
    xr: &[f32],
    xi: &[f32],
    hr: &[f32],
    hi: &[f32],
) {
    use std::arch::x86_64::*;

    let bins = re.len();
    let chunks = bins & !7;
    let rp = re.as_mut_ptr();
    let ip = im.as_mut_ptr();
    let xrp = xr.as_ptr();
    let xip = xi.as_ptr();
    let hrp = hr.as_ptr();
    let hip = hi.as_ptr();
    let mut b = 0usize;
    while b < chunks {
        unsafe {
            let ar = _mm256_loadu_ps(xrp.add(b));
            let ai = _mm256_loadu_ps(xip.add(b));
            let br = _mm256_loadu_ps(hrp.add(b));
            let bi = _mm256_loadu_ps(hip.add(b));
            let yr = _mm256_loadu_ps(rp.add(b));
            let yi = _mm256_loadu_ps(ip.add(b));
            let yr = _mm256_fnmadd_ps(ai, bi, _mm256_fmadd_ps(ar, br, yr));
            let yi = _mm256_fmadd_ps(ai, br, _mm256_fmadd_ps(ar, bi, yi));
            _mm256_storeu_ps(rp.add(b), yr);
            _mm256_storeu_ps(ip.add(b), yi);
        }
        b += 8;
    }
    while b < bins {
        let (ar, ai) = (xr[b], xi[b]);
        let (br, bi) = (hr[b], hi[b]);
        re[b] += ar * br - ai * bi;
        im[b] += ar * bi + ai * br;
        b += 1;
    }
}

/// How an impulse response is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Samples; with two channels, `planar` is one channel after the other
    /// (else interleaved).
    Samples { planar: bool },
    /// The console's frequency-domain blocks (see the module comment).
    Blocks,
}

/// The first word of a reduction table block.
pub const REDUCTION_SIGNATURE: u32 = 0xFFFF_ACE1;

/// Largest relative difference between the halves of blocks that are
/// repeats of each other for a response to be taken as blocks.
const BLOCKS_MISMATCH: f32 = 0.02;

/// What [`analyse`] found in an impulse response.
#[derive(Debug, Clone, Copy)]
pub struct Analysis {
    /// No NaN or infinity outside reduction tables.
    pub finite: bool,
    pub peak: f32,
    pub peak_at: usize,
    /// The layout it most likely has; `None` when it looks like neither.
    pub layout: Option<Layout>,
    /// Read as blocks: their count per channel, whether reduction tables
    /// were found, and how far repeated halves differ (0 for the tool's).
    pub blocks: Option<(usize, bool, f32)>,
}

/// Looks at `ir` (`channels` of them) for streams of `p`-frame blocks.
pub fn analyse(ir: &[f32], channels: usize, p: usize) -> Analysis {
    let blocks = blocks_to_samples(ir, channels, p);
    let table = |i: usize| {
        let block = 2 * p;
        let per = ir.len() / channels.max(1);
        blocks.as_ref().is_some_and(|b| b.reduction) && per >= block && i % per >= per - block
    };
    let finite = ir
        .iter()
        .enumerate()
        .all(|(i, v)| v.is_finite() || table(i));
    let (peak_at, peak) = ir
        .iter()
        .map(|v| if v.is_finite() { v.abs() } else { 0.0 })
        .enumerate()
        .fold(
            (0, 0.0f32),
            |best, (i, v)| if v > best.1 { (i, v) } else { best },
        );
    let layout = if ir.is_empty() {
        None
    } else if blocks
        .as_ref()
        .is_some_and(|b| b.mismatch <= BLOCKS_MISMATCH)
    {
        Some(Layout::Blocks)
    } else if finite && peak <= 4.0 {
        // Normalized samples; blocks with any energy have bins well above
        // that.
        Some(Layout::Samples {
            planar: channels == 2 && looks_planar(ir),
        })
    } else {
        None
    };
    Analysis {
        finite,
        peak,
        peak_at,
        layout,
        blocks: blocks.map(|b| (b.blocks, b.reduction, b.mismatch)),
    }
}

/// A response read back from blocks.
pub struct Taps {
    /// Per channel, one after the other, the same count of taps each.
    pub samples: Vec<f32>,
    /// Blocks per channel, reduction table included.
    pub blocks: usize,
    pub reduction: bool,
    /// Root of the energy of the differences between the first half of
    /// each block and the partition before it, over that of the taps.
    pub mismatch: f32,
}

/// Reads `ir` (`channels` channels of [`Layout::Blocks`] for `p`-frame
/// streams) back into taps; `None` when its length is not whole blocks.
/// Values that are not finite are taken as zero.
pub fn blocks_to_samples(ir: &[f32], channels: usize, p: usize) -> Option<Taps> {
    let channels = channels.clamp(1, 2);
    let block = 2 * p;
    let n = 2 * p;
    let per = ir.len() / channels;
    if p < 2 || !p.is_power_of_two() || per < block || !per.is_multiple_of(block) {
        return None;
    }
    let fft = Fft::new(n);
    let (mut re, mut im) = (vec![0.0f32; n], vec![0.0f32; n]);
    let sign = |j: usize| if j.is_multiple_of(2) { 1.0f32 } else { -1.0 };
    let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
    let (mut residue, mut energy) = (0.0f64, 0.0f64);
    let mut reduction = false;
    let mut chans: Vec<Vec<f32>> = Vec::with_capacity(channels);
    for c in 0..channels {
        let chan = &ir[c * per..][..per];
        let mut count = per / block;
        if chan[(count - 1) * block].to_bits() == REDUCTION_SIGNATURE {
            reduction = true;
            count -= 1;
        }
        let mut prev = vec![0.0f32; p];
        let mut taps = Vec::with_capacity(count * p);
        for k in 0..count {
            let b = &chan[k * block..][..block];
            for j in 0..p {
                re[j] = finite(b[2 * j]);
                im[j] = finite(b[2 * j + 1]);
            }
            // A real signal: no imaginary part at DC; Nyquist left out.
            im[0] = 0.0;
            re[p] = 0.0;
            im[p] = 0.0;
            for j in 1..p {
                re[n - j] = re[j];
                im[n - j] = -im[j];
            }
            fft.run(&mut re, &mut im, true);
            // The left out Nyquist bin is the same alternating value on
            // every tap; the first half tells it.
            let alt = (0..p).map(|j| (re[j] - prev[j]) * sign(j)).sum::<f32>() / p as f32;
            for j in 0..p {
                let d = re[j] - prev[j] - alt * sign(j);
                residue += (d * d) as f64;
            }
            for j in 0..p {
                prev[j] = re[p + j] - alt * sign(p + j);
                energy += (prev[j] * prev[j]) as f64;
            }
            taps.extend_from_slice(&prev);
        }
        chans.push(taps);
    }
    // Leave out the silent partitions at the end.
    let peak = chans.iter().flatten().fold(0.0f32, |m, v| m.max(v.abs()));
    let len = chans
        .iter()
        .map(|t| {
            t.iter()
                .rposition(|v| v.abs() > peak * 1e-6)
                .map_or(0, |i| i + 1)
        })
        .max()
        .unwrap_or(0)
        .div_ceil(p)
        .max(1)
        * p;
    let mut samples = Vec::with_capacity(len * channels);
    for t in &chans {
        samples.extend_from_slice(&t[..len.min(t.len())]);
        samples.resize(samples.len() + len.saturating_sub(t.len()), 0.0);
    }
    let mismatch = if energy > 0.0 {
        (residue / energy).sqrt() as f32
    } else if residue > 0.0 {
        f32::INFINITY
    } else {
        0.0
    };
    Some(Taps {
        samples,
        blocks: per / block,
        reduction,
        mismatch,
    })
}

/// A command's output scale: from `begin` at the first frame, by
/// `(end - begin) / frames` per frame, the same on each channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ramp {
    pub begin: f32,
    pub end: f32,
}

impl Ramp {
    pub const ONE: Ramp = Ramp {
        begin: 1.0,
        end: 1.0,
    };

    pub fn at(&self, frame: usize, frames: usize) -> f32 {
        if *self == Ramp::ONE {
            1.0
        } else {
            self.begin + frame as f32 * (self.end - self.begin) / frames as f32
        }
    }
}

/// Two channels one after the other: the second starts with its direct
/// sound, louder than the tail that ends the first. Interleaved ones have
/// tail on both sides of the middle.
fn looks_planar(ir: &[f32]) -> bool {
    let half = ir.len() / 2;
    let window = (half / 8).clamp(1, 2048);
    let energy = |s: &[f32]| s.iter().map(|v| v * v).sum::<f32>();
    let end_of_first = energy(&ir[half - window..half]);
    let start_of_second = energy(&ir[half..half + window]);
    start_of_second > 4.0 * end_of_first.max(f32::MIN_POSITIVE)
}

/// One stream's convolution state.
pub struct Convolver {
    p: usize,
    fft: Fft,
    /// Stream channels.
    channels: usize,
    /// Partitions per response channel.
    parts: usize,
    /// Per response channel, partition spectra (bins `0..=p`).
    h_re: Vec<Vec<f32>>,
    h_im: Vec<Vec<f32>>,
    /// Per stream channel, the last `parts` input spectra, newest at `at`.
    x_re: Vec<Vec<f32>>,
    x_im: Vec<Vec<f32>>,
    at: usize,
    /// Per stream channel, the second half of the last block's result.
    tail: Vec<Vec<f32>>,
    re: Vec<f32>,
    im: Vec<f32>,
}

impl Convolver {
    /// A convolver of `p`-frame blocks of `channels` channels with `ir`
    /// (`ir_channels` channels laid out as `layout`), keeping at most
    /// `max_taps` taps of each channel.
    pub fn new(
        ir: &[f32],
        ir_channels: usize,
        layout: Layout,
        p: usize,
        channels: usize,
        max_taps: usize,
    ) -> Convolver {
        let n = 2 * p;
        let fft = Fft::new(n);
        let bins = p + 1;
        let ir_channels = ir_channels.clamp(1, 2);
        let per_channel = ir.len() / ir_channels;
        let max_parts = max_taps.div_ceil(p).max(1);
        let (mut h_re, mut h_im) = (Vec::new(), Vec::new());
        let parts;
        match layout {
            Layout::Samples { planar } => {
                let taps = per_channel.min(max_parts * p);
                parts = taps.div_ceil(p).max(1);
                // A truncated response fades out over its last partition.
                let fade_from = if taps < per_channel {
                    taps.saturating_sub(p)
                } else {
                    taps
                };
                for c in 0..ir_channels {
                    let tap = |i: usize| -> f32 {
                        let v = if ir_channels == 1 {
                            ir[i]
                        } else if planar {
                            ir[c * per_channel + i]
                        } else {
                            ir[i * 2 + c]
                        };
                        if i >= fade_from {
                            v * (taps - i) as f32 / (taps - fade_from) as f32
                        } else {
                            v
                        }
                    };
                    let (mut cre, mut cim) = (vec![0.0; parts * bins], vec![0.0; parts * bins]);
                    let (mut re, mut im) = (vec![0.0; n], vec![0.0; n]);
                    for k in 0..parts {
                        re.fill(0.0);
                        im.fill(0.0);
                        for (j, v) in re.iter_mut().take(p).enumerate() {
                            let i = k * p + j;
                            if i < taps {
                                *v = tap(i);
                            }
                        }
                        fft.run(&mut re, &mut im, false);
                        cre[k * bins..][..bins].copy_from_slice(&re[..bins]);
                        cim[k * bins..][..bins].copy_from_slice(&im[..bins]);
                    }
                    h_re.push(cre);
                    h_im.push(cim);
                }
            }
            Layout::Blocks => {
                let taps = blocks_to_samples(ir, ir_channels, p);
                let samples = taps.map_or_else(|| vec![0.0; p * ir_channels], |t| t.samples);
                return Convolver::new(
                    &samples,
                    ir_channels,
                    Layout::Samples { planar: true },
                    p,
                    channels,
                    max_taps,
                );
            }
        }
        Convolver {
            p,
            fft,
            channels,
            parts,
            h_re,
            h_im,
            x_re: vec![vec![0.0; parts * bins]; channels],
            x_im: vec![vec![0.0; parts * bins]; channels],
            at: 0,
            tail: vec![vec![0.0; p]; channels],
            re: vec![0.0; n],
            im: vec![0.0; n],
        }
    }

    pub fn partitions(&self) -> usize {
        self.parts
    }

    /// Convolves one block: `input` and `output` hold `p` frames of each
    /// channel, one channel after the other, scaled by `ramp`.
    pub fn process(&mut self, input: &[f32], output: &mut [f32], ramp: Ramp) {
        let (p, bins, n) = (self.p, self.p + 1, 2 * self.p);
        self.at = (self.at + self.parts - 1) % self.parts;
        for c in 0..self.channels {
            let (re, im) = (&mut self.re, &mut self.im);
            re.fill(0.0);
            im.fill(0.0);
            re[..p].copy_from_slice(&input[c * p..][..p]);
            self.fft.run(re, im, false);
            let slot = self.at * bins;
            self.x_re[c][slot..][..bins].copy_from_slice(&re[..bins]);
            self.x_im[c][slot..][..bins].copy_from_slice(&im[..bins]);

            // Y = sum over partitions k of X[now - k] H[k], bins 0..=p.
            let h = c.min(self.h_re.len() - 1);
            let (hr, hi) = (&self.h_re[h], &self.h_im[h]);
            let (xr, xi) = (&self.x_re[c], &self.x_im[c]);
            re[..bins].fill(0.0);
            im[..bins].fill(0.0);
            #[cfg(target_arch = "x86_64")]
            let use_avx2 =
                std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma");
            for k in 0..self.parts {
                let x = ((self.at + k) % self.parts) * bins;
                let hk = k * bins;
                #[cfg(target_arch = "x86_64")]
                if use_avx2 {
                    // SAFETY: runtime check confirmed AVX2 + FMA; all slices have length `bins`.
                    unsafe {
                        mac_bins_avx2(
                            &mut re[..bins],
                            &mut im[..bins],
                            &xr[x..x + bins],
                            &xi[x..x + bins],
                            &hr[hk..hk + bins],
                            &hi[hk..hk + bins],
                        );
                    }
                    continue;
                }
                for b in 0..bins {
                    let (ar, ai) = (xr[x + b], xi[x + b]);
                    let (br, bi) = (hr[hk + b], hi[hk + b]);
                    re[b] += ar * br - ai * bi;
                    im[b] += ar * bi + ai * br;
                }
            }
            // A real result: the other half mirrors the first.
            for b in 1..p {
                re[n - b] = re[b];
                im[n - b] = -im[b];
            }
            self.fft.run(re, im, true);
            let out = &mut output[c * p..][..p];
            let tail = &mut self.tail[c];
            for j in 0..p {
                out[j] = (re[j] + tail[j]) * ramp.at(j, p);
                tail[j] = re[p + j];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn direct(x: &[f32], h: &[f32]) -> Vec<f32> {
        (0..x.len())
            .map(|i| {
                (0..h.len())
                    .filter(|&k| k <= i)
                    .map(|k| x[i - k] * h[k])
                    .sum()
            })
            .collect()
    }

    fn signal(len: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    #[test]
    fn fft_round_trips() {
        let fft = Fft::new(64);
        let x = signal(64, 1);
        let (mut re, mut im) = (x.clone(), vec![0.0; 64]);
        fft.run(&mut re, &mut im, false);
        // DC is the sum.
        assert!((re[0] - x.iter().sum::<f32>()).abs() < 1e-4);
        fft.run(&mut re, &mut im, true);
        for (a, b) in re.iter().zip(&x) {
            assert!((a - b).abs() < 1e-5);
        }
    }

    #[test]
    fn matches_direct_convolution_across_partitions() {
        let p = 16;
        let h = signal(50, 7); // 4 partitions, the last one partial
        let x = signal(p * 6, 3);
        let want = direct(&x, &h);
        let mut conv = Convolver::new(&h, 1, Layout::Samples { planar: false }, p, 1, 1 << 20);
        assert_eq!(conv.partitions(), 4);
        let mut got = vec![0.0; x.len()];
        for (i, block) in x.chunks(p).enumerate() {
            conv.process(block, &mut got[i * p..][..p], Ramp::ONE);
        }
        for (a, b) in got.iter().zip(&want) {
            assert!((a - b).abs() < 1e-4, "{a} vs {b}");
        }
    }

    #[test]
    fn stereo_responses_planar_and_interleaved() {
        let p = 8;
        let (hl, hr) = (signal(20, 11), signal(20, 12));
        let planar: Vec<f32> = hl.iter().chain(&hr).copied().collect();
        let interleaved: Vec<f32> = hl.iter().zip(&hr).flat_map(|(&l, &r)| [l, r]).collect();
        let (xl, xr) = (signal(p * 4, 5), signal(p * 4, 6));
        let (wl, wr) = (direct(&xl, &hl), direct(&xr, &hr));
        for (ir, planar) in [(&planar, true), (&interleaved, false)] {
            let mut conv = Convolver::new(ir, 2, Layout::Samples { planar }, p, 2, 1 << 20);
            for i in 0..4 {
                let input: Vec<f32> = xl[i * p..][..p]
                    .iter()
                    .chain(&xr[i * p..][..p])
                    .copied()
                    .collect();
                let mut out = vec![0.0; 2 * p];
                conv.process(&input, &mut out, Ramp::ONE);
                for j in 0..p {
                    assert!((out[j] - wl[i * p + j]).abs() < 1e-4);
                    assert!((out[p + j] - wr[i * p + j]).abs() < 1e-4);
                }
            }
        }
    }

    /// `h` as the SDK's transform tool writes it: `S + 2` blocks for `S`
    /// partitions, block `k` the first `p` bins of the FFT of partitions
    /// `k - 1` and `k`; then a reduction table when asked.
    fn to_blocks(h: &[f32], p: usize, reduction: bool) -> Vec<f32> {
        let fft = Fft::new(2 * p);
        let parts = h.len().div_ceil(p);
        let tap = |i: isize| -> f32 {
            if i < 0 {
                0.0
            } else {
                h.get(i as usize).copied().unwrap_or(0.0)
            }
        };
        let mut out = Vec::new();
        for k in 0..parts + 2 {
            let (mut re, mut im) = (vec![0.0; 2 * p], vec![0.0; 2 * p]);
            for (j, v) in re.iter_mut().enumerate() {
                *v = tap((k as isize - 1) * p as isize + j as isize);
            }
            fft.run(&mut re, &mut im, false);
            for b in 0..p {
                out.push(re[b]);
                out.push(if b == 0 { 0.0 } else { im[b] });
            }
        }
        if reduction {
            let mut table = vec![0.0f32; 2 * p];
            table[0] = f32::from_bits(REDUCTION_SIGNATURE);
            table[1] = f32::from_bits(0x000D_0020);
            out.extend(table);
        }
        out
    }

    #[test]
    fn blocks_of_a_unit_impulse_as_the_tool_writes_them() {
        // The tool's output for a unit impulse at tap 0: block 0 holds it
        // in its second half (alternating signs), block 1 in its first.
        let p = 8;
        let mut ir = vec![0.0f32; 2 * p * 10];
        for b in 0..p {
            ir[2 * b] = if b % 2 == 0 { 1.0 } else { -1.0 };
            ir[2 * p + 2 * b] = 1.0;
        }
        let made = to_blocks(&[1.0], p, false);
        assert_eq!(made.len(), 2 * p * 3);
        for (a, b) in made.iter().zip(&ir) {
            assert!((a - b).abs() < 1e-6);
        }
        let taps = blocks_to_samples(&ir, 1, p).unwrap();
        assert_eq!(taps.blocks, 10);
        assert!(!taps.reduction);
        assert_eq!(taps.samples.len(), p);
        assert!((taps.samples[0] - 1.0).abs() < 1e-6);
        assert!(taps.samples[1..].iter().all(|v| v.abs() < 1e-6));
        assert!(taps.mismatch < 1e-5);
    }

    #[test]
    fn blocks_read_back_exactly_and_convolve_like_their_samples() {
        let p = 16;
        // A response with energy at Nyquist (the bin the blocks leave out).
        let h: Vec<f32> = signal(100, 9)
            .iter()
            .enumerate()
            .map(|(i, v)| v + if i % 2 == 0 { 0.3 } else { -0.3 })
            .collect();
        let ir = to_blocks(&h, p, true);
        let a = analyse(&ir, 1, p);
        assert_eq!(a.layout, Some(Layout::Blocks));
        assert!(
            a.finite,
            "the reduction table's NaN signature is not a sample"
        );
        let (count, reduction, mismatch) = a.blocks.unwrap();
        assert_eq!((count, reduction), (h.len().div_ceil(p) + 3, true));
        assert!(mismatch < 1e-4, "{mismatch}");
        let taps = blocks_to_samples(&ir, 1, p).unwrap();
        for (i, v) in h.iter().enumerate() {
            assert!(
                (taps.samples[i] - v).abs() < 1e-4,
                "tap {i}: {} vs {v}",
                taps.samples[i]
            );
        }
        let x = signal(p * 10, 2);
        let want = direct(&x, &h);
        let mut conv = Convolver::new(&ir, 1, Layout::Blocks, p, 1, 1 << 20);
        let mut got = vec![0.0; x.len()];
        for (i, block) in x.chunks(p).enumerate() {
            conv.process(block, &mut got[i * p..][..p], Ramp::ONE);
        }
        for (a, b) in got.iter().zip(&want) {
            assert!((a - b).abs() < 1e-3, "{a} vs {b}");
        }
    }

    #[test]
    fn stereo_blocks_are_one_channel_after_the_other() {
        let p = 8;
        let (hl, hr) = (signal(40, 21), signal(30, 22));
        let mut ir = to_blocks(&hl, p, false);
        // The tool pads both channels to the same block count.
        let mut right = to_blocks(&hr, p, false);
        right.resize(ir.len(), 0.0);
        ir.extend(right);
        let taps = blocks_to_samples(&ir, 2, p).unwrap();
        let n = taps.samples.len() / 2;
        for (i, v) in hl.iter().enumerate() {
            assert!((taps.samples[i] - v).abs() < 1e-4);
        }
        for (i, v) in hr.iter().enumerate() {
            assert!((taps.samples[n + i] - v).abs() < 1e-4);
        }
    }

    #[test]
    fn a_ramp_scales_every_channel_alike() {
        let p = 8;
        let mut h = vec![0.0f32; 1];
        h[0] = 1.0;
        let mut conv = Convolver::new(&h, 1, Layout::Samples { planar: false }, p, 2, 1 << 20);
        let input = vec![1.0f32; 2 * p];
        let mut out = vec![0.0; 2 * p];
        conv.process(
            &input,
            &mut out,
            Ramp {
                begin: 0.0,
                end: 1.0,
            },
        );
        for c in 0..2 {
            for j in 0..p {
                assert!((out[c * p + j] - j as f32 / p as f32).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn analysis_tells_layouts_apart() {
        // A decaying stereo response, one channel after the other.
        let decay = |n: usize, seed| -> Vec<f32> {
            signal(n, seed)
                .iter()
                .enumerate()
                .map(|(i, v)| v * (-(i as f32) / 200.0).exp())
                .collect()
        };
        let (l, r) = (decay(3000, 1), decay(3000, 2));
        let planar: Vec<f32> = l.iter().chain(&r).copied().collect();
        let interleaved: Vec<f32> = l.iter().zip(&r).flat_map(|(&a, &b)| [a, b]).collect();
        assert_eq!(
            analyse(&planar, 2, 1024).layout,
            Some(Layout::Samples { planar: true })
        );
        assert_eq!(
            analyse(&interleaved, 2, 1024).layout,
            Some(Layout::Samples { planar: false })
        );
        assert_eq!(
            analyse(&l, 1, 1024).layout,
            Some(Layout::Samples { planar: false })
        );
        // Loud, unrecognised data is not taken for samples.
        let loud: Vec<f32> = signal(4096, 3).iter().map(|v| v * 100.0).collect();
        assert_eq!(analyse(&loud, 1, 1024).layout, None);
        assert_eq!(analyse(&[f32::NAN, 0.0], 1, 1024).layout, None);
    }

    #[test]
    fn long_responses_are_truncated_with_a_fade() {
        let p = 16;
        let h = vec![1.0; p * 10];
        let conv = Convolver::new(&h, 1, Layout::Samples { planar: false }, p, 1, p * 3);
        assert_eq!(conv.partitions(), 3);
    }
}
