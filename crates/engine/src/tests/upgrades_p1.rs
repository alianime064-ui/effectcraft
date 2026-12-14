use serde_json::json;

use crate::Session;

fn demo() -> Session {
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    s
}

#[test]
fn test_audio_detect_beats_and_meters() {
    let mut s = demo();
    let cid = s.active_comp_id().unwrap();

    // Test audio.meters
    let m = s.execute("audio.meters", json!({"comp": cid.0, "time": 0.5})).unwrap();
    assert!(m.get("leftPeakDb").is_some());
    assert!(m.get("rightPeakDb").is_some());
    assert!(m.get("leftRmsDb").is_some());
    assert!(m.get("rightRmsDb").is_some());

    // Test audio.detectBeats
    let b = s.execute("audio.detectBeats", json!({"comp": cid.0, "minBpm": 60, "maxBpm": 180, "createMarkers": true})).unwrap();
    let bpm = b["bpm"].as_f64().unwrap();
    assert!(bpm >= 60.0 && bpm <= 180.0, "BPM {bpm} in expected range");
    assert!(b.get("beats").is_some());
    assert!(b.get("downbeats").is_some());
}

#[test]
fn test_subtitles_import_and_export() {
    let mut s = Session::default();
    let c = s.execute("comp.new", json!({"name": "Sub Comp", "width": 1920, "height": 1080, "duration": 10.0})).unwrap();
    let cid = c["comp"].as_u64().unwrap();

    let srt_content = r#"1
00:00:01,000 --> 00:00:03,500
Hello, EffectCraft!

2
00:00:04,000 --> 00:00:06,250
Subtitles import and export test.
"#;

    let imported = s.execute("comp.importSubtitles", json!({
        "comp": cid,
        "content": srt_content,
        "fontSize": 52.0,
    })).unwrap();

    assert_eq!(imported["subtitles"].as_u64().unwrap(), 2);
    let layers = imported["layers"].as_array().unwrap();
    assert_eq!(layers.len(), 2);

    let tmp_path = std::env::temp_dir().join("test_export_subs.vtt").display().to_string();
    let exported = s.execute("comp.exportSubtitles", json!({
        "comp": cid,
        "path": tmp_path,
        "format": "vtt"
    })).unwrap();

    assert_eq!(exported["subtitles"].as_u64().unwrap(), 2);
    assert_eq!(exported["format"].as_str().unwrap(), "vtt");
    let _ = std::fs::remove_file(&tmp_path);
}

#[test]
fn test_autosave_defaults() {
    let s = Session::default();
    assert_eq!(s.prefs.auto_save.interval_minutes, 5, "Autosave interval default must be 5 minutes");
    assert!(s.prefs.auto_save.save_on_render_start, "save_on_render_start must be true by default");
}

#[test]
fn test_layer_slip_with_clamp_and_handles() {
    let mut s = demo();
    let cid = s.active_comp_id().unwrap();
    let comp = s.project.comp(cid).unwrap();
    let footage_layer = comp.layers.iter().find(|l| matches!(l.source, effectcraft_project::LayerSource::Footage { .. })).map(|l| l.id).unwrap();

    let res = s.execute("layer.slip", json!({
        "comp": cid.0,
        "layers": [footage_layer.0],
        "delta": 0.1,
        "clamp": true,
    })).unwrap();

    assert_eq!(res["requested"].as_f64().unwrap(), 0.1);
    let slipped = res["slipped"].as_array().unwrap();
    assert_eq!(slipped.len(), 1);
    assert!(slipped[0].get("sourceIn").is_some());
    assert!(slipped[0].get("sourceOut").is_some());
}
