//! The 3D preview: G-code layers and pages, STL pages.

use physical_gcode::preview::{PathType, PreviewError, gcode_page, parse_gcode_layers, stl_page};
use serde_json::Value;

const CUBE: &str = include_str!("fixtures/cube_cc2_pla.gcode");

fn size(v: &Value) -> usize {
    serde_json::to_string(v).unwrap().len()
}

fn page_count(gcode: &str) -> usize {
    let mut p = 0;
    loop {
        match gcode_page(gcode, p) {
            Ok(v) => match v["next_page"].as_u64() {
                Some(_) => p += 1,
                None => return p + 1,
            },
            Err(PreviewError::NoSuchPage(_, n)) => return n,
            Err(e) => panic!("unexpected {e}"),
        }
    }
}

#[test]
fn cube_fixture_layers() {
    let layers = parse_gcode_layers(CUBE);
    assert_eq!(layers.len(), 20, "one layer per ;LAYER_CHANGE");
    assert!(
        (layers[0].z - 0.2).abs() < 1e-9,
        "first layer z is {}",
        layers[0].z
    );
    assert!((layers[19].z - 4.0).abs() < 1e-9);
    for (i, l) in layers.iter().enumerate() {
        assert_eq!(l.index, i);
    }
    let types: Vec<PathType> = layers
        .iter()
        .flat_map(|l| l.paths.iter().map(|p| p.t))
        .collect();
    assert!(types.contains(&PathType::Wall));
    assert!(types.contains(&PathType::Infill));
    assert!(types.contains(&PathType::Travel));
    // Start G-code (Custom) is not part of any layer.
    assert!(!types.contains(&PathType::Other));
    // Trailing end-sequence travel is dropped; the last layer still has the top surface.
    assert!(layers[19].paths.iter().any(|p| p.t == PathType::Infill));
}

#[test]
fn cube_fixture_pages_parse_and_stay_small() {
    let mut p = 0;
    let mut total_layers = 0;
    let mut sizes = Vec::new();
    loop {
        let v = gcode_page(CUBE, p).expect("page exists");
        let text = serde_json::to_string(&v).unwrap();
        assert!(text.len() < 200_000, "page {p} is {} bytes", text.len());
        sizes.push(text.len());
        let back: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(back["kind"], "gcode");
        assert_eq!(back["page"], p);
        assert_eq!(back["layer_count"], 20);
        assert_eq!(back["bed"]["x"], 256);
        assert_eq!(back["bed"]["y"], 256);
        total_layers += back["layers"].as_array().unwrap().len();
        match v["next_page"].as_u64() {
            Some(n) => p = n as usize,
            None => break,
        }
    }
    assert_eq!(total_layers, 20, "pages carry every layer once");
    eprintln!("cube fixture: {} page(s), sizes {:?}", sizes.len(), sizes);
    let first = gcode_page(CUBE, 0).unwrap();
    let pt = &first["layers"][0]["paths"][0]["pts"];
    assert!(
        pt.as_array().unwrap().len() >= 2 && pt.as_array().unwrap().len().is_multiple_of(2),
        "pts is flat x,y pairs"
    );
}

#[test]
fn no_such_page_past_the_end() {
    let pages = page_count(CUBE);
    match gcode_page(CUBE, pages + 5) {
        Err(PreviewError::NoSuchPage(p, n)) => {
            assert_eq!(p, pages + 5);
            assert_eq!(n, pages);
        }
        other => panic!("expected NoSuchPage, got {other:?}"),
    }
}

/// A square-wave layer: many extrusions so the page budget is exercised.
fn big_gcode(layers: usize) -> String {
    let mut s = String::from(";TYPE:Custom\nG28\nM83\nG92 E0\n");
    let mut e = 0.0;
    for l in 0..layers {
        let z = 0.2 * (l + 1) as f64;
        s.push_str(&format!(
            ";LAYER_CHANGE\n;Z:{z:.1}\n;TYPE:Outer wall\nG1 Z{z:.1} F1200\n"
        ));
        s.push_str("G1 X1.000 Y1.000 F30000\n");
        for i in 0..1500 {
            let x = if i % 2 == 0 { 200.0 } else { 1.0 } + (i as f64) * 0.0001;
            let y = 1.0 + (i as f64) * 0.13;
            e += 0.05;
            s.push_str(&format!("G1 X{x:.3} Y{y:.3} E{e:.5}\n"));
        }
    }
    s.push_str(";EXECUTABLE_BLOCK_END\n");
    s
}

#[test]
fn big_gcode_pages_chain_and_fit() {
    let g = big_gcode(40);
    let layers = parse_gcode_layers(&g);
    assert_eq!(layers.len(), 40);
    let pages = page_count(&g);
    assert!(pages > 1, "expected several pages, got {pages}");
    let mut seen = Vec::new();
    let mut p = 0;
    loop {
        let v = gcode_page(&g, p).unwrap();
        assert!(size(&v) < 200_000, "page {p} is {} bytes", size(&v));
        for l in v["layers"].as_array().unwrap() {
            seen.push(l["index"].as_u64().unwrap());
        }
        match v["next_page"].as_u64() {
            Some(n) => p = n as usize,
            None => break,
        }
    }
    assert_eq!(seen, (0..40).collect::<Vec<u64>>());
}

#[test]
fn relative_and_absolute_e_agree() {
    let rel = "\
;TYPE:Outer wall
G90
M83
G1 Z0.2 F1200
G1 X0 Y0 F6000
G1 X10 Y0 E1
G1 X20 Y0 E1
G1 X20 Y20 E1
G1 X50 Y50
";
    let abs = "\
;TYPE:Outer wall
G90
M82
G92 E0
G1 Z0.2 F1200
G1 X0 Y0 F6000
G1 X10 Y0 E1
G1 X20 Y0 E2
G1 X20 Y20 E3
G1 X50 Y50
";
    let a = parse_gcode_layers(rel);
    let b = parse_gcode_layers(abs);
    assert_eq!(a, b);
    assert_eq!(a.len(), 1);
    assert!((a[0].z - 0.2).abs() < 1e-9);
    let paths = &a[0].paths;
    assert_eq!(paths.len(), 2, "one wall polyline, then one travel");
    assert_eq!(paths[0].t, PathType::Wall);
    assert_eq!(
        paths[0].pts,
        vec![[0.0, 0.0], [10.0, 0.0], [20.0, 0.0], [20.0, 20.0]]
    );
    assert_eq!(paths[1].t, PathType::Travel);
    assert_eq!(paths[1].pts, vec![[20.0, 20.0], [50.0, 50.0]]);
}

#[test]
fn g92_resets_absolute_e() {
    let g = "\
;TYPE:Sparse infill
M82
G92 E0
G1 Z0.2
G1 X10 E5
G92 E0
G1 X20 E1
";
    let layers = parse_gcode_layers(g);
    assert_eq!(layers.len(), 1);
    assert_eq!(layers[0].paths[0].t, PathType::Infill);
    assert_eq!(
        layers[0].paths[0].pts,
        vec![[0.0, 0.0], [10.0, 0.0], [20.0, 0.0]]
    );
}

#[test]
fn decimation_and_rounding() {
    let g = "\
;TYPE:Outer wall
M83
G1 Z0.2
G1 X0 Y0 F6000
G1 X0.1 Y0 E0.1
G1 X0.2 Y0 E0.1
G1 X0.4 Y0 E0.1
G1 X0.5 Y0 E0.1
G1 X1.23456 Y0 E0.1
";
    let layers = parse_gcode_layers(g);
    let pts = &layers[0].paths[0].pts;
    // 0.1 and 0.2 are too close to the start, 0.5 too close to 0.4; the last point is always kept.
    assert_eq!(pts, &vec![[0.0, 0.0], [0.4, 0.0], [1.23, 0.0]]);
}

#[test]
fn layers_from_z_without_comments() {
    let g = "\
G90
M83
G1 Z0.2
G1 X10 E1
G1 Z0.4
G1 X20 E1
G1 X30 E1
";
    let layers = parse_gcode_layers(g);
    assert_eq!(layers.len(), 2);
    assert!((layers[1].z - 0.4).abs() < 1e-9);
}

#[test]
fn non_ascii_lines_and_bom_do_not_panic() {
    let g = "\u{FEFF}g90\nm83\nü_unknown\ng1 Z0.2\ng1 X10 Y0 E1\n";
    let layers = parse_gcode_layers(g);
    assert_eq!(layers.len(), 1);
    assert_eq!(layers[0].paths[0].pts, vec![[0.0, 0.0], [10.0, 0.0]]);
}

fn cube_triangles() -> Vec<[[f32; 3]; 3]> {
    let c = |i: usize| -> [f32; 3] {
        [
            (i & 1) as f32 * 20.0,
            ((i >> 1) & 1) as f32 * 20.0,
            ((i >> 2) & 1) as f32 * 20.0,
        ]
    };
    let idx = [
        [0, 2, 1],
        [1, 2, 3],
        [4, 5, 6],
        [5, 7, 6],
        [0, 1, 5],
        [0, 5, 4],
        [2, 6, 7],
        [2, 7, 3],
        [0, 4, 6],
        [0, 6, 2],
        [1, 3, 7],
        [1, 7, 5],
    ];
    idx.iter().map(|t| [c(t[0]), c(t[1]), c(t[2])]).collect()
}

fn binary_stl(tris: &[[[f32; 3]; 3]], header: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 80];
    out[..header.len()].copy_from_slice(header);
    out.extend_from_slice(&(tris.len() as u32).to_le_bytes());
    for t in tris {
        out.extend_from_slice(&[0u8; 12]);
        for v in t {
            for c in v {
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
        out.extend_from_slice(&[0u8; 2]);
    }
    out
}

fn ascii_stl(tris: &[[[f32; 3]; 3]]) -> Vec<u8> {
    let mut s = String::from("solid cube\n");
    for t in tris {
        s.push_str("  facet normal 0 0 0\n    outer loop\n");
        for v in t {
            s.push_str(&format!("      vertex {} {} {}\n", v[0], v[1], v[2]));
        }
        s.push_str("    endloop\n  endfacet\n");
    }
    s.push_str("endsolid cube\n");
    s.into_bytes()
}

#[test]
fn binary_cube_stl() {
    let bin = binary_stl(&cube_triangles(), b"binary header");
    let v = stl_page(&bin, 0).unwrap();
    assert_eq!(v["kind"], "model");
    assert_eq!(v["triangle_count"], 12);
    assert_eq!(v["next_page"], Value::Null);
    assert_eq!(v["bbox"]["min"], serde_json::json!([0.0, 0.0, 0.0]));
    assert_eq!(v["bbox"]["max"], serde_json::json!([20.0, 20.0, 20.0]));
    assert_eq!(v["positions"].as_array().unwrap().len(), 12 * 9);
}

#[test]
fn binary_stl_with_solid_header_is_still_binary() {
    let bin = binary_stl(&cube_triangles(), b"solid exported by a CAD tool");
    let v = stl_page(&bin, 0).unwrap();
    assert_eq!(v["triangle_count"], 12);
}

#[test]
fn ascii_cube_stl_matches_binary() {
    let tris = cube_triangles();
    let v = stl_page(&ascii_stl(&tris), 0).unwrap();
    let b = stl_page(&binary_stl(&tris, b""), 0).unwrap();
    assert_eq!(v["triangle_count"], 12);
    assert_eq!(v["bbox"], b["bbox"]);
    assert_eq!(v["positions"], b["positions"]);
}

#[test]
fn bad_stl_inputs() {
    assert!(matches!(
        stl_page(b"short", 0),
        Err(PreviewError::BadInput(_))
    ));
    let mut bin = binary_stl(&cube_triangles(), b"");
    bin.truncate(bin.len() - 3);
    assert!(matches!(stl_page(&bin, 0), Err(PreviewError::BadInput(_))));
    let ascii = b"solid x\n vertex 1 2\nendsolid\n";
    assert!(matches!(stl_page(ascii, 0), Err(PreviewError::BadInput(_))));
}

#[test]
fn stl_20000_triangles_three_pages() {
    let base = cube_triangles();
    let tris: Vec<[[f32; 3]; 3]> = (0..20_000)
        .map(|i| {
            let t = base[i % 12];
            let d = (i % 100) as f32;
            t.map(|v| v.map(|c| c + d))
        })
        .collect();
    let bin = binary_stl(&tris, b"");
    let mut counts = Vec::new();
    let mut p = 0;
    loop {
        let v = stl_page(&bin, p).unwrap();
        assert_eq!(v["triangle_count"], 20_000);
        assert_eq!(v["bbox"]["min"], serde_json::json!([0.0, 0.0, 0.0]));
        counts.push(v["positions"].as_array().unwrap().len() / 9);
        assert!(serde_json::to_string(&v).unwrap().len() < 200_000);
        match v["next_page"].as_u64() {
            Some(n) => p = n as usize,
            None => break,
        }
    }
    assert_eq!(counts.iter().sum::<usize>(), 20_000);
    assert_eq!(counts.len(), 8);
    assert!(matches!(
        stl_page(&bin, 8),
        Err(PreviewError::NoSuchPage(8, 8))
    ));
}
