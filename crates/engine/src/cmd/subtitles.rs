//! Subtitle import and export: `comp.importSubtitles` and `comp.exportSubtitles` for SRT and WebVTT.

use effectcraft_keyframe::Value as KV;
use effectcraft_project::{LayerId, LayerSource};
use effectcraft_time::Tick;
use serde_json::{Value, json};

use super::{CommandSpec, b_p, bad, comp_id, f_p, has_comp, str_p};
use crate::{EngineError, Result, Session, cmd};

#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleCue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// Parse timestamp string in `HH:MM:SS,mmm`, `HH:MM:SS.mmm`, or `MM:SS.mmm` into seconds.
pub fn parse_timestamp(s: &str) -> Option<f64> {
    let s = s.trim();
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() == 3 {
        let h: f64 = parts[0].trim().parse().ok()?;
        let m: f64 = parts[1].trim().parse().ok()?;
        let sec_str = parts[2].trim().replace(',', ".");
        let s: f64 = sec_str.parse().ok()?;
        Some(h * 3600.0 + m * 60.0 + s)
    } else if parts.len() == 2 {
        let m: f64 = parts[0].trim().parse().ok()?;
        let sec_str = parts[1].trim().replace(',', ".");
        let s: f64 = sec_str.parse().ok()?;
        Some(m * 60.0 + s)
    } else {
        None
    }
}

/// Parse SRT or WebVTT content into cues.
pub fn parse_subtitles(content: &str) -> Vec<SubtitleCue> {
    let mut cues = Vec::new();
    let mut lines = content.lines().map(|l| l.trim_end()).peekable();

    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("WEBVTT") || trimmed.starts_with("NOTE") {
            continue;
        }

        // Check if this line or next line is a timestamp line (contains `-->`)
        let time_line = if trimmed.contains("-->") {
            trimmed
        } else {
            // Could be index number line, check next line
            if let Some(&next) = lines.peek() {
                if next.contains("-->") {
                    lines.next().unwrap().trim()
                } else {
                    continue;
                }
            } else {
                continue;
            }
        };

        let arrow_parts: Vec<&str> = time_line.split("-->").collect();
        if arrow_parts.len() < 2 {
            continue;
        }
        let start_str = arrow_parts[0].trim().split_whitespace().next().unwrap_or("");
        let end_str = arrow_parts[1].trim().split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (parse_timestamp(start_str), parse_timestamp(end_str)) else {
            continue;
        };

        // Collect text lines until empty line
        let mut text_lines = Vec::new();
        while let Some(&next) = lines.peek() {
            let t = next.trim();
            if t.is_empty() {
                lines.next();
                break;
            }
            if t.contains("-->") {
                break;
            }
            // Check if next is a purely numeric index followed by timestamp
            if t.parse::<u64>().is_ok() {
                // Peek ahead further isn't directly supported by standard peekable, but if it's purely numeric
                // we can consume and check if next is timestamp
                let index_line = lines.next().unwrap();
                if let Some(&after_index) = lines.peek() {
                    if after_index.contains("-->") {
                        break;
                    }
                }
                text_lines.push(index_line.trim().to_string());
                continue;
            }
            text_lines.push(lines.next().unwrap().trim().to_string());
        }

        let text = text_lines.join("\n");
        if !text.is_empty() && end > start {
            cues.push(SubtitleCue { start, end, text });
        }
    }

    cues
}

pub fn format_srt_time(sec: f64) -> String {
    let total_ms = (sec.max(0.0) * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

pub fn format_vtt_time(sec: f64) -> String {
    let total_ms = (sec.max(0.0) * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

/// `comp.importSubtitles`: import an SRT or WebVTT file (or raw string) into the composition as Text layers.
fn import_subtitles(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?.clone();

    let content = match str_p(p, "content") {
        Some(c) => c.to_string(),
        None => {
            let path = str_p(p, "path").ok_or_else(|| bad("comp.importSubtitles", "missing `path` or `content`"))?;
            let bytes = s.services.read_file(path).map_err(|e| EngineError::Other(format!("cannot read {path}: {e}")))?;
            String::from_utf8(bytes).map_err(|e| EngineError::Other(format!("invalid UTF-8 in {path}: {e}")))?
        }
    };

    let cues = parse_subtitles(&content);
    if cues.is_empty() {
        return Ok(json!({"subtitles": 0, "layers": []}));
    }

    let font_size = f_p(p, "fontSize").unwrap_or(48.0);
    let pos_y = comp.height as f64 * 0.88;
    let pos_x = comp.width as f64 / 2.0;

    let mut created_layers = Vec::new();

    s.edit("Import Subtitles", None, |proj, _| {
        let cm = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
        for (i, cue) in cues.iter().enumerate() {
            let mut layer = effectcraft_project::Layer::text(
                format!("Subtitle {}", i + 1),
                &cue.text,
                [comp.width as f64, comp.height as f64],
                &mut proj.next_id,
            );
            layer.in_point = Tick::from_seconds_f64(cue.start);
            layer.out_point = Tick::from_seconds_f64(cue.end);
            layer.start_time = Tick::from_seconds_f64(cue.start);

            if let Some(tr) = layer.transform_mut() {
                if let Some(p) = tr.prop_mut("position") {
                    p.value = KV::Vec2([pos_x, pos_y]);
                }
            }
            if let Some(txt) = layer.props.sub_mut("text") {
                if let Some(st) = txt.prop_mut("sourceText") {
                    if let KV::Text(ref mut doc) = st.value {
                        doc.set_font_size(font_size);
                    }
                }
            }

            created_layers.push(layer.id);
            cm.layers.push(layer);
        }
        Ok(())
    })?;

    Ok(json!({
        "subtitles": cues.len(),
        "layers": created_layers.iter().map(|l| l.0).collect::<Vec<_>>(),
    }))
}

/// `comp.exportSubtitles`: export composition Text layers (sorted by in_point) to an SRT or WebVTT file.
fn export_subtitles(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
    let path = str_p(p, "path").ok_or_else(|| bad("comp.exportSubtitles", "missing `path`"))?;
    let is_vtt = match str_p(p, "format") {
        Some(f) => f.eq_ignore_ascii_case("vtt") || f.eq_ignore_ascii_case("webvtt"),
        None => path.to_ascii_lowercase().ends_with(".vtt"),
    };

    // Collect text layers sorted by in_point
    let mut entries = Vec::new();
    for l in &comp.layers {
        if l.source == LayerSource::Text {
            let text = if let Some(pr) = l.props.prop("text/sourceText") {
                match pr.value_at(l.layer_time(l.in_point)) {
                    KV::Text(d) => d.text(),
                    KV::Str(t) => t,
                    _ => l.name.clone(),
                }
            } else {
                l.name.clone()
            };
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                entries.push((l.in_point.seconds(), l.out_point.seconds(), trimmed.to_string()));
            }
        }
    }

    entries.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut out = String::new();
    if is_vtt {
        out.push_str("WEBVTT\n\n");
    }

    for (i, (start, end, text)) in entries.iter().enumerate() {
        if is_vtt {
            out.push_str(&format!("{}\n{} --> {}\n{}\n\n", i + 1, format_vtt_time(*start), format_vtt_time(*end), text));
        } else {
            out.push_str(&format!("{}\n{} --> {}\n{}\n\n", i + 1, format_srt_time(*start), format_srt_time(*end), text));
        }
    }

    s.write_output(path, out.as_bytes())?;

    Ok(json!({
        "path": path,
        "subtitles": entries.len(),
        "format": if is_vtt { "vtt" } else { "srt" },
    }))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "comp.importSubtitles",
            "Import Subtitles (SRT / WebVTT)",
            ["Composition"],
            None,
            "{comp?, path?: string, content?: string, fontSize?: number (48)}",
            has_comp,
            import_subtitles
        ),
        cmd!(
            "comp.exportSubtitles",
            "Export Subtitles (SRT / WebVTT)",
            ["Composition"],
            None,
            "{comp?, path: string, format?: srt|vtt}",
            has_comp,
            export_subtitles
        ),
    ]
}
