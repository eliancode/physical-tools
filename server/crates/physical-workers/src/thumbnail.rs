//! The preview picture the printer shows for a file.
//!
//! The printer reads it from comment blocks at the top of the G-code. OrcaSlicer's GUI writes those blocks, its CLI
//! does not. This draws the plate (see `render`) in the sizes the machine preset asks for (`thumbnails`) and writes the
//! blocks the way the GUI does. A CC2 (fw 02.01.01.13) was seen to return such a picture for a file that has the block
//! and an error for one that has not (method 1045, 2026-12-19).

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::ImageFormat;
use std::io::Cursor;
use std::path::Path;

use crate::render;

/// Base64 characters per comment line, as Orca writes them.
const LINE: usize = 78;
/// The blocks go right after this line.
const AFTER: &[u8] = b"; HEADER_BLOCK_END\n";

/// Add the preview blocks to `gcode`. On an error `gcode` is left as it was.
pub fn embed(gcode: &mut Vec<u8>, project: &Path, machine: &str) -> Result<(), String> {
    let sizes = sizes(machine)?;
    if sizes.is_empty() {
        return Ok(());
    }
    let triangles = render::triangles(project)?;

    let mut blocks = String::new();
    for (width, height) in sizes {
        let mut png = Cursor::new(Vec::new());
        render::draw(&triangles, width, height)
            .write_to(&mut png, ImageFormat::Png)
            .map_err(|e| format!("could not encode the picture: {e}"))?;
        blocks.push_str(&block(width, height, &STANDARD.encode(png.into_inner())));
    }

    let at = gcode
        .windows(AFTER.len())
        .position(|w| w == AFTER)
        .map(|i| i + AFTER.len())
        .ok_or("the G-code has no header block")?;
    gcode.splice(at..at, blocks.into_bytes());
    Ok(())
}

/// The PNG `thumbnails` of the machine preset: arrays like `["144x144"]` or `["16x16/QOI", "640x480/PNG"]`, or a
/// comma-separated string like `"230x110/PNG"`. Non-PNG formats (e.g. QOI) are skipped. Empty when the preset asks
/// for no embedded G-code thumbnail.
fn sizes(machine: &str) -> Result<Vec<(u32, u32)>, String> {
    let preset: serde_json::Value =
        serde_json::from_str(machine).map_err(|e| format!("the machine preset: {e}"))?;
    let raw: Vec<&str> = match preset.get("thumbnails") {
        Some(serde_json::Value::Array(arr)) => arr.iter().filter_map(|v| v.as_str()).collect(),
        Some(serde_json::Value::String(s)) => s.split(',').collect(),
        _ => Vec::new(),
    };
    let sizes = raw
        .into_iter()
        .filter_map(|entry| {
            let entry = entry.trim();
            let (dims, fmt) = match entry.split_once('/') {
                Some((d, f)) => (d, Some(f)),
                None => (entry, None),
            };
            if fmt.is_some_and(|f| !f.eq_ignore_ascii_case("PNG")) {
                return None;
            }
            let (w, h) = dims.split_once('x')?;
            let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
            (w > 0 && h > 0).then_some((w, h))
        })
        .collect();
    Ok(sizes)
}

fn block(width: u32, height: u32, data: &str) -> String {
    let mut out = format!(
        "\n; THUMBNAIL_BLOCK_START\n\n;\n; thumbnail begin {width}x{height} {}\n",
        data.len()
    );
    // Base64 is ASCII, so every chunk is valid text.
    for line in data.as_bytes().chunks(LINE) {
        out.push_str("; ");
        out.push_str(&String::from_utf8_lossy(line));
        out.push('\n');
    }
    out.push_str("; thumbnail end\n; THUMBNAIL_BLOCK_END\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::tests::project;

    const MACHINE: &str = r#"{"thumbnails": ["144x144"]}"#;
    const GCODE: &str = "; HEADER_BLOCK_START\n; HEADER_BLOCK_END\nG28\n";

    #[test]
    fn the_picture_lands_after_the_header_at_the_preset_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut gcode = GCODE.as_bytes().to_vec();
        embed(&mut gcode, &project(dir.path()), MACHINE).unwrap();
        let text = String::from_utf8(gcode).unwrap();

        let (head, rest) = text.split_once("; thumbnail begin 144x144 ").unwrap();
        assert!(head.starts_with("; HEADER_BLOCK_START\n; HEADER_BLOCK_END\n"));
        let (length, rest) = rest.split_once('\n').unwrap();
        let (body, tail) = rest.split_once("; thumbnail end\n").unwrap();
        assert!(tail.ends_with("G28\n"));
        let data: String = body
            .lines()
            .map(|l| l.strip_prefix("; ").unwrap())
            .collect();
        assert_eq!(data.len(), length.parse::<usize>().unwrap());
        let png = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
        assert_eq!((png.width(), png.height()), (144, 144));
    }

    #[test]
    fn without_a_mesh_the_gcode_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut gcode = GCODE.as_bytes().to_vec();
        let project = dir.path().join("project.3mf");
        std::fs::write(&project, "not a zip").unwrap();
        let err = embed(&mut gcode, &project, MACHINE).unwrap_err();
        assert!(err.contains("unreadable"), "{err}");
        assert_eq!(gcode, GCODE.as_bytes());
    }

    #[test]
    fn string_and_suffixed_thumbnail_specs_work_and_missing_is_a_noop() {
        assert_eq!(
            sizes(r#"{"thumbnails": ["16x16/QOI", "640x480/PNG"]}"#).unwrap(),
            vec![(640, 480)]
        );
        assert_eq!(
            sizes(r#"{"thumbnails": "230x110/PNG"}"#).unwrap(),
            vec![(230, 110)]
        );
        assert!(sizes(r#"{}"#).unwrap().is_empty());
        let dir = tempfile::tempdir().unwrap();
        let mut gcode = GCODE.as_bytes().to_vec();
        embed(&mut gcode, &dir.path().join("missing.3mf"), "{}").unwrap();
        assert_eq!(gcode, GCODE.as_bytes());
    }
}
