//! CalculiX `.frd` results (ASCII): nodes, elements and the result blocks of every step.
//!
//! The format is fixed-width, and numbers often touch (`-1.23456E+02-4.56789E+01`), so every field is cut by its
//! column and never split on whitespace. An id is 5 columns wide in the short format (flag `0`) and 10 in the long
//! one (flag `1`, what CalculiX writes now). Binary files (flag `2`) are refused.

use crate::dataset::cell;
use crate::{Array, Dataset, ResultError, Step};
use std::collections::HashMap;
use std::path::Path;

/// The width of one value in a `.frd` line (`E12.5`).
const VALUE_WIDTH: usize = 12;
/// How many values fit on one `-1` or `-2` line of a result block.
const VALUES_PER_LINE: usize = 6;

/// Reads a CalculiX `.frd` file. The mesh comes from the node and element blocks. Result blocks that share a
/// `1PSTEP` step number, increment number and time become one step of the dataset, in file order. A file without
/// result blocks gives one step at time 0 with no arrays.
pub fn read_frd(path: &Path) -> Result<Dataset, ResultError> {
    let bytes = std::fs::read(path).map_err(|e| ResultError::io(path, e))?;
    // Lossy, so a binary file reaches the header check instead of failing on its first byte that is not UTF-8.
    let text = String::from_utf8_lossy(&bytes);
    let dataset = Parser::new(path, &text).parse()?;
    dataset.validate()?;
    Ok(dataset)
}

/// The VTK cell type and node count of a CalculiX element type (the number on an element's `-1` line). The corner
/// nodes come first in both numberings, so the nodes keep CalculiX's order.
fn element_type(code: u32) -> Option<(usize, u8)> {
    Some(match code {
        1 => (8, cell::HEXAHEDRON),
        2 => (6, cell::WEDGE),
        3 => (4, cell::TETRA),
        4 => (20, cell::QUADRATIC_HEXAHEDRON),
        5 => (15, cell::QUADRATIC_WEDGE),
        6 => (10, cell::QUADRATIC_TETRA),
        7 => (3, cell::TRIANGLE),
        8 => (6, cell::QUADRATIC_TRIANGLE),
        9 => (4, cell::QUAD),
        10 => (8, cell::QUADRATIC_QUAD),
        11 => (2, cell::LINE),
        12 => (3, cell::QUADRATIC_EDGE),
        _ => return None,
    })
}

/// The text in columns `start..end` of `line`, without blanks. Empty when the line is too short or the cut would
/// split a character, so a bad line gives an empty field and never a panic.
fn field(line: &str, start: usize, end: usize) -> &str {
    line.get(start..end).unwrap_or("").trim()
}

/// The `E` number in `text`. Fortran writes an exponent past 99 without the `E` (`1.00000+100`), which is read too.
fn number(text: &str) -> Option<f64> {
    if let Ok(value) = text.parse::<f64>() {
        return Some(value);
    }
    let at = text.rfind(['+', '-'])?;
    if at == 0 {
        return None;
    }
    let (mantissa, exponent) = text.split_at(at);
    format!("{mantissa}E{exponent}").parse().ok()
}

/// The step number and increment of a `1PSTEP` line, `1PSTEP <counter> <step> <increment>`. The counter only counts
/// the lines and is not used: each result block has a line of its own.
fn step_group(line: &str) -> (u64, u64) {
    let numbers: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|t| t.parse().ok())
        .collect();
    let step = numbers.get(1).copied().unwrap_or(0);
    let increment = numbers.get(2).copied().unwrap_or(0);
    (step, increment)
}

/// Walks the lines of one `.frd` text and builds the dataset. `pos` counts the lines read, so after a line is read
/// `pos` is its 1-based line number, which the error messages use.
struct Parser<'a> {
    path: &'a Path,
    lines: Vec<&'a str>,
    pos: usize,
    /// Columns per id, 5 or 10. Set by each node and element block.
    id_width: usize,
    saw_nodes: bool,
    /// The point index of each node id. Blocks name nodes by id, and points are numbered in file order.
    point_of: HashMap<u64, u32>,
    points: Vec<[f64; 3]>,
    cell_types: Vec<u8>,
    cell_offsets: Vec<usize>,
    connectivity: Vec<u32>,
    steps: Vec<Step>,
    /// The step number and increment of the current `1PSTEP` group.
    group: (u64, u64),
    /// The group and time of the step that the last result block went to. A block with the same key joins that step.
    last_key: Option<(u64, u64, u64)>,
}

impl<'a> Parser<'a> {
    fn new(path: &'a Path, text: &'a str) -> Self {
        Self {
            path,
            lines: text.lines().collect(),
            pos: 0,
            id_width: 10,
            saw_nodes: false,
            point_of: HashMap::new(),
            points: Vec::new(),
            cell_types: Vec::new(),
            cell_offsets: vec![0],
            connectivity: Vec::new(),
            steps: Vec::new(),
            group: (0, 0),
            last_key: None,
        }
    }

    /// Reads the blocks in order until the end line. Lines that start no block this reader uses (the `1C` and `1U`
    /// header lines, anything unknown) are skipped.
    fn parse(mut self) -> Result<Dataset, ResultError> {
        while let Some(line) = self.next_line() {
            if line.trim() == "9999" {
                return self.finish();
            }
            if line.starts_with("    2C") {
                self.node_block(line)?;
            } else if line.starts_with("    3C") {
                self.element_block(line)?;
            } else if line.starts_with("    1PSTEP") {
                self.group = step_group(line);
            } else if line.starts_with("  100C") {
                self.result_block(line)?;
            }
        }
        Err(ResultError::format(
            self.path,
            "the file has no end line (9999): it is truncated",
        ))
    }

    fn finish(mut self) -> Result<Dataset, ResultError> {
        if !self.saw_nodes {
            return Err(ResultError::format(
                self.path,
                "there is no node block (2C): this is not a CalculiX result file",
            ));
        }
        // A mesh without results is still useful: one step at time 0, with no arrays.
        if self.steps.is_empty() {
            self.steps.push(Step::default());
        }
        Ok(Dataset {
            points: self.points,
            cell_types: self.cell_types,
            cell_offsets: self.cell_offsets,
            connectivity: self.connectivity,
            polyhedra: Default::default(),
            steps: self.steps,
        })
    }

    /// The next line, or `None` at the end of the file.
    fn next_line(&mut self) -> Option<&'a str> {
        let line = self.lines.get(self.pos).copied()?;
        self.pos += 1;
        Some(line)
    }

    /// The next line inside a block. The file must not end here.
    fn line_in(&mut self, what: &str) -> Result<&'a str, ResultError> {
        match self.next_line() {
            Some(line) => Ok(line),
            None => Err(ResultError::format(
                self.path,
                format!("the file ends in the middle of {what}"),
            )),
        }
    }

    /// An error that names the line just read.
    fn error(&self, detail: impl std::fmt::Display) -> ResultError {
        ResultError::format(self.path, format!("line {}: {detail}", self.pos))
    }

    /// The count and the id width of a `2C` or `3C` header. The last two numbers on the line are the count and the
    /// format flag. Returns the count and the width.
    fn block_header(&self, header: &str) -> Result<(usize, usize), ResultError> {
        let tokens: Vec<&str> = header.split_whitespace().collect();
        let (count, flag) = match tokens.as_slice() {
            [.., count, flag] => (count.parse::<usize>().ok(), flag.parse::<u32>().ok()),
            _ => (None, None),
        };
        match (count, flag) {
            (Some(count), Some(0)) => Ok((count, 5)),
            (Some(count), Some(1)) => Ok((count, 10)),
            (Some(_), Some(2)) => Err(ResultError::format(
                self.path,
                "binary .frd is not supported; configure the solver to write ASCII .frd output",
            )),
            (Some(_), Some(other)) => Err(self.error(format!(
                "format flag {other} is not known (0 short, 1 long)"
            ))),
            _ => Err(self.error(format!(
                "this block header has no count and format flag: `{}`",
                header.trim()
            ))),
        }
    }

    /// The id in columns 4 onwards of a `-1` or `-2` line, read with the current id width.
    fn id_at(&self, line: &str, what: &str) -> Result<u64, ResultError> {
        let text = line
            .get(3..3 + self.id_width)
            .ok_or_else(|| self.error(format!("{what} is too short")))?
            .trim();
        text.parse()
            .map_err(|_| self.error(format!("{what} has no id (`{text}`)")))
    }

    /// The `E12.5` value that starts at column `start`. The whole 12 columns must be on the line.
    fn number_at(&self, line: &str, start: usize, what: &str) -> Result<f64, ResultError> {
        let text = line
            .get(start..start + VALUE_WIDTH)
            .ok_or_else(|| self.error(format!("{what} is too short")))?
            .trim();
        number(text).ok_or_else(|| self.error(format!("`{text}` in {what} is not a number")))
    }

    /// A node block: a `-1` line per node (id, then x, y, z), closed by `-3`.
    fn node_block(&mut self, header: &str) -> Result<(), ResultError> {
        let (count, width) = self.block_header(header)?;
        if !self.steps.is_empty() {
            return Err(
                self.error("a node block comes after the results: a file must have one mesh")
            );
        }
        self.id_width = width;
        self.saw_nodes = true;
        let mut read = 0;
        loop {
            let line = self.line_in("a node block")?;
            if line.starts_with(" -3") {
                break;
            }
            if !line.starts_with(" -1") {
                return Err(
                    self.error("expected a node line (` -1`) or the end of the block (` -3`)")
                );
            }
            let id = self.id_at(line, "a node line")?;
            let base = 3 + width;
            let x = self.number_at(line, base, "a node line")?;
            let y = self.number_at(line, base + VALUE_WIDTH, "a node line")?;
            let z = self.number_at(line, base + 2 * VALUE_WIDTH, "a node line")?;
            if self.point_of.contains_key(&id) {
                return Err(self.error(format!("node {id} is listed twice")));
            }
            let index = u32::try_from(self.points.len())
                .map_err(|_| self.error("the mesh has more nodes than a 32-bit point id allows"))?;
            self.point_of.insert(id, index);
            self.points.push([x, y, z]);
            read += 1;
        }
        if read != count {
            return Err(self.error(format!(
                "the node block says {count} nodes but lists {read}"
            )));
        }
        Ok(())
    }

    /// An element block: a `-1` line per element (id, type, group, material), then its node ids on `-2` lines.
    /// The group and material are not used. The node ids are read until the element has all the nodes its type
    /// needs, so the number of ids per line does not matter.
    fn element_block(&mut self, header: &str) -> Result<(), ResultError> {
        let (count, width) = self.block_header(header)?;
        self.id_width = width;
        let mut read = 0;
        loop {
            let line = self.line_in("an element block")?;
            if line.starts_with(" -3") {
                break;
            }
            if !line.starts_with(" -1") {
                return Err(
                    self.error("expected an element line (` -1`) or the end of the block (` -3`)")
                );
            }
            let id = self.id_at(line, "an element line")?;
            let code: u32 = field(line, 3 + width, 3 + width + 5)
                .parse()
                .map_err(|_| self.error(format!("element {id} has no type")))?;
            let Some((needed, kind)) = element_type(code) else {
                return Err(self.error(format!(
                    "element {id} has type {code}, which is not a CalculiX element type"
                )));
            };
            let mut nodes: Vec<u32> = Vec::with_capacity(needed);
            while nodes.len() < needed {
                let line = self.line_in("the node list of an element")?;
                if !line.starts_with(" -2") {
                    return Err(self.error(format!(
                        "element {id} needs {needed} nodes: expected a node line (` -2`)"
                    )));
                }
                let mut k = 0;
                while nodes.len() < needed && 3 + (k + 1) * width <= line.len() {
                    let text = field(line, 3 + k * width, 3 + (k + 1) * width);
                    let node: u64 = text.parse().map_err(|_| {
                        self.error(format!(
                            "element {id} has a node id that is not a number (`{text}`)"
                        ))
                    })?;
                    let index = *self.point_of.get(&node).ok_or_else(|| {
                        self.error(format!(
                            "element {id} uses node {node}, which is not in the node block"
                        ))
                    })?;
                    nodes.push(index);
                    k += 1;
                }
            }
            self.connectivity.extend_from_slice(&nodes);
            self.cell_types.push(kind);
            self.cell_offsets.push(self.connectivity.len());
            read += 1;
        }
        if read != count {
            return Err(self.error(format!(
                "the element block says {count} elements but lists {read}"
            )));
        }
        Ok(())
    }

    /// A `  100C` line starts a result block: its step value, then the array's name and components (`-4` and `-5`
    /// lines), then one value line per node, closed by `-3`. Components named `ALL` are computed by CalculiX and
    /// have no values, so they are not counted.
    fn result_block(&mut self, header: &str) -> Result<(), ResultError> {
        if !self.saw_nodes {
            return Err(self.error("a result block comes before the node block"));
        }
        // The step value follows the 5-character code after `100CL`: `  100CL  101 1.000000000 ...`.
        let time = header
            .get(12..)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(number)
            .ok_or_else(|| self.error("this result block has no step value"))?;
        let key = (self.group.0, self.group.1, time.to_bits());
        if self.last_key != Some(key) {
            self.steps.push(Step {
                time,
                ..Step::default()
            });
            self.last_key = Some(key);
        }
        let step = self.steps.len() - 1;

        let line = self.line_in("a result block")?;
        if !line.starts_with(" -4") {
            return Err(self.error("expected a result name line (` -4`)"));
        }
        let name = field(line, 5, 13).to_string();
        let components: usize = line
            .get(13..)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|t| t.parse().ok())
            .ok_or_else(|| self.error(format!("result `{name}` has no component count")))?;
        let mut values_per_node = 0;
        for _ in 0..components {
            let line = self.line_in("a result block")?;
            if !line.starts_with(" -5") {
                return Err(self.error(format!(
                    "result `{name}`: expected a component line (` -5`)"
                )));
            }
            if field(line, 5, 13) != "ALL" {
                values_per_node += 1;
            }
        }

        // Nodes the block does not list keep NaN.
        let mut values = if values_per_node > 0 {
            vec![f64::NAN; self.points.len() * values_per_node]
        } else {
            Vec::new()
        };
        loop {
            let line = self.line_in("a result block")?;
            if line.starts_with(" -3") {
                break;
            }
            if !line.starts_with(" -1") {
                return Err(self.error(format!(
                    "result `{name}`: expected a value line (` -1`) or the end of the block (` -3`)"
                )));
            }
            let id = self.id_at(line, "a value line")?;
            let index = *self.point_of.get(&id).ok_or_else(|| {
                self.error(format!(
                    "result `{name}` has node {id}, which is not in the node block"
                ))
            })?;
            // The first values are on the `-1` line; the rest of a node's values are on `-2` lines.
            let mut got = 0;
            let mut current = line;
            while got < values_per_node {
                let mut k = 0;
                while got < values_per_node && k < VALUES_PER_LINE {
                    let start = 3 + self.id_width + k * VALUE_WIDTH;
                    let value = self.number_at(current, start, "a value line")?;
                    if let Some(slot) = values.get_mut(index as usize * values_per_node + got) {
                        *slot = value;
                    }
                    got += 1;
                    k += 1;
                }
                if got < values_per_node {
                    current = self.line_in("a result block")?;
                    if !current.starts_with(" -2") {
                        return Err(self.error(format!(
                            "node {id} of `{name}` has {values_per_node} values: expected a continuation line (` -2`)"
                        )));
                    }
                }
            }
        }

        if values_per_node > 0
            && let Some(current) = self.steps.get_mut(step)
        {
            // A block with the same name replaces an earlier one in the same step.
            current.point_data.retain(|a| a.name != name);
            current
                .point_data
                .push(Array::new(name, values_per_node, values));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value as CalculiX writes it in an `E12.5` field: `-1.00000E+00`, right-justified in 12 columns.
    fn e12(v: f64) -> String {
        let s = format!("{v:.5E}");
        let (mantissa, exp) = s.split_once('E').unwrap();
        let exp: i32 = exp.parse().unwrap();
        format!("{:>12}", format!("{mantissa}E{exp:+03}"))
    }

    /// A node block with the given id width (5 short, 10 long).
    fn node_block(width: usize, nodes: &[(u64, [f64; 3])]) -> String {
        let flag = if width == 10 { 1 } else { 0 };
        let mut out = format!("    2C{:>30}{:>6}\n", nodes.len(), flag);
        for (id, p) in nodes {
            out += &format!(" -1{id:>width$}{}{}{}\n", e12(p[0]), e12(p[1]), e12(p[2]));
        }
        out + " -3\n"
    }

    /// An element block: `(id, type, nodes)`. The node lines hold as many ids as CalculiX fits per line.
    fn element_block(width: usize, elements: &[(u64, u32, Vec<u64>)]) -> String {
        let flag = if width == 10 { 1 } else { 0 };
        let per_line = if width == 10 { 8 } else { 15 };
        let mut out = format!("    3C{:>30}{:>6}\n", elements.len(), flag);
        for (id, kind, nodes) in elements {
            out += &format!(" -1{id:>width$}{kind:>5}{:>5}{:>5}\n", 0, 1);
            for chunk in nodes.chunks(per_line) {
                out += " -2";
                for n in chunk {
                    out += &format!("{n:>width$}");
                }
                out += "\n";
            }
        }
        out + " -3\n"
    }

    /// A `1PSTEP` line for step `step` and increment `increment`.
    fn step_line(step: u64, increment: u64) -> String {
        format!("    1PSTEP{:>30}{step:>12}{increment:>12}\n", 1)
    }

    /// A result block. `rows` holds the values of each listed node, in the order of the non-`ALL` components.
    /// Values past six go on `-2` lines.
    fn result_block(
        width: usize,
        time: f64,
        name: &str,
        comps: &[&str],
        rows: &[(u64, Vec<f64>)],
    ) -> String {
        let mut out = format!(
            "  100CL  101 {time:<12.9}{:>10}                     0    1           1\n",
            rows.len()
        );
        out += &format!(" -4  {name:<8}{:>5}    1\n", comps.len());
        for c in comps {
            out += &format!(" -5  {c:<8}    1    2    0    0\n");
        }
        for (id, vals) in rows {
            for (i, chunk) in vals.chunks(VALUES_PER_LINE).enumerate() {
                let marker = if i == 0 {
                    format!(" -1{id:>width$}")
                } else {
                    format!(" -2{:width$}", "")
                };
                out += &marker;
                for v in chunk {
                    out += &e12(*v);
                }
                out += "\n";
            }
        }
        out + " -3\n"
    }

    /// Joins the pieces of a file with the header lines and the end line.
    fn frd(parts: &[String]) -> String {
        let mut out = String::from("    1C\n    1UUSER\n");
        for p in parts {
            out += p;
        }
        out + " 9999\n"
    }

    /// Writes `text` into a fresh temporary directory and reads it with [`read_frd`].
    fn read(text: &str) -> Result<Dataset, ResultError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.frd");
        std::fs::write(&path, text).unwrap();
        read_frd(&path)
    }

    /// Reads `text` without the file, for the sweeps over every cut of a file.
    fn parse_text(text: &str) -> Result<Dataset, ResultError> {
        Parser::new(Path::new("test.frd"), text).parse()
    }

    fn assert_close(actual: &[f64], expected: &[f64]) {
        assert_eq!(actual.len(), expected.len(), "{actual:?} vs {expected:?}");
        for (a, e) in actual.iter().zip(expected) {
            assert!((a - e).abs() < 1e-9, "{actual:?} vs {expected:?}");
        }
    }

    /// The eight corners of a unit cube, in the order of a VTK hexahedron.
    fn cube() -> Vec<(u64, [f64; 3])> {
        let p = [
            [0., 0., 0.],
            [1., 0., 0.],
            [1., 1., 0.],
            [0., 1., 0.],
            [0., 0., 1.],
            [1., 0., 1.],
            [1., 1., 1.],
            [0., 1., 1.],
        ];
        p.iter()
            .enumerate()
            .map(|(i, c)| ((i + 1) as u64, *c))
            .collect()
    }

    #[test]
    fn a_long_format_brick_with_two_steps() {
        let elements = vec![(1, 1, (1..=8).collect::<Vec<u64>>())];
        let disp = |n: u64, k: f64| {
            vec![
                k * 0.01 * n as f64,
                k * 0.02 * n as f64,
                -k * 0.03 * n as f64,
            ]
        };
        let all_nodes: Vec<(u64, Vec<f64>)> = (1..=8).map(|n| (n, disp(n, 1.0))).collect();
        let doubled: Vec<(u64, Vec<f64>)> = (1..=8).map(|n| (n, disp(n, 2.0))).collect();
        // Node 8 is missing from STRESS, so its values must be NaN.
        let stress: Vec<(u64, Vec<f64>)> = (1..=7).map(|n| (n, vec![n as f64; 6])).collect();
        let comps = ["D1", "D2", "D3", "ALL"];
        let text = frd(&[
            node_block(10, &cube()),
            element_block(10, &elements),
            step_line(1, 1),
            result_block(10, 0.5, "DISP", &comps, &all_nodes),
            step_line(1, 1),
            result_block(
                10,
                0.5,
                "STRESS",
                &["SXX", "SYY", "SZZ", "SXY", "SYZ", "SZX"],
                &stress,
            ),
            step_line(1, 2),
            result_block(10, 1.0, "DISP", &comps, &doubled),
        ]);

        let ds = read(&text).unwrap();
        assert_eq!(ds.points.len(), 8);
        assert_eq!(ds.points[6], [1., 1., 1.]);
        assert_eq!(ds.cell_types, vec![cell::HEXAHEDRON]);
        assert_eq!(ds.cell(0), &[0, 1, 2, 3, 4, 5, 6, 7]);

        // Blocks 1 and 2 share a step number, increment and time, so they are one step. Block 3 is a new step.
        assert_eq!(ds.steps.len(), 2);
        assert_eq!(ds.steps[0].time, 0.5);
        assert_eq!(ds.steps[1].time, 1.0);
        assert_eq!(ds.steps[0].point_data.len(), 2);
        assert_eq!(ds.steps[1].point_data.len(), 1);

        let d = ds.point_array(0, "DISP").unwrap();
        assert_eq!(d.components, 3);
        assert_eq!(d.len(), 8);
        assert_close(d.tuple(7), &[0.08, 0.16, -0.24]);

        let s = ds.point_array(0, "STRESS").unwrap();
        assert_eq!(s.components, 6);
        assert_close(s.tuple(0), &[1., 1., 1., 1., 1., 1.]);
        assert_close(s.tuple(6), &[7., 7., 7., 7., 7., 7.]);
        assert!(s.tuple(7).iter().all(|v| v.is_nan()));

        let d2 = ds.point_array(1, "DISP").unwrap();
        assert_close(d2.tuple(7), &[0.16, 0.32, -0.48]);
    }

    #[test]
    fn short_format_tetra10_with_touching_values() {
        let nodes: Vec<(u64, [f64; 3])> = (1..=12).map(|n| (n, [n as f64, 0., 0.])).collect();
        let elements = vec![
            (1, 6, (1..=10).collect::<Vec<u64>>()),
            (2, 6, (3..=12).collect::<Vec<u64>>()),
        ];
        let rows: Vec<(u64, Vec<f64>)> = (1..=12)
            .map(|n| {
                let n = n as f64;
                (n as u64, vec![-n, -2.0 * n, -3.0 * n])
            })
            .collect();
        let text = frd(&[
            node_block(5, &nodes),
            element_block(5, &elements),
            step_line(1, 1),
            result_block(5, 1.0, "DISP", &["D1", "D2", "D3", "ALL"], &rows),
        ]);
        // `e12(-1.0)` is `-1.00000E+00`, which fills all 12 columns, so the values touch in the file.
        assert!(text.contains("-1.00000E+00-2.00000E+00-3.00000E+00"));

        let ds = read(&text).unwrap();
        assert_eq!(
            ds.cell_types,
            vec![cell::QUADRATIC_TETRA, cell::QUADRATIC_TETRA]
        );
        assert_eq!(ds.cell(0), &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(ds.cell(1), &[2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        let d = ds.point_array(0, "DISP").unwrap();
        assert_close(d.tuple(0), &[-1., -2., -3.]);
        assert_close(d.tuple(11), &[-12., -24., -36.]);
    }

    #[test]
    fn more_than_six_components_continue_on_a_second_line() {
        let tet = vec![(1, 3, vec![1, 2, 3, 4])];
        let rows: Vec<(u64, Vec<f64>)> = (1..=4)
            .map(|n| (n, (1..=8).map(|c| (c * n) as f64).collect()))
            .collect();
        let comps = ["C1", "C2", "C3", "C4", "C5", "C6", "C7", "C8"];
        let text = frd(&[
            node_block(
                10,
                &[
                    (1, [0., 0., 0.]),
                    (2, [1., 0., 0.]),
                    (3, [0., 1., 0.]),
                    (4, [0., 0., 1.]),
                ],
            ),
            element_block(10, &tet),
            step_line(1, 1),
            result_block(10, 1.0, "EQ", &comps, &rows),
        ]);
        let ds = read(&text).unwrap();
        assert_eq!(ds.cell_types, vec![cell::TETRA]);
        let eq = ds.point_array(0, "EQ").unwrap();
        assert_eq!(eq.components, 8);
        // Node 3 is point 2; its component c is c * 3.
        assert_close(eq.tuple(2), &[3., 6., 9., 12., 15., 18., 21., 24.]);
    }

    #[test]
    fn node_ids_need_not_be_consecutive() {
        let nodes = vec![
            (10, [0., 0., 0.]),
            (20, [1., 0., 0.]),
            (30, [0., 1., 0.]),
            (40, [0., 0., 1.]),
        ];
        // The element lists the nodes in another order than the node block, so the cell must follow the element.
        let elements = vec![(7, 3, vec![40, 10, 30, 20])];
        let rows = vec![(30, vec![3., 0., 0.]), (10, vec![1., 0., 0.])];
        let text = frd(&[
            node_block(10, &nodes),
            element_block(10, &elements),
            step_line(1, 1),
            result_block(10, 1.0, "DISP", &["D1", "D2", "D3", "ALL"], &rows),
        ]);
        let ds = read(&text).unwrap();
        assert_eq!(ds.points[2], [0., 1., 0.]);
        assert_eq!(ds.cell(0), &[3, 0, 2, 1]);
        let d = ds.point_array(0, "DISP").unwrap();
        assert_close(d.tuple(2), &[3., 0., 0.]);
        // Node 10 (point 0) is listed; nodes 20 and 40 are not, so they stay NaN.
        assert_close(d.tuple(0), &[1., 0., 0.]);
        assert!(d.tuple(1).iter().all(|v| v.is_nan()));
        assert!(d.tuple(3).iter().all(|v| v.is_nan()));
    }

    #[test]
    fn a_mesh_without_results_is_one_step_at_time_zero() {
        let text = frd(&[
            node_block(10, &cube()),
            element_block(10, &[(1, 1, (1..=8).collect())]),
        ]);
        let ds = read(&text).unwrap();
        assert_eq!(ds.steps.len(), 1);
        assert_eq!(ds.steps[0].time, 0.0);
        assert!(ds.steps[0].point_data.is_empty());
    }

    #[test]
    fn a_binary_file_is_refused_by_name() {
        let text = "    1C\n    2C                            20     2\n 9999\n";
        let err = read(text).unwrap_err().to_string();
        assert!(err.contains("binary .frd is not supported"), "{err}");
    }

    #[test]
    fn an_unknown_element_type_names_the_element() {
        let text = frd(&[
            node_block(10, &cube()),
            element_block(10, &[(12, 17, (1..=8).collect())]),
        ]);
        let err = read(&text).unwrap_err().to_string();
        assert!(err.contains("element 12 has type 17"), "{err}");
    }

    #[test]
    fn a_short_line_is_an_error_with_its_line_number() {
        let text =
            "    2C                             1     1\n -1         1 0.00000E+00\n -3\n 9999\n";
        let err = read(text).unwrap_err().to_string();
        assert!(err.contains("line 2") && err.contains("too short"), "{err}");
    }

    #[test]
    fn a_value_that_is_not_a_number_is_an_error() {
        let text = "    2C                             1     1\n -1         1 0.00000E+00 0.00000E+00 0.0000XE+00\n -3\n 9999\n";
        let err = read(text).unwrap_err().to_string();
        assert!(err.contains("not a number"), "{err}");
    }

    #[test]
    fn a_file_without_its_end_line_is_truncated() {
        let text = frd(&[
            node_block(10, &cube()),
            element_block(10, &[(1, 1, (1..=8).collect())]),
        ]);
        let cut = text.trim_end().len() - " 9999".len();
        let err = read(&text[..cut]).unwrap_err().to_string();
        assert!(err.contains("truncated"), "{err}");
    }

    #[test]
    fn every_cut_of_a_file_is_an_error_and_never_a_panic() {
        let text = frd(&[
            node_block(10, &cube()),
            element_block(10, &[(1, 1, (1..=8).collect())]),
            step_line(1, 1),
            result_block(
                10,
                1.0,
                "DISP",
                &["D1", "D2", "D3", "ALL"],
                &(1..=8)
                    .map(|n| (n, vec![0.5, 0.25, -0.125]))
                    .collect::<Vec<_>>(),
            ),
        ]);
        assert!(parse_text(&text).is_ok());
        // Every prefix that lacks the end line must fail. None may panic.
        let end = text.len() - " 9999\n".len();
        for cut in 0..end {
            if let Some(prefix) = text.get(..cut) {
                assert!(
                    parse_text(prefix).is_err(),
                    "prefix of {cut} bytes read as a file"
                );
            }
        }
    }

    #[test]
    fn bytes_that_are_not_text_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("junk.frd");
        std::fs::write(&path, [0xffu8, 0xfe, 0x00, 0x9c, b'\n', 0xff, 0x80]).unwrap();
        assert!(read_frd(&path).is_err());
    }

    #[test]
    fn numbers_parse_with_and_without_the_e() {
        assert_eq!(number("-1.00000E+00"), Some(-1.0));
        assert_eq!(number("1.00000+100"), Some(1e100));
        assert_eq!(number("-6.16655-104"), Some(-6.16655e-104));
        assert_eq!(number("x"), None);
        assert_eq!(number(""), None);
    }

    #[test]
    fn the_cantilever_from_ccx_reads_as_one_step() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/frd/cantilever.frd");
        let ds = read_frd(&path).unwrap();
        assert_eq!(ds.points.len(), 20);
        assert_eq!(ds.cell_types, vec![cell::HEXAHEDRON; 4]);
        assert_eq!(ds.steps.len(), 1);
        assert_eq!(ds.steps[0].time, 1.0);
        let names: Vec<&str> = ds.steps[0]
            .point_data
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(names, ["DISP", "STRESS", "ERROR"]);
        // The clamped end (node 1) does not move; the tip (node 5) moves down under the load.
        let d = ds.point_array(0, "DISP").unwrap();
        assert_close(d.tuple(0), &[0., 0., 0.]);
        assert_close(d.tuple(4), &[-1.46013e-3, -1.01366e-5, -8.09213e-3]);
    }
}
