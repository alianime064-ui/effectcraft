//! Audio analysis and metering commands: `audio.detectBeats` and `audio.meters`.

use effectcraft_project::{LayerId, Marker};
use effectcraft_time::Tick;
use serde_json::{Value, json};

use super::{CommandSpec, b_p, bad, comp_id, f_p, has_comp};
use crate::{EngineError, Result, Session, cmd};

/// `audio.detectBeats`: computes onset novelty, auto-correlates for tempo (BPM), picks transient
/// beats and downbeats (or generates regular beat grids with `grid: true` / manual `bpm`), and
/// optionally adds markers to the composition or target layer.
fn detect_beats(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?.clone();
    let threshold = f_p(p, "threshold").unwrap_or(1.2).max(0.1);
    let min_bpm = f_p(p, "minBpm").unwrap_or(60.0).clamp(30.0, 300.0);
    let max_bpm = f_p(p, "maxBpm").unwrap_or(200.0).clamp(min_bpm, 300.0);
    let manual_bpm = f_p(p, "bpm").map(|b| b.clamp(30.0, 300.0));
    let manual_offset = f_p(p, "offset");
    let is_grid = b_p(p, "grid").unwrap_or(manual_bpm.is_some());
    let time_signature = p.get("timeSignature").and_then(Value::as_u64).unwrap_or(4).max(1) as u32;
    let create_markers = b_p(p, "createMarkers").unwrap_or(true);
    let target_layer = p.get("layer").and_then(Value::as_u64).map(LayerId);

    let (mut a, mut b) = comp.work_area;
    if b <= a || b > comp.duration {
        a = Tick::ZERO;
        b = comp.duration;
    }
    if b <= a {
        return Ok(json!({
            "bpm": manual_bpm.unwrap_or(120.0),
            "confidence": 1.0,
            "beats": [],
            "downbeats": [],
            "markers": 0,
        }));
    }

    const RATE: u32 = 44_100;
    let hop_size: usize = 441; // 10ms per hop
    let hop_rate = RATE as f64 / hop_size as f64; // 100.0 Hz
    let total_secs = (b - a).seconds();
    let total_samples = (total_secs * RATE as f64).round() as usize;
    if total_samples == 0 {
        return Ok(json!({
            "bpm": manual_bpm.unwrap_or(120.0),
            "confidence": 1.0,
            "beats": [],
            "downbeats": [],
            "markers": 0,
        }));
    }

    // Mix composition audio in 1-second chunks across the work area
    let mut all_samples = Vec::with_capacity(total_samples * 2);
    let mut cur = a;
    let block_tick = Tick::from_seconds_f64(1.0);
    while cur < b {
        let chunk_dur = (b - cur).min(block_tick);
        let frames = ((chunk_dur.seconds() * RATE as f64).round() as usize).max(1);
        let buf = effectcraft_render::audio::mix_comp(&s.project, s.footage.as_ref(), s.expr.as_deref(), cid, cur, frames, RATE);
        all_samples.extend_from_slice(&buf);
        cur += chunk_dur;
    }

    // 1. RMS Energy per hop
    let mut energies = Vec::new();
    for chunk in all_samples.chunks(hop_size * 2) {
        let mut sum_sq = 0.0f64;
        let count = chunk.len() / 2;
        if count == 0 {
            continue;
        }
        for pair in chunk.chunks_exact(2) {
            let l = pair[0] as f64;
            let r = pair[1] as f64;
            sum_sq += (l * l + r * r) * 0.5;
        }
        energies.push((sum_sq / count as f64).sqrt());
    }

    if energies.is_empty() && manual_bpm.is_none() {
        return Ok(json!({
            "bpm": 120.0,
            "confidence": 0.0,
            "beats": [],
            "downbeats": [],
            "markers": 0,
        }));
    }

    // 2. Onset Novelty function (spectral / amplitude flux)
    let mut onsets = Vec::with_capacity(energies.len());
    if !energies.is_empty() {
        onsets.push(0.0);
        for i in 1..energies.len() {
            let diff = energies[i] - energies[i - 1];
            onsets.push(diff.max(0.0));
        }
    }

    // 3. Autocorrelation for tempo (BPM)
    let min_lag = (hop_rate * 60.0 / max_bpm).round() as usize;
    let max_lag = (hop_rate * 60.0 / min_bpm).round() as usize;
    let m = onsets.len();
    let mut best_lag = min_lag.max(1);
    let mut max_corr = -1.0f64;
    let mut total_corr = 0.0f64;
    let mut corr_samples = 0usize;

    if m > max_lag {
        for lag in min_lag..=max_lag {
            let mut corr = 0.0f64;
            let mut count = 0;
            for i in 0..(m - lag) {
                corr += onsets[i] * onsets[i + lag];
                count += 1;
            }
            if count > 0 {
                corr /= count as f64;
                total_corr += corr;
                corr_samples += 1;
                if corr > max_corr {
                    max_corr = corr;
                    best_lag = lag;
                }
            }
        }
    }

    let detected_raw_bpm = if best_lag > 0 { (60.0 * hop_rate / best_lag as f64).clamp(min_bpm, max_bpm) } else { 120.0 };
    let detected_bpm = (detected_raw_bpm * 10.0).round() / 10.0;
    let bpm = manual_bpm.unwrap_or(detected_bpm);

    let avg_corr = if corr_samples > 0 { total_corr / corr_samples as f64 } else { 1e-6 };
    let confidence = if manual_bpm.is_some() {
        1.0
    } else if max_corr > 0.0 && avg_corr > 0.0 {
        ((max_corr / (avg_corr * 2.5)).clamp(0.0, 1.0) * 100.0).round() / 100.0
    } else {
        0.5
    };

    let mut beats_sec = Vec::new();
    let mut downbeats_sec = Vec::new();
    let mut beats_ticks = Vec::new();

    if is_grid {
        // Generate uniform beat grid
        let beat_interval = 60.0 / bpm;
        let start_sec = manual_offset.unwrap_or(a.seconds()).max(0.0);
        let end_sec = b.seconds();
        let mut t = start_sec;
        while t <= end_sec + 1e-4 {
            if t >= a.seconds() - 1e-4 {
                let rounded_sec = (t * 1000.0).round() / 1000.0;
                beats_sec.push(rounded_sec);
                beats_ticks.push(Tick::from_seconds_f64(t));
            }
            t += beat_interval;
        }
    } else {
        // 4. Peak picking for beat locations
        let window = (best_lag / 2).max(3);
        let min_dist_hops = (best_lag as f64 * 0.55) as usize;
        let mut last_beat_hop = None;

        for i in window..(onsets.len().saturating_sub(window)) {
            let val = onsets[i];
            if val <= 1e-6 {
                continue;
            }
            if val <= onsets[i - 1] || val < onsets[i + 1] {
                continue;
            }
            let start_idx = i.saturating_sub(window);
            let end_idx = (i + window).min(onsets.len());
            let slice = &onsets[start_idx..end_idx];
            let mean = slice.iter().sum::<f64>() / slice.len() as f64;
            let var = slice.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / slice.len() as f64;
            let std = var.sqrt();
            if val > mean + threshold * std {
                if let Some(last) = last_beat_hop {
                    if i < last + min_dist_hops {
                        continue;
                    }
                }
                last_beat_hop = Some(i);
                let sec = a.seconds() + (i as f64 / hop_rate);
                let tick = a + Tick::from_seconds_f64(i as f64 / hop_rate);
                beats_sec.push((sec * 1000.0).round() / 1000.0);
                beats_ticks.push(tick);
            }
        }
    }

    // Downbeats: every time_signature beats
    for (idx, &sec) in beats_sec.iter().enumerate() {
        if idx % time_signature as usize == 0 {
            downbeats_sec.push(sec);
        }
    }

    // 5. Place markers if requested
    let mut markers_created = 0;
    if create_markers && !beats_ticks.is_empty() {
        s.edit("Detect Beats", None, |proj, _| {
            let comp = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
            if let Some(target_lid) = target_layer {
                if let Some(l) = comp.layer_mut(target_lid) {
                    for (i, &t) in beats_ticks.iter().enumerate() {
                        let is_down = (i % time_signature as usize) == 0;
                        let lt = l.layer_time(t);
                        let comment = if is_down { format!("Downbeat (Bar {})", (i / time_signature as usize) + 1) } else { "Beat".into() };
                        l.markers.push(Marker { time: lt, comment, ..Default::default() });
                        markers_created += 1;
                    }
                    l.markers.sort_by_key(|m| m.time);
                }
            } else {
                for (i, &t) in beats_ticks.iter().enumerate() {
                    let is_down = (i % time_signature as usize) == 0;
                    let comment = if is_down {
                        format!("Downbeat (BPM {bpm:.1}, Bar {})", (i / time_signature as usize) + 1)
                    } else {
                        "Beat".into()
                    };
                    comp.markers.push(Marker { time: t, comment, ..Default::default() });
                    markers_created += 1;
                }
                comp.markers.sort_by_key(|m| m.time);
            }
            Ok(())
        })?;
    }

    Ok(json!({
        "bpm": bpm,
        "confidence": confidence,
        "beats": beats_sec,
        "downbeats": downbeats_sec,
        "markers": markers_created,
    }))
}

/// `audio.meters`: measure peak and RMS audio levels (in dBFS) for the composition at the CTI
/// or specified time.
fn audio_meters(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
    let t = match f_p(p, "time") {
        Some(sec) => Tick::from_seconds_f64(sec),
        None => s.time_of(cid),
    };
    let dur_sec = f_p(p, "window").unwrap_or(0.05).clamp(0.01, 1.0);
    const RATE: u32 = 48_000;
    let frames = ((dur_sec * RATE as f64).round() as usize).max(1);
    let buf = effectcraft_render::audio::mix_comp(&s.project, s.footage.as_ref(), s.expr.as_deref(), cid, t, frames, RATE);

    let mut peak_l = 0.0f32;
    let mut peak_r = 0.0f32;
    let mut sum_sq_l = 0.0f64;
    let mut sum_sq_r = 0.0f64;
    let count = buf.len() / 2;

    for chunk in buf.chunks_exact(2) {
        let l = chunk[0].abs();
        let r = chunk[1].abs();
        peak_l = peak_l.max(l);
        peak_r = peak_r.max(r);
        sum_sq_l += (l * l) as f64;
        sum_sq_r += (r * r) as f64;
    }

    let linear_to_db = |lin: f64| -> f64 {
        if lin <= 1e-6 { -100.0 } else { 20.0 * lin.log10() }
    };

    let rms_l = if count > 0 { (sum_sq_l / count as f64).sqrt() } else { 0.0 };
    let rms_r = if count > 0 { (sum_sq_r / count as f64).sqrt() } else { 0.0 };

    let peak_l_db = (linear_to_db(peak_l as f64) * 10.0).round() / 10.0;
    let peak_r_db = (linear_to_db(peak_r as f64) * 10.0).round() / 10.0;
    let rms_l_db = (linear_to_db(rms_l) * 10.0).round() / 10.0;
    let rms_r_db = (linear_to_db(rms_r) * 10.0).round() / 10.0;
    let clip = peak_l > 1.0 || peak_r > 1.0;

    Ok(json!({
        "time": t.seconds(),
        "leftPeakDb": peak_l_db,
        "rightPeakDb": peak_r_db,
        "leftRmsDb": rms_l_db,
        "rightRmsDb": rms_r_db,
        "clip": clip,
    }))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "audio.detectBeats",
            "Detect Beats and Tempo",
            ["Animation", "Audio"],
            None,
            "{comp?, layer?, threshold? (1.2), minBpm? (60), maxBpm? (200), bpm?: number, offset?: number, grid?: bool, timeSignature? (4), createMarkers?: bool (true)}",
            has_comp,
            detect_beats
        ),
        cmd!(
            "audio.meters",
            "Audio Levels and Metering",
            ["Window", "Audio"],
            None,
            "{comp?, time?, window?: number (0.05s)}",
            has_comp,
            audio_meters
        ),
    ]
}
