//! The live music bars: seven frequency bands, from deep bass to high treble, 30 times a second.
//! The whole file is analysed once in the background (from the PCM that mpv decodes); while playing, the frame at the
//! playback position is shown, so the bars stay in step with the sound, also after seeking.

pub const BANDS: usize = 7;
pub const RATE: u32 = 16_000;
pub const FPS: u32 = 30;
const WINDOW: usize = 2048;
/// Band edges in Hz: sub-bass, bass, low mid, mid, high mid, presence, treble.
const EDGES: [f32; BANDS + 1] = [30.0, 100.0, 220.0, 450.0, 900.0, 1800.0, 3600.0, 8000.0];
/// How far below a band's loud moments its bar is flat.
const RANGE_DB: f32 = 24.0;

pub type Frame = [u8; BANDS];

/// In-place radix-2 FFT; the length must be a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = -std::f32::consts::TAU / len as f32;
        for k in 0..len / 2 {
            let (s, c) = (angle * k as f32).sin_cos();
            for start in (0..n).step_by(len) {
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}

/// Mono signed 16-bit little-endian samples at `RATE` -> one `Frame` per 1/`FPS` second.
pub fn analyse(mut pcm: impl std::io::Read) -> std::io::Result<Vec<Frame>> {
    let hann: Vec<f32> = (0..WINDOW).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / WINDOW as f32).cos()).collect();
    let bin = |hz: f32| ((hz * WINDOW as f32 / RATE as f32).round() as usize).clamp(1, WINDOW / 2);
    let mut levels: Vec<[f32; BANDS]> = Vec::new();
    let mut silent: Vec<bool> = Vec::new();
    // Samples from index `base` on.
    let (mut buf, mut base, mut eof): (Vec<f32>, usize, bool) = (Vec::new(), 0, false);
    let mut chunk = [0u8; 1 << 14];
    let mut odd: Option<u8> = None;
    let (mut re, mut im) = (vec![0.0f32; WINDOW], vec![0.0f32; WINDOW]);
    for frame in 0.. {
        // The window is centred on the moment the frame is shown.
        let centre = frame * RATE as usize / FPS as usize;
        let start = centre.saturating_sub(WINDOW / 2);
        while !eof && base + buf.len() < start + WINDOW {
            let n = pcm.read(&mut chunk)?;
            eof = n == 0;
            let mut bytes = &chunk[..n];
            if let (Some(low), Some(&high)) = (odd, bytes.first()) {
                buf.push(i16::from_le_bytes([low, high]) as f32 / 32768.0);
                bytes = &bytes[1..];
                odd = None;
            }
            let pairs = bytes.chunks_exact(2);
            if let Some(&last) = pairs.remainder().first() {
                odd = Some(last);
            }
            buf.extend(pairs.map(|p| i16::from_le_bytes([p[0], p[1]]) as f32 / 32768.0));
        }
        if centre >= base + buf.len() {
            break;
        }
        let drop = (start - base).min(buf.len());
        buf.drain(..drop);
        base += drop;
        let mut power = 0.0;
        for i in 0..WINDOW {
            let v = buf.get(i).copied().unwrap_or(0.0);
            power += v * v;
            re[i] = v * hann[i];
            im[i] = 0.0;
        }
        fft(&mut re, &mut im);
        let mut db = [0.0f32; BANDS];
        for b in 0..BANDS {
            let (from, to) = (bin(EDGES[b]), bin(EDGES[b + 1]).max(bin(EDGES[b]) + 1));
            let sum: f32 = (from..to).map(|k| re[k] * re[k] + im[k] * im[k]).sum();
            db[b] = 10.0 * (sum + 1e-12).log10();
        }
        levels.push(db);
        silent.push(power / (WINDOW as f32) < 1e-7); // about -70 dBFS: only real silence, quiet recordings move too
    }

    // Each band is measured against its own loud moments, so every bar moves, also the usually weak treble.
    // A band far weaker than the rest (nothing really there) is held to the loudest band, so noise isn't blown up.
    let mut top = [f32::MIN; BANDS];
    for b in 0..BANDS {
        let mut all: Vec<f32> = levels.iter().zip(&silent).filter(|(_, &s)| !s).map(|(l, _)| l[b]).collect();
        all.sort_by(f32::total_cmp);
        if let Some(&v) = all.get(all.len().saturating_sub(1) * 95 / 100) {
            top[b] = v;
        }
    }
    let loudest = top.iter().copied().fold(f32::MIN, f32::max);
    Ok(levels
        .iter()
        .zip(&silent)
        .map(|(l, &quiet)| {
            std::array::from_fn(|b| {
                let reference = top[b].max(loudest - 30.0);
                let v = if quiet { 0.0 } else { ((l[b] - (reference - RANGE_DB)) / RANGE_DB).clamp(0.0, 1.0) };
                (v.powf(1.6) * 255.0).round() as u8 // the curve makes beats stand out
            })
        })
        .collect())
}

/// Bar heights (0..=1) at `seconds`, between the two nearest frames.
pub fn at(frames: &[Frame], seconds: f64) -> [f32; BANDS] {
    let x = (seconds.max(0.0) * FPS as f64) as f32;
    let i = x as usize;
    let t = x - i as f32;
    let get = |i: usize, b: usize| frames.get(i).map_or(0.0, |f| f[b] as f32 / 255.0);
    std::array::from_fn(|b| get(i, b) * (1.0 - t) + get(i + 1, b) * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32) -> Vec<u8> {
        (0..RATE).flat_map(|i| (((std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin() * 20000.0) as i16).to_le_bytes()).collect()
    }

    #[test]
    fn a_tone_lights_its_own_band() {
        for (hz, band) in [(60.0, 0), (300.0, 2), (1200.0, 4), (5000.0, 6)] {
            let frames = analyse(&tone(hz)[..]).unwrap();
            assert!((29..=31).contains(&frames.len()), "{}", frames.len());
            let now = at(&frames, 0.5);
            assert!(now[band] > 0.9, "{hz}: {now:?}");
            assert!((0..BANDS).filter(|&b| b != band).all(|b| now[b] < 0.5), "{hz}: {now:?}");
        }
    }

    #[test]
    fn silence_is_flat() {
        let frames = analyse(&vec![0u8; RATE as usize * 2][..]).unwrap();
        assert!(frames.iter().all(|f| f == &[0; BANDS]));
    }
}
