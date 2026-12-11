//! The preview picture the printer shows for a file.
//!
//! The printer reads it from comment blocks at the top of the G-code. OrcaSlicer's GUI writes those blocks, its CLI
//! does not: it only renders the plate into the project 3MF. This takes that render, scales it to the sizes the
//! machine preset asks for (`thumbnails`) and writes the blocks the way the GUI does.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::ImageFormat;
use image::imageops::FilterType;
use std::io::{Cursor, Read};
use std::path::Path;

/// Where the project 3MF keeps the plate's render.
const RENDER: &str = "Metadata/plate_1.png";
/// Base64 characters per comment line, as Orca writes them.
const LINE: usize = 78;
/// The blocks go right after this line.
const AFTER: &[u8] = b"; HEADER_BLOCK_END\n";

/// Add the preview blocks to `gcode`. On an error `gcode` is left as it was.
pub fn embed(gcode: &mut Vec<u8>, project: &Path, machine: &str) -> Result<(), String> {
    let sizes = sizes(machine)?;
    let render = render(project)?;
    let render = image::load_from_memory_with_format(&render, ImageFormat::Png)
        .map_err(|e| format!("{RENDER} is not a PNG: {e}"))?;

    let mut blocks = String::new();
    for (width, height) in sizes {
        let mut png = Cursor::new(Vec::new());
        render
            .resize_exact(width, height, FilterType::Lanczos3)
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

/// The `thumbnails` of the machine preset, such as `["144x144"]`.
fn sizes(machine: &str) -> Result<Vec<(u32, u32)>, String> {
    let preset: serde_json::Value =
        serde_json::from_str(machine).map_err(|e| format!("the machine preset: {e}"))?;
    let sizes: Vec<(u32, u32)> = preset
        .get("thumbnails")
        .and_then(|t| t.as_array())
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let (w, h) = s.as_str()?.split_once('x')?;
            let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
            (w > 0 && h > 0).then_some((w, h))
        })
        .collect();
    if sizes.is_empty() {
        return Err("the machine preset asks for no thumbnail size".into());
    }
    Ok(sizes)
}

fn render(project: &Path) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(project).map_err(|e| format!("no project 3MF: {e}"))?;
    let mut zip =
        zip::ZipArchive::new(file).map_err(|e| format!("the project 3MF is unreadable: {e}"))?;
    let mut entry = zip
        .by_name(RENDER)
        .map_err(|_| format!("OrcaSlicer rendered no {RENDER} (it needs a display)"))?;
    let mut png = Vec::new();
    entry
        .read_to_end(&mut png)
        .map_err(|e| format!("could not read {RENDER}: {e}"))?;
    Ok(png)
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
    use std::io::Write;

    const MACHINE: &str = r#"{"thumbnails": ["144x144"]}"#;
    const GCODE: &str = "; HEADER_BLOCK_START\n; HEADER_BLOCK_END\nG28\n";

    fn project(dir: &Path, entry: &str) -> std::path::PathBuf {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(512, 512)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let path = dir.join("project.3mf");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        zip.start_file(entry, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&png.into_inner()).unwrap();
        zip.finish().unwrap();
        path
    }

    #[test]
    fn the_render_lands_after_the_header_at_the_preset_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut gcode = GCODE.as_bytes().to_vec();
        embed(&mut gcode, &project(dir.path(), RENDER), MACHINE).unwrap();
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
    fn without_a_render_the_gcode_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut gcode = GCODE.as_bytes().to_vec();
        let project = project(dir.path(), "Metadata/other.png");
        let err = embed(&mut gcode, &project, MACHINE).unwrap_err();
        assert!(err.contains(RENDER), "{err}");
        assert_eq!(gcode, GCODE.as_bytes());
    }
}
