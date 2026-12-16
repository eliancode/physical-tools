//! VTK readers: XML unstructured grids (`.vtu`) and poly data (`.vtp`), legacy `.vtk` files, and the two time-series
//! wrappers (`.pvd` collections and `.series` JSON).
//!
//! Every file becomes one [`Dataset`], with values read as `f64`. Compression is read only as zlib: LZ4 and LZMA
//! files are refused with a message that says to write them again. Readers check the data against the rules of
//! the format, so a broken file fails with a message instead of a panic.

use crate::dataset::{Array, Step, cell};
use crate::{Dataset, ResultError};
use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use quick_xml::NsReader;
use quick_xml::events::{BytesStart, Event};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

/// A reader's failure, as the message that the public function wraps with the file's path.
type Res<T> = Result<T, String>;

/// The largest whole number an `f64` holds exactly (2^53). Indices and ids above it are not read.
const MAX_INDEX: f64 = 9_007_199_254_740_992.0;

/// Reads a `.vtu` or `.vtp` file into a one-step dataset at time 0. Pieces are joined into one mesh. Binary data may be
/// inline or appended, base64 or raw, zlib-compressed or not, in either byte order.
pub fn read_xml(path: &Path) -> Result<Dataset, ResultError> {
    let bytes = std::fs::read(path).map_err(|e| ResultError::io(path, e))?;
    let ds = parse_xml(&bytes).map_err(|d| ResultError::format(path, d))?;
    ds.validate()?;
    Ok(ds)
}

/// Reads a legacy `.vtk` file (ASCII or BINARY; UNSTRUCTURED_GRID or POLYDATA) into a one-step dataset at time 0.
pub fn read_legacy(path: &Path) -> Result<Dataset, ResultError> {
    let bytes = std::fs::read(path).map_err(|e| ResultError::io(path, e))?;
    let ds = parse_legacy(&bytes).map_err(|d| ResultError::format(path, d))?;
    ds.validate()?;
    Ok(ds)
}

/// Reads a ParaView `.pvd` collection: every listed file, in time order, as the steps of one dataset.
pub fn read_pvd(path: &Path) -> Result<Dataset, ResultError> {
    let bytes = std::fs::read(path).map_err(|e| ResultError::io(path, e))?;
    let entries = parse_pvd(&bytes).map_err(|d| ResultError::format(path, d))?;
    series_steps(path.parent().unwrap_or(Path::new("")), entries)
}

/// Reads a VTK `.series` file (`{"file-series-version": "1.0", "files": [{"name", "time"}]}`) like a `.pvd`.
pub fn read_series(path: &Path) -> Result<Dataset, ResultError> {
    let bytes = std::fs::read(path).map_err(|e| ResultError::io(path, e))?;
    let entries = parse_series(&bytes).map_err(|d| ResultError::format(path, d))?;
    series_steps(path.parent().unwrap_or(Path::new("")), entries)
}

// ---------- time series ----------

/// Reads each listed file (names relative to `base`) and joins them in time order. The time of each file is the one the
/// collection gives, not the one in the file.
fn series_steps(base: &Path, mut entries: Vec<(String, f64)>) -> Result<Dataset, ResultError> {
    if entries.is_empty() {
        return Err(ResultError::Invalid("the series lists no files".into()));
    }
    entries.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut parts = Vec::with_capacity(entries.len());
    for (name, time) in entries {
        let file = base.join(&name);
        let ext = file
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let mut d = match ext.as_deref() {
            Some("vtu" | "vtp") => read_xml(&file)?,
            Some("vtk") => read_legacy(&file)?,
            _ => {
                return Err(ResultError::format(
                    &file,
                    "only .vtu, .vtp and .vtk files can be steps of a series",
                ));
            }
        };
        for s in &mut d.steps {
            s.time = time;
        }
        parts.push(d);
    }
    Dataset::concat_steps(parts)
}

/// The `(file, time)` entries of a `.pvd`, for part 0 only (or the one without a part attribute).
fn parse_pvd(bytes: &[u8]) -> Res<Vec<(String, f64)>> {
    let doc = parse_dom(bytes)?;
    let root = doc.child("VTKFile").ok_or("it has no VTKFile element")?;
    if root.attr("type") != Some("Collection") {
        return Err("it is not a ParaView Collection".into());
    }
    let mut sets = Vec::new();
    collect(root, "DataSet", &mut sets);
    let mut out = Vec::new();
    for s in sets {
        if s.attr("part").is_some_and(|p| p.trim() != "0") {
            continue;
        }
        let file = s.attr("file").ok_or("a DataSet has no file attribute")?;
        let time = s
            .attr("timestep")
            .ok_or_else(|| format!("DataSet `{file}` has no timestep"))?;
        let time = time.trim().parse::<f64>().map_err(|_| {
            format!("DataSet `{file}` has the timestep `{time}`, which is not a number")
        })?;
        out.push((file.to_string(), check_time(time, file)?));
    }
    if out.is_empty() {
        return Err("it lists no part-0 DataSet".into());
    }
    Ok(out)
}

/// The `(file, time)` entries of a `.series` file.
fn parse_series(bytes: &[u8]) -> Res<Vec<(String, f64)>> {
    let doc: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("it is not JSON: {e}"))?;
    let files = doc
        .get("files")
        .and_then(|f| f.as_array())
        .ok_or("it has no `files` list")?;
    let mut out = Vec::new();
    for f in files {
        let name = f
            .get("name")
            .and_then(|n| n.as_str())
            .ok_or("a file entry has no `name`")?;
        let time = f
            .get("time")
            .and_then(|t| t.as_f64())
            .ok_or_else(|| format!("`{name}` has no numeric `time`"))?;
        out.push((name.to_string(), check_time(time, name)?));
    }
    Ok(out)
}

/// Refuses a time that cannot order the steps.
fn check_time(time: f64, file: &str) -> Res<f64> {
    if time.is_finite() {
        Ok(time)
    } else {
        Err(format!("`{file}` has a time that is not finite"))
    }
}

/// Every element called `name` below `node`, in document order.
fn collect<'a>(node: &'a Node, name: &str, out: &mut Vec<&'a Node>) {
    for c in &node.children {
        if c.name == name {
            out.push(c);
        }
        collect(c, name, out);
    }
}

// ---------- XML tree ----------

/// An XML element: its name, its attributes, the text directly inside it and its child elements.
#[derive(Default)]
struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    text: Vec<u8>,
    children: Vec<Node>,
}

impl Node {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }
}

/// Parses XML into a tree under a made-up root. Elements still open at the end are closed, so a file cut short still
/// parses; the readers then fail on whatever is missing.
fn parse_dom(xml: &[u8]) -> Res<Node> {
    let text = std::str::from_utf8(xml).map_err(|_| "the XML is not UTF-8".to_string())?;
    let mut reader = NsReader::from_str(text);
    let mut stack = vec![Node::default()];
    loop {
        match reader
            .read_event()
            .map_err(|e| format!("the XML is broken: {e}"))?
        {
            Event::Start(e) => stack.push(element(&e)?),
            Event::Empty(e) => {
                stack.push(element(&e)?);
                close(&mut stack)?;
            }
            Event::End(_) => close(&mut stack)?,
            Event::Text(t) => append_text(&mut stack, &t.into_inner()),
            Event::CData(t) => append_text(&mut stack, &t.into_inner()),
            Event::Eof => break,
            _ => {}
        }
    }
    while stack.len() > 1 {
        close(&mut stack)?;
    }
    stack.pop().ok_or_else(|| "the XML has no root".to_string())
}

/// The element a start tag opens, without its children or text.
fn element(e: &BytesStart) -> Res<Node> {
    let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
    let mut attrs = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(|err| format!("<{name}> has a bad attribute: {err}"))?;
        let key = String::from_utf8_lossy(a.key.as_ref()).into_owned();
        let value = a
            .unescape_value()
            .map_err(|err| format!("<{name} {key}> has a bad value: {err}"))?
            .into_owned();
        attrs.push((key, value));
    }
    Ok(Node {
        name,
        attrs,
        ..Default::default()
    })
}

/// Closes the element on top of the stack and adds it to its parent.
fn close(stack: &mut Vec<Node>) -> Res<()> {
    if stack.len() < 2 {
        return Err("a closing tag has no opening tag".into());
    }
    let node = stack.pop().ok_or("a closing tag has no opening tag")?;
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    }
    Ok(())
}

fn append_text(stack: &mut [Node], bytes: &[u8]) {
    if let Some(top) = stack.last_mut() {
        top.text.extend_from_slice(bytes);
    }
}

// ---------- XML binary layout ----------

/// What a VTK XML file holds: unstructured cells (`.vtu`) or poly data (`.vtp`).
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Grid,
    Poly,
}

/// The byte layout that every binary array in one file shares, from the root element.
#[derive(Clone, Copy)]
struct Layout {
    /// Size of each header word in bytes: 4 for `UInt32`, 8 for `UInt64`.
    header: usize,
    big_endian: bool,
    zlib: bool,
}

/// The bytes that array offsets point into: raw bytes, or base64 text with its whitespace removed.
#[derive(Clone, Copy)]
enum Store<'a> {
    Raw(&'a [u8]),
    Base64(&'a [u8]),
}

/// The `AppendedData` section of a file.
enum Appended<'a> {
    Raw(&'a [u8]),
    Base64(Vec<u8>),
}

impl Appended<'_> {
    fn store(&self) -> Store<'_> {
        match self {
            Appended::Raw(b) => Store::Raw(b),
            Appended::Base64(t) => Store::Base64(t),
        }
    }
}

/// What every array reader needs: the appended data (if the file has any) and the file's byte layout.
struct Ctx<'a> {
    appended: Option<Store<'a>>,
    lay: Layout,
}

/// Splits a file with an `AppendedData` section into the XML before it and the section. The XML is parsed without the
/// section, because raw binary is not XML. The section starts after the first `_` past its tag.
fn split_appended(bytes: &[u8]) -> Res<(&[u8], Option<Appended<'_>>)> {
    let Some(start) = find(bytes, b"<AppendedData", 0) else {
        return Ok((bytes, None));
    };
    let tag_end = find(bytes, b">", start).ok_or("the AppendedData tag is not closed")?;
    let base64 = find(&bytes[start..tag_end], b"base64", 0).is_some();
    let marker = find(bytes, b"_", tag_end + 1)
        .ok_or("the AppendedData section has no `_` before its data")?;
    let end = rfind(bytes, b"</AppendedData>")
        .filter(|&e| e > marker)
        .unwrap_or(bytes.len());
    let data = &bytes[marker + 1..end];
    let appended = if base64 {
        Appended::Base64(strip_ws(data))
    } else {
        Appended::Raw(data)
    };
    Ok((&bytes[..start], Some(appended)))
}

/// Where `needle` first occurs in `hay` at or after `from`.
fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let tail = hay.get(from..)?;
    tail.windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Where `needle` last occurs in `hay`.
fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

/// The bytes without any whitespace, which is what base64 text looks like once a writer has wrapped it.
fn strip_ws(text: &[u8]) -> Vec<u8> {
    text.iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect()
}

/// The numeric types of a DataArray (`Int8` … `Float64`).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Num {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    F32,
    F64,
}

impl Num {
    /// The type named by an XML DataArray. `None` for `String` and for anything else that is not a number.
    fn xml(name: &str) -> Option<Num> {
        Some(match name {
            "Int8" => Num::I8,
            "UInt8" => Num::U8,
            "Int16" => Num::I16,
            "UInt16" => Num::U16,
            "Int32" => Num::I32,
            "UInt32" => Num::U32,
            "Int64" => Num::I64,
            "UInt64" => Num::U64,
            "Float32" => Num::F32,
            "Float64" => Num::F64,
            _ => return None,
        })
    }

    /// The type named in a legacy `.vtk` file (`float`, `unsigned_char`, `vtktypeint64`, ...). Longs are 8 bytes.
    fn legacy(name: &str) -> Option<Num> {
        Some(match name.to_ascii_lowercase().as_str() {
            "char" => Num::I8,
            "unsigned_char" => Num::U8,
            "short" => Num::I16,
            "unsigned_short" => Num::U16,
            "int" => Num::I32,
            "unsigned_int" => Num::U32,
            "long" | "vtktypeint64" => Num::I64,
            "unsigned_long" | "vtktypeuint64" => Num::U64,
            "float" => Num::F32,
            "double" => Num::F64,
            _ => return None,
        })
    }

    fn size(self) -> usize {
        match self {
            Num::I8 | Num::U8 => 1,
            Num::I16 | Num::U16 => 2,
            Num::I32 | Num::U32 | Num::F32 => 4,
            Num::I64 | Num::U64 | Num::F64 => 8,
        }
    }

    /// One value from exactly `size()` bytes.
    fn read(self, c: &[u8], big: bool) -> f64 {
        macro_rules! get {
            ($t:ty) => {{
                let a = arr::<{ std::mem::size_of::<$t>() }>(c);
                (if big {
                    <$t>::from_be_bytes(a)
                } else {
                    <$t>::from_le_bytes(a)
                }) as f64
            }};
        }
        match self {
            Num::I8 => c.first().map_or(0.0, |&b| f64::from(b as i8)),
            Num::U8 => c.first().map_or(0.0, |&b| f64::from(b)),
            Num::I16 => get!(i16),
            Num::U16 => get!(u16),
            Num::I32 => get!(i32),
            Num::U32 => get!(u32),
            Num::I64 => get!(i64),
            Num::U64 => get!(u64),
            Num::F32 => get!(f32),
            Num::F64 => get!(f64),
        }
    }
}

/// The first `N` bytes of `c`, padded with zeros if it is shorter. Callers pass exactly `N` bytes.
fn arr<const N: usize>(c: &[u8]) -> [u8; N] {
    let mut a = [0u8; N];
    for (d, s) in a.iter_mut().zip(c) {
        *d = *s;
    }
    a
}

/// Reads `bytes` as values of `num`. Fails if the byte count is not a whole number of values.
fn decode_values(bytes: &[u8], num: Num, big: bool) -> Res<Vec<f64>> {
    let size = num.size();
    if !bytes.len().is_multiple_of(size) {
        return Err(format!(
            "{} bytes are not a whole number of {size}-byte values",
            bytes.len()
        ));
    }
    Ok(bytes.chunks_exact(size).map(|c| num.read(c, big)).collect())
}

/// Reads whitespace-separated numbers.
fn ascii_values(text: &[u8]) -> Res<Vec<f64>> {
    let text = std::str::from_utf8(text).map_err(|_| "the values are not text".to_string())?;
    text.split_ascii_whitespace()
        .map(|t| {
            t.parse::<f64>()
                .map_err(|_| format!("`{t}` is not a number"))
        })
        .collect()
}

/// A checked sum of two offsets or lengths.
fn plus(a: usize, b: usize) -> Res<usize> {
    a.checked_add(b)
        .ok_or_else(|| "a data offset is too large".to_string())
}

/// `len` items of `s` from `start`. Fails if the data is shorter, which is how a cut-short file shows.
fn take<T>(s: &[T], start: usize, len: usize) -> Res<&[T]> {
    let end = plus(start, len)?;
    s.get(start..end).ok_or_else(|| {
        format!(
            "the data ends early: {len} more needed at {start}, but there are {} in all",
            s.len()
        )
    })
}

/// A header word as a count of bytes or blocks, refusing values that do not fit `usize`.
fn len_of(v: u64) -> Res<usize> {
    usize::try_from(v).map_err(|_| format!("a size of {v} is too large"))
}

/// An unsigned integer of 4 or 8 bytes in the file's byte order.
fn read_uint(b: &[u8], big: bool) -> u64 {
    let mut v = 0u64;
    if big {
        for &x in b {
            v = (v << 8) | u64::from(x);
        }
    } else {
        for &x in b.iter().rev() {
            v = (v << 8) | u64::from(x);
        }
    }
    v
}

/// Base64 length of `bytes` bytes: whole groups of four characters.
fn b64_len(bytes: usize) -> usize {
    bytes.div_ceil(3).saturating_mul(4)
}

/// Decodes base64 leniently: padding and trailing bits are not checked, because writers differ.
fn b64_decode(text: &[u8]) -> Res<Vec<u8>> {
    let config = GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent);
    GeneralPurpose::new(&alphabet::STANDARD, config)
        .decode(text)
        .map_err(|e| format!("the base64 is bad: {e}"))
}

/// The bytes of one array in an uncompressed file: a header holding the byte count, then the data. Base64 text holds
/// either the header and the data as one stream, or as two groups that are each padded on their own.
fn plain_bytes(store: Store, start: usize, lay: Layout) -> Res<Vec<u8>> {
    let hs = lay.header;
    match store {
        Store::Raw(b) => {
            let n = len_of(read_uint(take(b, start, hs)?, lay.big_endian))?;
            Ok(take(b, plus(start, hs)?, n)?.to_vec())
        }
        Store::Base64(t) => {
            let head_chars = b64_len(hs);
            let first = b64_decode(take(t, start, head_chars)?)?;
            if first.len() == hs {
                // Separate groups: the header decodes to exactly its own size.
                let n = len_of(read_uint(&first, lay.big_endian))?;
                let data = b64_decode(take(t, plus(start, head_chars)?, b64_len(n))?)?;
                if data.len() != n {
                    return Err(format!(
                        "the data is {} bytes, but its header says {n}",
                        data.len()
                    ));
                }
                Ok(data)
            } else {
                // One stream: the first group holds the start of the header and the data.
                let n = len_of(read_uint(take(first.as_slice(), 0, hs)?, lay.big_endian))?;
                let all = b64_decode(take(t, start, b64_len(plus(hs, n)?))?)?;
                Ok(take(all.as_slice(), hs, n)?.to_vec())
            }
        }
    }
}

/// The bytes of one array in a zlib-compressed file. The compression header (block count, block size, size of the
/// last block, then each block's compressed size) comes first, then the blocks. A last block size of 0 means the
/// last block is full.
fn zlib_bytes(store: Store, start: usize, lay: Layout) -> Res<Vec<u8>> {
    let hs = lay.header;
    let big = lay.big_endian;
    let (head, blocks_at) = match store {
        Store::Raw(b) => {
            let nb = len_of(read_uint(take(b, start, hs)?, big))?;
            let head_len = head_size(nb, hs)?;
            (take(b, start, head_len)?.to_vec(), plus(start, head_len)?)
        }
        Store::Base64(t) => {
            let first = b64_decode(take(t, start, b64_len(3 * hs))?)?;
            let nb = len_of(read_uint(take(first.as_slice(), 0, hs)?, big))?;
            let head_len = head_size(nb, hs)?;
            let head = b64_decode(take(t, start, b64_len(head_len))?)?;
            if head.len() != head_len {
                return Err("the compression header is cut short".into());
            }
            (head, plus(start, b64_len(head_len))?)
        }
    };
    let head = head.as_slice();
    let nb = len_of(read_uint(take(head, 0, hs)?, big))?;
    let block_size = len_of(read_uint(take(head, hs, hs)?, big))?;
    let last = len_of(read_uint(take(head, 2 * hs, hs)?, big))?;
    let mut sizes = Vec::with_capacity(nb.min(1 << 16));
    for i in 0..nb {
        sizes.push(len_of(read_uint(take(head, (3 + i) * hs, hs)?, big))?);
    }
    let total = sizes
        .iter()
        .try_fold(0usize, |acc, &s| acc.checked_add(s))
        .ok_or("the block sizes are too large")?;
    let blocks = match store {
        Store::Raw(b) => take(b, blocks_at, total)?.to_vec(),
        Store::Base64(t) => {
            let d = b64_decode(take(t, blocks_at, b64_len(total))?)?;
            take(d.as_slice(), 0, total)?.to_vec()
        }
    };
    let mut out = Vec::new();
    let mut at = 0;
    for (i, &size) in sizes.iter().enumerate() {
        let want = if i + 1 == nb && last != 0 {
            last
        } else {
            block_size
        };
        let comp = take(blocks.as_slice(), at, size)?;
        let mut buf = Vec::new();
        // The reader is capped at one byte past the block size, so a bad block cannot run on.
        flate2::read::ZlibDecoder::new(comp)
            .take((want as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| format!("block {} does not decompress: {e}", i + 1))?;
        if buf.len() != want {
            return Err(format!(
                "block {} decompresses to {} bytes, need {want}",
                i + 1,
                buf.len()
            ));
        }
        out.extend_from_slice(&buf);
        at += size;
    }
    Ok(out)
}

/// Bytes of a compression header with `nb` blocks: three words, then one word per block.
fn head_size(nb: usize, hs: usize) -> Res<usize> {
    3usize
        .checked_add(nb)
        .and_then(|n| n.checked_mul(hs))
        .ok_or_else(|| "the block count is too large".to_string())
}

/// The bytes of one array, decompressed if the file is compressed.
fn array_bytes(store: Store, start: usize, lay: Layout) -> Res<Vec<u8>> {
    if lay.zlib {
        zlib_bytes(store, start, lay)
    } else {
        plain_bytes(store, start, lay)
    }
}

/// One numeric DataArray: its name, its components per tuple and its values.
struct Arr {
    name: String,
    comps: usize,
    values: Vec<f64>,
}

impl Arr {
    /// The same array as the dataset stores it.
    fn into_array(self) -> Array {
        Array::new(self.name, self.comps, self.values)
    }
}

/// Reads one DataArray. Returns `None` for arrays that are not numeric (String, or no type). Names missing from the
/// file become `array1`, `array2`, ... in the order they appear within their element.
fn read_array(node: &Node, ctx: &Ctx, unnamed: &mut usize) -> Res<Option<Arr>> {
    let Some(num) = node.attr("type").and_then(Num::xml) else {
        return Ok(None);
    };
    let name = match node.attr("Name") {
        Some(n) => n.to_string(),
        None => {
            *unnamed += 1;
            format!("array{unnamed}")
        }
    };
    let comps = match node.attr("NumberOfComponents") {
        None => 1,
        Some(s) => match s.trim().parse::<usize>() {
            Ok(c) if c > 0 => c,
            _ => return Err(format!("`{name}` has a bad NumberOfComponents `{s}`")),
        },
    };
    let values = match node.attr("format").unwrap_or("ascii") {
        "ascii" => ascii_values(&node.text).map_err(|e| format!("`{name}`: {e}"))?,
        "binary" => {
            let text = strip_ws(&node.text);
            let bytes = array_bytes(Store::Base64(&text), 0, ctx.lay)
                .map_err(|e| format!("`{name}`: {e}"))?;
            decode_values(&bytes, num, ctx.lay.big_endian).map_err(|e| format!("`{name}`: {e}"))?
        }
        "appended" => {
            let store = ctx
                .appended
                .ok_or_else(|| format!("`{name}` is appended, but the file has no AppendedData"))?;
            let offset = node
                .attr("offset")
                .and_then(|s| s.trim().parse::<usize>().ok())
                .ok_or_else(|| format!("`{name}` has no valid offset"))?;
            let bytes =
                array_bytes(store, offset, ctx.lay).map_err(|e| format!("`{name}`: {e}"))?;
            decode_values(&bytes, num, ctx.lay.big_endian).map_err(|e| format!("`{name}`: {e}"))?
        }
        other => {
            return Err(format!(
                "`{name}` has the format `{other}`, which is not ascii, binary or appended"
            ));
        }
    };
    if values.len() % comps != 0 {
        return Err(format!(
            "`{name}` has {} values, which is not a multiple of its {comps} components",
            values.len()
        ));
    }
    Ok(Some(Arr {
        name,
        comps,
        values,
    }))
}

/// Every numeric DataArray directly inside `node`, in order.
fn read_arrays(node: &Node, ctx: &Ctx) -> Res<Vec<Arr>> {
    let mut unnamed = 0;
    let mut out = Vec::new();
    for c in node.children.iter().filter(|c| c.name == "DataArray") {
        if let Some(a) = read_array(c, ctx, &mut unnamed)? {
            out.push(a);
        }
    }
    Ok(out)
}

/// The array called `name` in `element`, which must have it.
fn need<'a>(arrays: &'a [Arr], element: &str, name: &str) -> Res<&'a Arr> {
    arrays
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("{element} has no `{name}` array"))
}

/// A value that must be a whole, non-negative index.
fn index_value(v: f64, what: &str) -> Res<usize> {
    if v.fract() == 0.0 && (0.0..=MAX_INDEX).contains(&v) {
        Ok(v as usize)
    } else {
        Err(format!(
            "{what} has the value {v}, which is not a valid index"
        ))
    }
}

/// Every value of `a` as an index.
fn index_list(a: &Arr, what: &str) -> Res<Vec<usize>> {
    a.values.iter().map(|&v| index_value(v, what)).collect()
}

/// A point id as the `u32` the dataset stores.
fn to_u32(v: usize) -> Res<u32> {
    u32::try_from(v).map_err(|_| format!("the point id {v} is too large"))
}

/// A cell type from a value in a file.
fn type_byte(v: f64) -> Res<u8> {
    if v.fract() == 0.0 && (0.0..=255.0).contains(&v) {
        Ok(v as u8)
    } else {
        Err(format!("`{v}` is not a VTK cell type"))
    }
}

/// The cells of one piece, numbered from its own points.
#[derive(Default)]
struct PieceData {
    points: Vec<[f64; 3]>,
    cell_types: Vec<u8>,
    /// Starts at 0; `cell_offsets[i + 1]` is where cell `i` ends in `connectivity`.
    cell_offsets: Vec<usize>,
    connectivity: Vec<u32>,
    /// Faces of each polyhedron, keyed by the cell's index within the piece.
    polyhedra: BTreeMap<u32, Vec<Vec<u32>>>,
    point_data: Vec<Arr>,
    cell_data: Vec<Arr>,
}

/// Reads one Piece. Its arrays must match the points and cells it has.
fn read_piece(piece: &Node, kind: Kind, ctx: &Ctx) -> Res<PieceData> {
    let points_node = piece.child("Points").ok_or("it has no Points")?;
    let points = read_arrays(points_node, ctx)?;
    let first = points
        .first()
        .ok_or("the Points element has no numeric array")?;
    if first.comps != 3 {
        return Err(format!(
            "the Points array has {} components, need 3",
            first.comps
        ));
    }
    let mut p = PieceData {
        points: first.values.as_chunks::<3>().0.to_vec(),
        cell_offsets: vec![0],
        ..Default::default()
    };
    match kind {
        Kind::Grid => read_grid_cells(piece, ctx, &mut p)?,
        Kind::Poly => read_poly_cells(piece, ctx, &mut p)?,
    }
    p.point_data = data_arrays(piece, "PointData", ctx, p.points.len())?;
    p.cell_data = data_arrays(piece, "CellData", ctx, p.cell_types.len())?;
    Ok(p)
}

/// The cells of a `.vtu` piece: connectivity, offsets and types, with polyhedron faces where the file has them.
fn read_grid_cells(piece: &Node, ctx: &Ctx, p: &mut PieceData) -> Res<()> {
    let cells = piece.child("Cells").ok_or("it has no Cells")?;
    let arrays = read_arrays(cells, ctx)?;
    let conn = index_list(need(&arrays, "Cells", "connectivity")?, "connectivity")?;
    let offsets = index_list(need(&arrays, "Cells", "offsets")?, "offsets")?;
    let types = need(&arrays, "Cells", "types")?;
    if types.values.len() != offsets.len() {
        return Err(format!(
            "Cells has {} types but {} offsets",
            types.values.len(),
            offsets.len()
        ));
    }
    let faces = match arrays.iter().find(|a| a.name == "faces") {
        Some(a) => Some(index_list(a, "faces")?),
        None => None,
    };
    let face_ends = arrays.iter().find(|a| a.name == "faceoffsets");
    let mut prev = 0;
    let mut face_at = 0;
    for (i, (&end, &t)) in offsets.iter().zip(&types.values).enumerate() {
        let ids = conn.get(prev..end).ok_or_else(|| {
            format!(
                "cell {i} uses connectivity {prev}..{end}, but the connectivity has {} entries",
                conn.len()
            )
        })?;
        let t = type_byte(t)?;
        if t == cell::POLYHEDRON {
            let faces = faces
                .as_deref()
                .ok_or("a polyhedron cell has no faces array")?;
            let ends = face_ends.ok_or("a polyhedron cell has no faceoffsets array")?;
            let fe_value = *ends
                .values
                .get(i)
                .ok_or("the faceoffsets array is too short")?;
            let fe = index_value(fe_value, "faceoffsets")?;
            let range = faces.get(face_at..fe).ok_or_else(|| {
                format!(
                    "cell {i}: its faces end at {fe}, but the faces array has {} entries",
                    faces.len()
                )
            })?;
            let list = parse_faces(range, ids).map_err(|e| format!("cell {i}: {e}"))?;
            p.polyhedra.insert(to_u32(i)?, list);
            face_at = fe;
        }
        push_cell(p, ids, t)?;
        prev = end;
    }
    Ok(())
}

/// Splits one polyhedron's faces: a face count, then for each face its point count and its point ids. Every face
/// point must be one of the cell's points.
fn parse_faces(f: &[usize], cell_ids: &[usize]) -> Res<Vec<Vec<u32>>> {
    let count = *f.first().ok_or("a polyhedron has no faces")?;
    let mut faces = Vec::new();
    let mut at = 1;
    for _ in 0..count {
        let n = *f.get(at).ok_or("the faces of a polyhedron end early")?;
        let start = at + 1;
        let end = plus(start, n)?;
        let ids = f
            .get(start..end)
            .ok_or("the faces of a polyhedron end early")?;
        if let Some(bad) = ids.iter().find(|id| !cell_ids.contains(id)) {
            return Err(format!(
                "a face uses point {bad}, which is not one of the cell's points"
            ));
        }
        faces.push(
            ids.iter()
                .map(|&id| to_u32(id))
                .collect::<Res<Vec<u32>>>()?,
        );
        at = end;
    }
    if at != f.len() {
        return Err(format!(
            "the faces take {at} entries, but the range has {}",
            f.len()
        ));
    }
    Ok(faces)
}

/// Adds one cell to a piece.
fn push_cell(p: &mut PieceData, ids: &[usize], kind: u8) -> Res<()> {
    for &id in ids {
        p.connectivity.push(to_u32(id)?);
    }
    p.cell_types.push(kind);
    p.cell_offsets.push(p.connectivity.len());
    Ok(())
}

/// The kinds of cells in a `.vtp` file, in the order VTK stores them.
#[derive(Clone, Copy)]
enum PolyKind {
    Vert,
    Line,
    Poly,
    Strip,
}

/// The VTK cell type of a poly-data cell with `points` points.
fn poly_type(kind: PolyKind, points: usize) -> Res<u8> {
    Ok(match (kind, points) {
        (PolyKind::Vert, 0) => return Err("a vertex cell has no points".into()),
        (PolyKind::Vert, 1) => cell::VERTEX,
        (PolyKind::Vert, _) => cell::POLY_VERTEX,
        (PolyKind::Line, 0 | 1) => {
            return Err(format!("a line cell has {points} points, need at least 2"));
        }
        (PolyKind::Line, 2) => cell::LINE,
        (PolyKind::Line, _) => cell::POLY_LINE,
        (PolyKind::Poly, 0..=2) => {
            return Err(format!("a polygon has {points} points, need at least 3"));
        }
        (PolyKind::Poly, 3) => cell::TRIANGLE,
        (PolyKind::Poly, 4) => cell::QUAD,
        (PolyKind::Poly, _) => cell::POLYGON,
        (PolyKind::Strip, 0..=2) => {
            return Err(format!(
                "a triangle strip has {points} points, need at least 3"
            ));
        }
        (PolyKind::Strip, _) => cell::TRIANGLE_STRIP,
    })
}

/// The cells of a `.vtp` piece: vertices, lines, polygons, then strips.
fn read_poly_cells(piece: &Node, ctx: &Ctx, p: &mut PieceData) -> Res<()> {
    let sections = [
        ("Verts", PolyKind::Vert),
        ("Lines", PolyKind::Line),
        ("Polys", PolyKind::Poly),
        ("Strips", PolyKind::Strip),
    ];
    for (name, kind) in sections {
        let Some(node) = piece.child(name) else {
            continue;
        };
        let arrays = read_arrays(node, ctx)?;
        if arrays.is_empty() {
            continue;
        }
        let conn = index_list(need(&arrays, name, "connectivity")?, name)?;
        let offsets = index_list(need(&arrays, name, "offsets")?, name)?;
        let mut prev = 0;
        for (i, &end) in offsets.iter().enumerate() {
            let ids = conn.get(prev..end).ok_or_else(|| {
                format!(
                    "{name} cell {i} ends at {end}, but its connectivity has {} entries",
                    conn.len()
                )
            })?;
            push_cell(p, ids, poly_type(kind, ids.len())?)?;
            prev = end;
        }
    }
    Ok(())
}

/// The arrays of a PointData or CellData element. `count` is the number of points or cells, which every array has
/// one tuple for.
fn data_arrays(piece: &Node, element: &str, ctx: &Ctx, count: usize) -> Res<Vec<Arr>> {
    let Some(node) = piece.child(element) else {
        return Ok(Vec::new());
    };
    let arrays = read_arrays(node, ctx)?;
    for a in &arrays {
        let want = mul(count, a.comps)?;
        if a.values.len() != want {
            return Err(format!(
                "DataArray `{}` has {} values, need {want} ({count} tuples of {} components)",
                a.name,
                a.values.len(),
                a.comps
            ));
        }
    }
    Ok(arrays)
}

/// Joins the pieces into one dataset, offsetting each piece's point and cell ids.
fn merge_pieces(pieces: Vec<PieceData>) -> Res<Dataset> {
    let mut ds = Dataset {
        cell_offsets: vec![0],
        ..Default::default()
    };
    let mut point_data: Vec<Arr> = Vec::new();
    let mut cell_data: Vec<Arr> = Vec::new();
    for (k, p) in pieces.into_iter().enumerate() {
        let point_base = ds.points.len();
        let cell_base = ds.cell_types.len();
        let conn_base = ds.connectivity.len();
        for id in p.connectivity {
            ds.connectivity.push(to_u32(point_base + id as usize)?);
        }
        ds.cell_offsets
            .extend(p.cell_offsets.iter().skip(1).map(|o| o + conn_base));
        ds.cell_types.extend(p.cell_types);
        ds.points.extend(p.points);
        for (c, faces) in p.polyhedra {
            let mut shifted = Vec::with_capacity(faces.len());
            for face in faces {
                shifted.push(
                    face.into_iter()
                        .map(|id| to_u32(point_base + id as usize))
                        .collect::<Res<Vec<u32>>>()?,
                );
            }
            ds.polyhedra
                .insert(to_u32(cell_base + c as usize)?, shifted);
        }
        merge_arrays(&mut point_data, p.point_data, k)?;
        merge_arrays(&mut cell_data, p.cell_data, k)?;
    }
    ds.steps = vec![Step {
        time: 0.0,
        point_data: point_data.into_iter().map(Arr::into_array).collect(),
        cell_data: cell_data.into_iter().map(Arr::into_array).collect(),
    }];
    Ok(ds)
}

/// Adds piece `piece` (0-based) of arrays to the arrays of the pieces before it. Every piece needs the same arrays.
fn merge_arrays(acc: &mut Vec<Arr>, next: Vec<Arr>, piece: usize) -> Res<()> {
    if piece == 0 {
        *acc = next;
        return Ok(());
    }
    if next.len() != acc.len() {
        return Err(format!(
            "piece {} has {} data arrays, but piece 1 has {}",
            piece + 1,
            next.len(),
            acc.len()
        ));
    }
    for a in next {
        let target = acc
            .iter_mut()
            .find(|t| t.name == a.name)
            .ok_or_else(|| format!("piece {} has no array `{}`", piece + 1, a.name))?;
        if target.comps != a.comps {
            return Err(format!(
                "array `{}` has {} components in piece {}, but {} in piece 1",
                a.name,
                a.comps,
                piece + 1,
                target.comps
            ));
        }
        target.values.extend(a.values);
    }
    Ok(())
}

/// Parses a whole VTK XML file into a dataset, before the checks that `validate` makes.
fn parse_xml(bytes: &[u8]) -> Res<Dataset> {
    let (xml, appended) = split_appended(bytes)?;
    let doc = parse_dom(xml)?;
    let vtk = doc.child("VTKFile").ok_or("it has no VTKFile element")?;
    let kind = match vtk.attr("type") {
        Some("UnstructuredGrid") => Kind::Grid,
        Some("PolyData") => Kind::Poly,
        Some(other) => {
            return Err(format!(
                "it is a VTK `{other}` file, and only UnstructuredGrid (.vtu) and PolyData (.vtp) are read"
            ));
        }
        None => return Err("the VTKFile element has no type".into()),
    };
    let big_endian = match vtk.attr("byte_order").unwrap_or("LittleEndian") {
        "LittleEndian" => false,
        "BigEndian" => true,
        other => {
            return Err(format!(
                "byte_order `{other}` is not LittleEndian or BigEndian"
            ));
        }
    };
    let header = match vtk.attr("header_type").unwrap_or("UInt32") {
        "UInt32" => 4,
        "UInt64" => 8,
        other => return Err(format!("header_type `{other}` is not UInt32 or UInt64")),
    };
    let zlib = match vtk.attr("compressor") {
        None => false,
        Some("vtkZLibDataCompressor") => true,
        Some(other) => {
            return Err(format!(
                "it is compressed with {other}, which is not supported; write it uncompressed or with zlib"
            ));
        }
    };
    let ctx = Ctx {
        appended: appended.as_ref().map(|a| a.store()),
        lay: Layout {
            header,
            big_endian,
            zlib,
        },
    };
    let grid_name = if kind == Kind::Grid {
        "UnstructuredGrid"
    } else {
        "PolyData"
    };
    let grid = vtk
        .child(grid_name)
        .ok_or_else(|| format!("it has no {grid_name} element"))?;
    let mut pieces = Vec::new();
    for (i, p) in grid
        .children
        .iter()
        .filter(|c| c.name == "Piece")
        .enumerate()
    {
        pieces.push(read_piece(p, kind, &ctx).map_err(|e| format!("piece {}: {e}", i + 1))?);
    }
    if pieces.is_empty() {
        return Err("it has no Piece".into());
    }
    merge_pieces(pieces)
}

// ---------- legacy .vtk ----------

/// A cursor over a legacy file. Text is read as words and lines; in a binary file the data blocks are read as
/// big-endian values right where the cursor is.
struct Lex<'a> {
    bytes: &'a [u8],
    pos: usize,
    binary: bool,
}

/// The data type of a legacy array: a number, or a bit (packed, one per value).
#[derive(Clone, Copy)]
enum Ty {
    Bit,
    Num(Num),
}

/// The data type named in a legacy section.
fn legacy_ty(name: Option<&str>) -> Res<Ty> {
    match name {
        Some(n) if n.eq_ignore_ascii_case("bit") => Ok(Ty::Bit),
        Some(n) => Num::legacy(n)
            .map(Ty::Num)
            .ok_or_else(|| format!("`{n}` is not a VTK data type")),
        None => Err("a data type is missing".into()),
    }
}

/// A count in a legacy section header.
fn parse_usize(s: &str) -> Res<usize> {
    s.parse::<usize>()
        .map_err(|_| format!("`{s}` is not a count"))
}

fn count_word(w: Option<&str>) -> Res<usize> {
    parse_usize(w.ok_or("a count is missing")?)
}

/// `a * b` values, refusing sizes that do not fit.
fn mul(a: usize, b: usize) -> Res<usize> {
    a.checked_mul(b)
        .ok_or_else(|| "the file asks for too many values".to_string())
}

impl<'a> Lex<'a> {
    fn skip_ws(&self, mut p: usize) -> usize {
        while p < self.bytes.len() && self.bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        p
    }

    /// The next word, without moving past it.
    fn peek_word(&self) -> Option<&'a str> {
        let bytes: &'a [u8] = self.bytes;
        let start = self.skip_ws(self.pos);
        let tail = bytes.get(start..)?;
        let len = tail
            .iter()
            .position(|b| b.is_ascii_whitespace())
            .unwrap_or(tail.len());
        std::str::from_utf8(&tail[..len])
            .ok()
            .filter(|w| !w.is_empty())
    }

    /// The next word, moving past it.
    fn word(&mut self) -> Option<&'a str> {
        let w = self.peek_word()?;
        self.pos = self.skip_ws(self.pos) + w.len();
        Some(w)
    }

    /// The next line, without leading blanks, its newline or trailing spaces. Moves past the newline.
    fn line(&mut self) -> Res<String> {
        self.pos = self.skip_ws(self.pos);
        self.raw_line()
    }

    /// The next line exactly as it is, possibly empty. Moves past the newline.
    fn raw_line(&mut self) -> Res<String> {
        let bytes: &'a [u8] = self.bytes;
        let rest = bytes
            .get(self.pos..)
            .filter(|r| !r.is_empty())
            .ok_or("the file ends early")?;
        let len = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
        let text = String::from_utf8_lossy(&rest[..len]).trim_end().to_string();
        self.pos += (len + 1).min(rest.len());
        Ok(text)
    }

    /// The next non-blank line, or `None` at the end of the file.
    fn next_line(&mut self) -> Res<Option<String>> {
        self.pos = self.skip_ws(self.pos);
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        self.line().map(Some)
    }

    /// `count` values of `ty`: words in ASCII, or big-endian binary starting exactly at the cursor.
    fn values(&mut self, count: usize, ty: Ty) -> Res<Vec<f64>> {
        let bytes: &'a [u8] = self.bytes;
        match (self.binary, ty) {
            (true, Ty::Bit) => {
                let len = count.div_ceil(8);
                let block = take(bytes, self.pos, len)?;
                self.pos += len;
                Ok((0..count)
                    .map(|i| {
                        block
                            .get(i / 8)
                            .map_or(0.0, |&b| f64::from((b >> (7 - i % 8)) & 1))
                    })
                    .collect())
            }
            (true, Ty::Num(n)) => {
                let len = mul(count, n.size())?;
                let block = take(bytes, self.pos, len)?;
                self.pos += len;
                decode_values(block, n, true)
            }
            (false, _) => {
                let mut out = Vec::new();
                for _ in 0..count {
                    let w = self.word().ok_or("the values end early")?;
                    out.push(
                        w.parse::<f64>()
                            .map_err(|_| format!("`{w}` is not a number"))?,
                    );
                }
                Ok(out)
            }
        }
    }
}

/// One family of cells as a legacy file stores it: point ids, and the end of each cell's ids.
#[derive(Default)]
struct Cells {
    ids: Vec<u32>,
    ends: Vec<usize>,
}

impl Cells {
    fn count(&self) -> usize {
        self.ends.len()
    }

    fn push(&mut self, ids: &[u32]) {
        self.ids.extend_from_slice(ids);
        self.ends.push(self.ids.len());
    }
}

/// A cell block: `CELLS n size` (old: each cell is `count id ...`), or the newer `CELLS nOffsets nConn` with an
/// `OFFSETS` and a `CONNECTIVITY` array. `a` and `b` are the two numbers on the header line.
fn read_cells(lx: &mut Lex, a: usize, b: usize) -> Res<Cells> {
    let mut cells = Cells::default();
    if lx
        .peek_word()
        .is_some_and(|w| w.eq_ignore_ascii_case("OFFSETS"))
    {
        let head = lx.line()?;
        let num = head
            .split_whitespace()
            .nth(1)
            .and_then(Num::legacy)
            .ok_or("the OFFSETS line has no data type")?;
        let offsets = lx.values(a, Ty::Num(num))?;
        let head = lx.line()?;
        if !head.to_ascii_uppercase().starts_with("CONNECTIVITY") {
            return Err(format!(
                "expected CONNECTIVITY after OFFSETS, found `{head}`"
            ));
        }
        let conn = lx.values(b, Ty::Num(num))?;
        if a == 0 {
            return Ok(cells);
        }
        let offs: Vec<usize> = offsets
            .iter()
            .map(|&v| index_value(v, "an offset"))
            .collect::<Res<_>>()?;
        let conn: Vec<usize> = conn
            .iter()
            .map(|&v| index_value(v, "a point id"))
            .collect::<Res<_>>()?;
        if offs.first() != Some(&0) || offs.last() != Some(&conn.len()) {
            return Err("the OFFSETS do not start at 0 and end at the connectivity size".into());
        }
        for w in offs.windows(2) {
            let ids = conn.get(w[0]..w[1]).ok_or("the OFFSETS are not in order")?;
            let ids = ids.iter().map(|&i| to_u32(i)).collect::<Res<Vec<u32>>>()?;
            cells.push(&ids);
        }
    } else {
        let all: Vec<usize> = lx
            .values(b, Ty::Num(Num::I32))?
            .iter()
            .map(|&v| index_value(v, "a cell entry"))
            .collect::<Res<_>>()?;
        let mut at = 0;
        for _ in 0..a {
            let k = *all.get(at).ok_or("the cell list ends early")?;
            let start = at + 1;
            let end = plus(start, k)?;
            let ids = all
                .get(start..end)
                .ok_or("the cell list ends early")?
                .iter()
                .map(|&i| to_u32(i))
                .collect::<Res<Vec<u32>>>()?;
            cells.push(&ids);
            at = end;
        }
        if at != all.len() {
            return Err(format!(
                "the cells use {at} of the {} values in their CELLS line",
                all.len()
            ));
        }
    }
    Ok(cells)
}

/// Skips a METADATA block. Its keyword line has been read; the block runs to an empty line.
fn skip_metadata_body(lx: &mut Lex) -> Res<()> {
    loop {
        if lx.raw_line()?.is_empty() {
            return Ok(());
        }
    }
}

/// Skips a METADATA block if one comes next.
fn skip_metadata_if(lx: &mut Lex) -> Res<()> {
    if lx
        .peek_word()
        .is_some_and(|w| w.eq_ignore_ascii_case("METADATA"))
    {
        lx.line()?;
        skip_metadata_body(lx)?;
    }
    Ok(())
}

/// The arrays of a FIELD section, after its `FIELD name narrays` line. Each array has a line `name ncomp ntuples type`
/// and then its values. Returns each array with its tuple count.
fn read_field(lx: &mut Lex, header: &str) -> Res<Vec<(Arr, usize)>> {
    let narrays = count_word(header.split_whitespace().nth(2))?;
    let mut out = Vec::new();
    for _ in 0..narrays {
        let line = lx.line()?;
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 {
            return Err(format!(
                "the FIELD array line `{line}` needs a name, components, tuples and a type"
            ));
        }
        let comps = parse_usize(f[1])?;
        let tuples = parse_usize(f[2])?;
        if comps == 0 {
            return Err(format!("FIELD array `{}` has no components", f[0]));
        }
        let values = lx.values(mul(tuples, comps)?, legacy_ty(Some(f[3]))?)?;
        out.push((
            Arr {
                name: f[0].to_string(),
                comps,
                values,
            },
            tuples,
        ));
    }
    Ok(out)
}

/// Reads the attribute sections of POINT_DATA or CELL_DATA for `count` tuples. Stops at the first word that is not an
/// attribute: that is the next section of the file.
fn attributes(lx: &mut Lex, count: usize, out: &mut Vec<Arr>) -> Res<()> {
    loop {
        let Some(word) = lx.peek_word() else {
            return Ok(());
        };
        match word.to_ascii_uppercase().as_str() {
            "METADATA" => {
                lx.line()?;
                skip_metadata_body(lx)?;
            }
            "SCALARS" => {
                let line = lx.line()?;
                let f: Vec<&str> = line.split_whitespace().collect();
                let name = f.get(1).ok_or("SCALARS has no name")?.to_string();
                let ty = legacy_ty(f.get(2).copied())?;
                let comps = match f.get(3) {
                    Some(c) => parse_usize(c)?,
                    None => 1,
                };
                if comps == 0 {
                    return Err(format!("SCALARS `{name}` has no components"));
                }
                skip_metadata_if(lx)?;
                if lx
                    .peek_word()
                    .is_some_and(|w| w.eq_ignore_ascii_case("LOOKUP_TABLE"))
                {
                    lx.line()?;
                }
                let values = lx.values(mul(count, comps)?, ty)?;
                out.push(Arr {
                    name,
                    comps,
                    values,
                });
            }
            "VECTORS" | "NORMALS" | "TENSORS" => {
                let comps = match word.to_ascii_uppercase().as_str() {
                    "TENSORS" => 9,
                    _ => 3,
                };
                let line = lx.line()?;
                let f: Vec<&str> = line.split_whitespace().collect();
                let name = f.get(1).ok_or("an attribute has no name")?.to_string();
                let ty = legacy_ty(f.get(2).copied())?;
                let values = lx.values(mul(count, comps)?, ty)?;
                out.push(Arr {
                    name,
                    comps,
                    values,
                });
            }
            "TEXTURE_COORDINATES" => {
                let line = lx.line()?;
                let f: Vec<&str> = line.split_whitespace().collect();
                let name = f
                    .get(1)
                    .ok_or("TEXTURE_COORDINATES has no name")?
                    .to_string();
                let comps = parse_usize(f.get(2).ok_or("TEXTURE_COORDINATES has no dimension")?)?;
                let ty = legacy_ty(f.get(3).copied())?;
                if comps == 0 {
                    return Err(format!("texture coordinates `{name}` have dimension 0"));
                }
                let values = lx.values(mul(count, comps)?, ty)?;
                out.push(Arr {
                    name,
                    comps,
                    values,
                });
            }
            "COLOR_SCALARS" => {
                // Colours are not drawn, so the values are read past and dropped.
                let line = lx.line()?;
                let f: Vec<&str> = line.split_whitespace().collect();
                let comps = parse_usize(f.get(2).ok_or("COLOR_SCALARS has no count")?)?;
                lx.values(mul(count, comps)?, Ty::Num(Num::U8))?;
            }
            "FIELD" => {
                let line = lx.line()?;
                for (arr, tuples) in read_field(lx, &line)? {
                    if tuples != count {
                        return Err(format!(
                            "FIELD array `{}` has {tuples} tuples, need {count}",
                            arr.name
                        ));
                    }
                    out.push(arr);
                }
            }
            _ => return Ok(()),
        }
    }
}

/// Parses a whole legacy file into a dataset, before the checks that `validate` makes.
fn parse_legacy(bytes: &[u8]) -> Res<Dataset> {
    let mut lx = Lex {
        bytes,
        pos: 0,
        binary: false,
    };
    let magic = lx.raw_line()?;
    if !magic.starts_with("# vtk DataFile") {
        return Err(
            "it does not start with `# vtk DataFile`, so it is not a legacy VTK file".into(),
        );
    }
    lx.raw_line()?; // the title
    lx.binary = match lx.raw_line()?.to_ascii_uppercase().as_str() {
        "ASCII" => false,
        "BINARY" => true,
        other => {
            return Err(format!(
                "the format line says `{other}`, not ASCII or BINARY"
            ));
        }
    };
    let dataset_line = lx.raw_line()?;
    let kind = match dataset_line
        .split_whitespace()
        .nth(1)
        .map(str::to_ascii_uppercase)
        .as_deref()
    {
        Some("UNSTRUCTURED_GRID") => Kind::Grid,
        Some("POLYDATA") => Kind::Poly,
        Some(other) => {
            return Err(format!(
                "it is a {other}, and only UNSTRUCTURED_GRID and POLYDATA are read; convert it to .vtu or .vtp first, for example with meshio"
            ));
        }
        None => return Err("the DATASET line is missing".into()),
    };

    let mut points: Option<Vec<[f64; 3]>> = None;
    let mut grid_cells: Option<Cells> = None;
    let mut grid_types: Option<Vec<u8>> = None;
    // Vertices, lines, polygons, strips: the order in which poly-data cells are stored.
    let mut poly: [Cells; 4] = Default::default();
    let mut point_data = Vec::new();
    let mut cell_data = Vec::new();
    while let Some(line) = lx.next_line()? {
        let mut w = line.split_whitespace();
        let key = w.next().unwrap_or_default().to_ascii_uppercase();
        match key.as_str() {
            "POINTS" => {
                let n = count_word(w.next())?;
                let ty = legacy_ty(w.next())?;
                let v = lx.values(mul(n, 3)?, ty)?;
                points = Some(v.as_chunks::<3>().0.to_vec());
            }
            "CELLS" | "VERTICES" | "LINES" | "POLYGONS" | "TRIANGLE_STRIPS" => {
                let a = count_word(w.next())?;
                let b = count_word(w.next())?;
                let cells = read_cells(&mut lx, a, b)?;
                match key.as_str() {
                    "CELLS" => grid_cells = Some(cells),
                    "VERTICES" => poly[0] = cells,
                    "LINES" => poly[1] = cells,
                    "POLYGONS" => poly[2] = cells,
                    _ => poly[3] = cells,
                }
            }
            "CELL_TYPES" => {
                let n = count_word(w.next())?;
                let v = lx.values(n, Ty::Num(Num::I32))?;
                grid_types = Some(v.into_iter().map(type_byte).collect::<Res<_>>()?);
            }
            "POINT_DATA" | "CELL_DATA" => {
                let n = count_word(w.next())?;
                let target = if key == "POINT_DATA" {
                    &mut point_data
                } else {
                    &mut cell_data
                };
                attributes(&mut lx, n, target)?;
            }
            "FIELD" => {
                // Field data that is not tied to points or cells is read past.
                read_field(&mut lx, &line)?;
            }
            "LOOKUP_TABLE" => {
                // A colour table: a name, a size, then size RGBA entries.
                let _name = w.next();
                let size = count_word(w.next())?;
                lx.values(mul(size, 4)?, Ty::Num(Num::F32))?;
            }
            "METADATA" => skip_metadata_body(&mut lx)?,
            _ => {
                return Err(format!(
                    "the file has an unexpected `{}` section",
                    key.to_ascii_lowercase()
                ));
            }
        }
    }

    let points = points.ok_or("it has no POINTS section")?;
    let (cell_types, cells) = match kind {
        Kind::Grid => {
            let cells = grid_cells.ok_or("it has no CELLS section")?;
            let types = grid_types.ok_or("it has no CELL_TYPES section")?;
            if types.len() != cells.count() {
                return Err(format!(
                    "it has {} cell types for {} cells",
                    types.len(),
                    cells.count()
                ));
            }
            (types, cells)
        }
        Kind::Poly => {
            let mut types = Vec::new();
            let mut all = Cells::default();
            let kinds = [
                PolyKind::Vert,
                PolyKind::Line,
                PolyKind::Poly,
                PolyKind::Strip,
            ];
            for (section, kind) in poly.iter().zip(kinds) {
                let mut prev = 0;
                for &end in &section.ends {
                    let ids = &section.ids[prev..end];
                    types.push(poly_type(kind, ids.len())?);
                    all.push(ids);
                    prev = end;
                }
            }
            (types, all)
        }
    };
    let mut cell_offsets = vec![0];
    cell_offsets.extend(cells.ends);
    Ok(Dataset {
        points,
        cell_types,
        cell_offsets,
        connectivity: cells.ids,
        polyhedra: BTreeMap::new(),
        steps: vec![Step {
            time: 0.0,
            point_data: point_data.into_iter().map(Arr::into_array).collect(),
            cell_data: cell_data.into_iter().map(Arr::into_array).collect(),
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use std::fs;
    use std::io::Write;

    /// How a test file writes binary arrays: header word size, byte order, and zlib compression.
    #[derive(Clone, Copy)]
    struct Enc {
        header: usize,
        big: bool,
        zlib: bool,
    }

    const LE32: Enc = Enc {
        header: 4,
        big: false,
        zlib: false,
    };

    /// Where a test file keeps its array data.
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Ascii,
        /// Base64 inside the element. `separate` writes the header and data as two base64 groups.
        Inline {
            separate: bool,
        },
        /// Raw bytes in AppendedData.
        AppendedRaw,
        /// Base64 text in AppendedData.
        AppendedB64 {
            separate: bool,
        },
    }

    /// One array of a test file: name (if any), type, components and values.
    struct Named {
        name: Option<&'static str>,
        ty: &'static str,
        comps: usize,
        values: Vec<f64>,
    }

    fn named(name: &'static str, ty: &'static str, comps: usize, values: &[f64]) -> Named {
        Named {
            name: Some(name),
            ty,
            comps,
            values: values.to_vec(),
        }
    }

    /// One Piece of a test file, with the element names its cells use.
    struct Piece {
        points: Named,
        cells: Vec<(&'static str, Vec<Named>)>,
        point_data: Vec<Named>,
        cell_data: Vec<Named>,
    }

    fn header_bytes(v: usize, e: Enc) -> Vec<u8> {
        match (e.header, e.big) {
            (4, false) => (v as u32).to_le_bytes().to_vec(),
            (4, true) => (v as u32).to_be_bytes().to_vec(),
            (_, false) => (v as u64).to_le_bytes().to_vec(),
            (_, true) => (v as u64).to_be_bytes().to_vec(),
        }
    }

    /// One value as bytes of `ty` in the file's byte order.
    fn bytes_of(v: f64, ty: &str, big: bool) -> Vec<u8> {
        macro_rules! pick {
            ($x:expr) => {
                if big {
                    $x.to_be_bytes().to_vec()
                } else {
                    $x.to_le_bytes().to_vec()
                }
            };
        }
        match ty {
            "Float64" => pick!(v),
            "Float32" => pick!(v as f32),
            "Int32" => pick!(v as i32),
            "Int64" => pick!(v as i64),
            "UInt8" => vec![v as u8],
            other => panic!("no test encoding for {other}"),
        }
    }

    /// The header and body of one array: raw (`header`, `data`) or zlib (compression header, blocks). Blocks are 32
    /// bytes, and a last block that is full is written as 0.
    fn parts(data: &[u8], e: Enc) -> (Vec<u8>, Vec<u8>) {
        if !e.zlib {
            return (header_bytes(data.len(), e), data.to_vec());
        }
        const BLOCK: usize = 32;
        let chunks: Vec<&[u8]> = data.chunks(BLOCK).collect();
        let comp: Vec<Vec<u8>> = chunks
            .iter()
            .map(|c| {
                let mut z =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                z.write_all(c).unwrap();
                z.finish().unwrap()
            })
            .collect();
        let last = match chunks.last() {
            Some(c) if c.len() != BLOCK => c.len(),
            _ => 0,
        };
        let mut head = header_bytes(chunks.len(), e);
        head.extend(header_bytes(BLOCK, e));
        head.extend(header_bytes(last, e));
        for z in &comp {
            head.extend(header_bytes(z.len(), e));
        }
        (head, comp.concat())
    }

    /// One array's bytes in `mode`: raw, or base64 text.
    fn encode(data: &[u8], e: Enc, mode: Mode) -> Vec<u8> {
        let (head, body) = parts(data, e);
        let b64 = |b: &[u8]| STANDARD.encode(b).into_bytes();
        match mode {
            Mode::AppendedRaw => [head, body].concat(),
            Mode::Inline { separate: true } | Mode::AppendedB64 { separate: true } => {
                [b64(&head), b64(&body)].concat()
            }
            Mode::Inline { separate: false } | Mode::AppendedB64 { separate: false } => {
                b64(&[head, body].concat())
            }
            Mode::Ascii => panic!("ascii is not encoded"),
        }
    }

    /// One DataArray element. Binary data goes inline, or into `app` (the AppendedData section).
    fn array(a: &Named, e: Enc, mode: Mode, app: &mut Vec<u8>) -> String {
        let name = a.name.map_or(String::new(), |n| format!(r#" Name="{n}""#));
        let attrs = format!(r#"type="{}"{name} NumberOfComponents="{}""#, a.ty, a.comps);
        if a.ty == "String" {
            return format!(r#"<DataArray type="String"{name} format="ascii">hello</DataArray>"#);
        }
        if mode == Mode::Ascii {
            let text: Vec<String> = a.values.iter().map(|v| v.to_string()).collect();
            return format!(
                r#"<DataArray {attrs} format="ascii">{}</DataArray>"#,
                text.join(" ")
            );
        }
        let mut data = Vec::new();
        for &v in &a.values {
            data.extend(bytes_of(v, a.ty, e.big));
        }
        let bytes = encode(&data, e, mode);
        match mode {
            Mode::Inline { .. } => format!(
                r#"<DataArray {attrs} format="binary">{}</DataArray>"#,
                String::from_utf8(bytes).unwrap()
            ),
            _ => {
                let offset = app.len();
                app.extend(bytes);
                format!(r#"<DataArray {attrs} format="appended" offset="{offset}"/>"#)
            }
        }
    }

    /// A Piece element with all its arrays.
    fn piece_xml(p: &Piece, e: Enc, mode: Mode, app: &mut Vec<u8>) -> String {
        let mut s = String::from("<Piece>\n<Points>\n");
        s += &array(&p.points, e, mode, app);
        s += "\n</Points>\n";
        for (element, arrays) in &p.cells {
            s += &format!("<{element}>\n");
            for a in arrays {
                s += &array(a, e, mode, app);
                s += "\n";
            }
            s += &format!("</{element}>\n");
        }
        for (element, arrays) in [("PointData", &p.point_data), ("CellData", &p.cell_data)] {
            s += &format!("<{element}>\n");
            for a in arrays {
                s += &array(a, e, mode, app);
                s += "\n";
            }
            s += &format!("</{element}>\n");
        }
        s + "</Piece>\n"
    }

    /// A whole file of the given root type. Appended data, if any, comes after the grid element.
    fn grid_file(kind: &str, e: Enc, mode: Mode, pieces: &[Piece]) -> Vec<u8> {
        let mut app = Vec::new();
        let mut inner = String::new();
        for p in pieces {
            inner += &piece_xml(p, e, mode, &mut app);
        }
        let root = format!(
            r#"byte_order="{}" header_type="UInt{}"{}"#,
            if e.big { "BigEndian" } else { "LittleEndian" },
            e.header * 8,
            if e.zlib {
                r#" compressor="vtkZLibDataCompressor""#
            } else {
                ""
            }
        );
        let mut out = format!(
            "<?xml version=\"1.0\"?>\n<VTKFile type=\"{kind}\" version=\"1.0\" {root}>\n<{kind}>\n{inner}</{kind}>\n"
        )
        .into_bytes();
        let appended = match mode {
            Mode::AppendedRaw => Some(("raw", app.as_slice())),
            Mode::AppendedB64 { .. } => Some(("base64", app.as_slice())),
            _ => None,
        };
        if let Some((enc, data)) = appended {
            out.extend(format!("<AppendedData encoding=\"{enc}\">\n_").into_bytes());
            out.extend_from_slice(data);
            out.extend_from_slice(b"\n</AppendedData>\n");
        }
        out.extend_from_slice(b"</VTKFile>\n");
        out
    }

    fn tetra_piece_t(t: &[f64]) -> Piece {
        Piece {
            points: named(
                "Points",
                "Float64",
                3,
                &[0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0., 1.],
            ),
            cells: vec![(
                "Cells",
                vec![
                    named("connectivity", "Int64", 1, &[0., 1., 2., 3.]),
                    named("offsets", "Int64", 1, &[4.]),
                    named("types", "UInt8", 1, &[10.]),
                ],
            )],
            point_data: vec![
                named("T", "Float64", 1, t),
                named("label", "String", 1, &[]),
            ],
            cell_data: vec![
                named("vol", "Int32", 1, &[7.]),
                Named {
                    name: None,
                    ty: "Float64",
                    comps: 1,
                    values: vec![0.5],
                },
            ],
        }
    }

    fn tetra_piece() -> Piece {
        tetra_piece_t(&[1., 2., 3., 4.])
    }

    /// The tetrahedron as `tetra_piece` writes it.
    fn tetra_expected() -> Dataset {
        Dataset {
            points: vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
            cell_types: vec![cell::TETRA],
            cell_offsets: vec![0, 4],
            connectivity: vec![0, 1, 2, 3],
            polyhedra: BTreeMap::new(),
            steps: vec![tetra_step(&[1., 2., 3., 4.], 0.0)],
        }
    }

    /// The tetrahedron's arrays at one time.
    fn tetra_step(t: &[f64], time: f64) -> Step {
        Step {
            time,
            point_data: vec![Array::new("T", 1, t.to_vec())],
            cell_data: vec![
                Array::new("vol", 1, vec![7.]),
                Array::new("array1", 1, vec![0.5]),
            ],
        }
    }

    fn hex_piece() -> Piece {
        let u: Vec<f64> = (0..8).flat_map(|i| [i as f64, 0.5, -(i as f64)]).collect();
        Piece {
            points: named(
                "Points",
                "Float64",
                3,
                &[
                    0., 0., 0., 1., 0., 0., 1., 1., 0., 0., 1., 0., 0., 0., 1., 1., 0., 1., 1., 1.,
                    1., 0., 1., 1.,
                ],
            ),
            cells: vec![(
                "Cells",
                vec![
                    named(
                        "connectivity",
                        "Int64",
                        1,
                        &[0., 1., 2., 3., 4., 5., 6., 7.],
                    ),
                    named("offsets", "Int64", 1, &[8.]),
                    named("types", "UInt8", 1, &[12.]),
                ],
            )],
            point_data: vec![named("U", "Float64", 3, &u)],
            cell_data: vec![],
        }
    }

    fn hex_expected() -> Dataset {
        Dataset {
            points: vec![
                [0., 0., 0.],
                [1., 0., 0.],
                [1., 1., 0.],
                [0., 1., 0.],
                [0., 0., 1.],
                [1., 0., 1.],
                [1., 1., 1.],
                [0., 1., 1.],
            ],
            cell_types: vec![cell::HEXAHEDRON],
            cell_offsets: vec![0, 8],
            connectivity: (0..8).collect(),
            polyhedra: BTreeMap::new(),
            steps: vec![Step {
                time: 0.0,
                point_data: vec![Array::new(
                    "U",
                    3,
                    (0..8).flat_map(|i| [i as f64, 0.5, -(i as f64)]).collect(),
                )],
                cell_data: vec![],
            }],
        }
    }

    /// The encodings every fixture is written and read in.
    fn encodings() -> Vec<(Mode, Enc, &'static str)> {
        let le4 = Enc {
            header: 4,
            big: false,
            zlib: false,
        };
        let le8 = Enc {
            header: 8,
            big: false,
            zlib: false,
        };
        let be4 = Enc {
            header: 4,
            big: true,
            zlib: false,
        };
        let z4 = Enc {
            header: 4,
            big: false,
            zlib: true,
        };
        let zbe8 = Enc {
            header: 8,
            big: true,
            zlib: true,
        };
        vec![
            (Mode::Ascii, LE32, "ascii"),
            (
                Mode::Inline { separate: true },
                le4,
                "inline binary, UInt32, separate groups",
            ),
            (
                Mode::Inline { separate: false },
                le4,
                "inline binary, UInt32, one stream",
            ),
            (
                Mode::Inline { separate: true },
                le8,
                "inline binary, UInt64, separate groups",
            ),
            (
                Mode::Inline { separate: false },
                le8,
                "inline binary, UInt64, one stream",
            ),
            (Mode::Inline { separate: true }, z4, "inline zlib"),
            (Mode::AppendedRaw, le4, "appended raw"),
            (Mode::AppendedRaw, z4, "appended raw zlib"),
            (Mode::AppendedRaw, be4, "appended raw, big endian"),
            (
                Mode::AppendedRaw,
                zbe8,
                "appended raw zlib, big endian, UInt64",
            ),
            (
                Mode::AppendedB64 { separate: true },
                le4,
                "appended base64, separate groups",
            ),
            (
                Mode::AppendedB64 { separate: false },
                le8,
                "appended base64, one stream, UInt64",
            ),
            (
                Mode::AppendedB64 { separate: true },
                z4,
                "appended base64 zlib",
            ),
        ]
    }

    fn write_and_read(bytes: &[u8], name: &str) -> Result<Dataset, ResultError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        read_xml(&path)
    }

    #[test]
    fn tetra_reads_in_every_encoding() {
        for (mode, e, label) in encodings() {
            let bytes = grid_file("UnstructuredGrid", e, mode, &[tetra_piece()]);
            let ds =
                write_and_read(&bytes, "tetra.vtu").unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(ds, tetra_expected(), "{label}");
        }
    }

    #[test]
    fn hex_reads_in_every_encoding() {
        for (mode, e, label) in encodings() {
            let bytes = grid_file("UnstructuredGrid", e, mode, &[hex_piece()]);
            let ds =
                write_and_read(&bytes, "hex.vtu").unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(ds, hex_expected(), "{label}");
        }
    }

    #[test]
    fn two_pieces_join_with_offset_ids_and_data() {
        let bytes = grid_file(
            "UnstructuredGrid",
            LE32,
            Mode::Ascii,
            &[tetra_piece(), tetra_piece_t(&[5., 6., 7., 8.])],
        );
        let ds = write_and_read(&bytes, "two.vtu").unwrap();
        assert_eq!(ds.points.len(), 8);
        assert_eq!(ds.cell_offsets, vec![0, 4, 8]);
        assert_eq!(ds.connectivity, vec![0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(
            ds.steps[0].point_data[0].values,
            vec![1., 2., 3., 4., 5., 6., 7., 8.]
        );
        assert_eq!(ds.steps[0].cell_data[0].values, vec![7., 7.]);
    }

    #[test]
    fn polyhedron_keeps_faces_and_skips_non_polyhedra() {
        let cube: Vec<f64> = hex_piece().points.values;
        let p = Piece {
            points: named("Points", "Float64", 3, &cube),
            cells: vec![(
                "Cells",
                vec![
                    named(
                        "connectivity",
                        "Int64",
                        1,
                        &[0., 1., 2., 3., 4., 5., 6., 7., 0., 1., 2., 3.],
                    ),
                    named("offsets", "Int64", 1, &[8., 12.]),
                    named("types", "UInt8", 1, &[42., 10.]),
                    named(
                        "faces",
                        "Int64",
                        1,
                        &[
                            6., 4., 0., 3., 2., 1., 4., 4., 5., 6., 7., 4., 0., 1., 5., 4., 4., 1.,
                            2., 6., 5., 4., 2., 3., 7., 6., 4., 3., 0., 4., 7.,
                        ],
                    ),
                    named("faceoffsets", "Int64", 1, &[31., -1.]),
                ],
            )],
            point_data: vec![],
            cell_data: vec![],
        };
        for mode in [Mode::Ascii, Mode::AppendedRaw] {
            let bytes = grid_file("UnstructuredGrid", LE32, mode, std::slice::from_ref(&p));
            let ds = write_and_read(&bytes, "poly.vtu").unwrap();
            assert_eq!(ds.cell_types, vec![cell::POLYHEDRON, cell::TETRA]);
            assert_eq!(ds.cell_offsets, vec![0, 8, 12]);
            let faces = &ds.polyhedra[&0];
            assert_eq!(faces.len(), 6);
            assert_eq!(faces[0], vec![0, 3, 2, 1]);
            assert_eq!(faces[5], vec![3, 0, 4, 7]);
            assert!(!ds.polyhedra.contains_key(&1));
        }
    }

    #[test]
    fn vtp_orders_cells_and_maps_their_types() {
        let tri = Piece {
            points: named(
                "Points",
                "Float64",
                3,
                &[0., 0., 0., 1., 0., 0., 1., 1., 0., 0., 1., 0.],
            ),
            cells: vec![
                (
                    "Lines",
                    vec![
                        named("connectivity", "Int64", 1, &[0., 1.]),
                        named("offsets", "Int64", 1, &[2.]),
                    ],
                ),
                (
                    "Polys",
                    vec![
                        named("connectivity", "Int64", 1, &[0., 1., 2., 0., 2., 3.]),
                        named("offsets", "Int64", 1, &[3., 6.]),
                    ],
                ),
            ],
            point_data: vec![named("p", "Float32", 1, &[0.25, 0.5, 0.75, 1.0])],
            cell_data: vec![named("id", "Int32", 1, &[10., 20., 30.])],
        };
        let expected = Dataset {
            points: vec![[0., 0., 0.], [1., 0., 0.], [1., 1., 0.], [0., 1., 0.]],
            cell_types: vec![cell::LINE, cell::TRIANGLE, cell::TRIANGLE],
            cell_offsets: vec![0, 2, 5, 8],
            connectivity: vec![0, 1, 0, 1, 2, 0, 2, 3],
            polyhedra: BTreeMap::new(),
            steps: vec![Step {
                time: 0.0,
                point_data: vec![Array::new("p", 1, vec![0.25, 0.5, 0.75, 1.0])],
                cell_data: vec![Array::new("id", 1, vec![10., 20., 30.])],
            }],
        };
        for (mode, e, label) in encodings() {
            let bytes = grid_file("PolyData", e, mode, std::slice::from_ref(&tri));
            let ds =
                write_and_read(&bytes, "tri.vtp").unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(ds, expected, "{label}");
        }
    }

    #[test]
    fn poly_type_maps_point_counts() {
        assert_eq!(poly_type(PolyKind::Vert, 1).unwrap(), cell::VERTEX);
        assert_eq!(poly_type(PolyKind::Vert, 3).unwrap(), cell::POLY_VERTEX);
        assert_eq!(poly_type(PolyKind::Line, 2).unwrap(), cell::LINE);
        assert_eq!(poly_type(PolyKind::Line, 5).unwrap(), cell::POLY_LINE);
        assert_eq!(poly_type(PolyKind::Poly, 4).unwrap(), cell::QUAD);
        assert_eq!(poly_type(PolyKind::Poly, 6).unwrap(), cell::POLYGON);
        assert_eq!(poly_type(PolyKind::Strip, 5).unwrap(), cell::TRIANGLE_STRIP);
        assert!(poly_type(PolyKind::Poly, 2).is_err());
    }

    #[test]
    fn number_types_read_both_byte_orders() {
        assert_eq!(Num::I16.read(&[0xff, 0xfe], false), -257.0);
        assert_eq!(Num::I16.read(&[0xff, 0xfe], true), -2.0);
        assert_eq!(Num::F32.read(&1.5f32.to_be_bytes(), true), 1.5);
        assert_eq!(Num::U8.read(&[200], false), 200.0);
    }

    #[test]
    fn compression_header_counts_blocks_and_respects_last_block() {
        // Eight doubles: one block of 64 bytes is one block; the last block size of 8 bytes is tested through a
        // 40-byte array (blocks of 32 and 8).
        let t = named("a", "Float64", 1, &[1., 2., 3., 4., 5.]);
        let e = Enc {
            header: 4,
            big: false,
            zlib: true,
        };
        let mut app = Vec::new();
        let xml = array(&t, e, Mode::AppendedRaw, &mut app);
        assert!(xml.contains("offset=\"0\""));
        let store = Store::Raw(&app);
        let lay = Layout {
            header: 4,
            big_endian: false,
            zlib: true,
        };
        let bytes = array_bytes(store, 0, lay).unwrap();
        assert_eq!(decode_values(&bytes, Num::F64, false).unwrap(), t.values);
    }

    #[test]
    fn cut_off_files_fail_without_panicking() {
        // Every prefix of a file parses or fails; none may panic.
        for (mode, e, _) in encodings() {
            let full = grid_file("UnstructuredGrid", e, mode, &[tetra_piece()]);
            for n in 0..full.len() {
                let _ = parse_xml(&full[..n]);
            }
        }
        // Cutting into the data itself is an error.
        let full = grid_file(
            "UnstructuredGrid",
            LE32,
            Mode::AppendedRaw,
            &[tetra_piece()],
        );
        let section = find(&full, b"<AppendedData", 0).unwrap();
        let marker = find(&full, b"_", section).unwrap();
        let err = parse_xml(&full[..marker + 6]).unwrap_err();
        assert!(err.contains("ends early"), "{err}");
    }

    #[test]
    fn bad_files_say_what_is_wrong() {
        let points_two = Piece {
            points: named("Points", "Float64", 2, &[0., 0., 1., 0.]),
            cells: vec![],
            point_data: vec![],
            cell_data: vec![],
        };
        let err = write_and_read(
            &grid_file("UnstructuredGrid", LE32, Mode::Ascii, &[points_two]),
            "a.vtu",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("the Points array has 2 components, need 3"),
            "{err}"
        );

        let mut short = tetra_piece();
        short.point_data[0] = named("T", "Float64", 1, &[1., 2., 3.]);
        let err = write_and_read(
            &grid_file("UnstructuredGrid", LE32, Mode::Ascii, &[short]),
            "b.vtu",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("DataArray `T` has 3 values, need 4"), "{err}");

        let lz4 = String::from_utf8(grid_file(
            "UnstructuredGrid",
            LE32,
            Mode::Ascii,
            &[tetra_piece()],
        ))
        .unwrap()
        .replace(
            "version=\"1.0\"",
            "version=\"1.0\" compressor=\"vtkLZ4DataCompressor\"",
        );
        let err = write_and_read(lz4.as_bytes(), "c.vtu")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("which is not supported; write it uncompressed or with zlib"),
            "{err}"
        );

        let grid = String::from_utf8(grid_file(
            "UnstructuredGrid",
            LE32,
            Mode::Ascii,
            &[tetra_piece()],
        ))
        .unwrap()
        .replace("type=\"UnstructuredGrid\"", "type=\"StructuredGrid\"");
        let err = write_and_read(grid.as_bytes(), "d.vtu")
            .unwrap_err()
            .to_string();
        assert!(err.contains("StructuredGrid"), "{err}");
    }

    #[test]
    fn legacy_ascii_old_cells_format() {
        let text = "# vtk DataFile Version 4.2\ntetra\nASCII\nDATASET UNSTRUCTURED_GRID\n\
            POINTS 4 float\n0 0 0 1 0 0 0 1 0 0 0 1\n\
            CELLS 1 5\n4 0 1 2 3\n\
            CELL_TYPES 1\n10\n\
            POINT_DATA 4\nSCALARS T float 1\nLOOKUP_TABLE default\n1 2 3 4\n\
            CELL_DATA 1\nSCALARS vol int 1\nLOOKUP_TABLE default\n7\n";
        let ds = parse_legacy(text.as_bytes()).unwrap();
        ds.validate().unwrap();
        assert_eq!(ds.points, tetra_expected().points);
        assert_eq!(ds.cell_types, vec![cell::TETRA]);
        assert_eq!(ds.cell_offsets, vec![0, 4]);
        assert_eq!(ds.connectivity, vec![0, 1, 2, 3]);
        assert_eq!(
            ds.steps[0].point_data,
            vec![Array::new("T", 1, vec![1., 2., 3., 4.])]
        );
        assert_eq!(ds.steps[0].cell_data, vec![Array::new("vol", 1, vec![7.])]);
    }

    #[test]
    fn legacy_ascii_offsets_format_with_metadata_and_polydata_order() {
        let text = "# vtk DataFile Version 5.1\ntetra\nASCII\nDATASET UNSTRUCTURED_GRID\n\
            POINTS 4 float\n0 0 0 1 0 0 0 1 0 0 0 1\n\
            CELLS 2 4\nOFFSETS vtktypeint64\n0 4\nCONNECTIVITY vtktypeint64\n0 1 2 3\n\
            CELL_TYPES 1\n10\n\
            METADATA\nINFORMATION 0\nNAME x\n\n\
            POINT_DATA 4\nSCALARS T float 1\nLOOKUP_TABLE default\n1 2 3 4\n\
            LOOKUP_TABLE mytable 2\n1 0 0 1\n0 1 0 1\n";
        let ds = parse_legacy(text.as_bytes()).unwrap();
        assert_eq!(ds.connectivity, vec![0, 1, 2, 3]);
        assert_eq!(ds.cell_offsets, vec![0, 4]);
        assert_eq!(ds.steps[0].point_data[0].values, vec![1., 2., 3., 4.]);

        let poly = "# vtk DataFile Version 5.1\ntri\nASCII\nDATASET POLYDATA\n\
            POINTS 4 double\n0 0 0 1 0 0 1 1 0 0 1 0\n\
            POLYGONS 2 8\n3 0 1 2\n3 0 2 3\n\
            LINES 2 2\nOFFSETS vtktypeint64\n0 2\nCONNECTIVITY vtktypeint64\n0 3\n";
        let ds = parse_legacy(poly.as_bytes()).unwrap();
        ds.validate().unwrap();
        assert_eq!(
            ds.cell_types,
            vec![cell::LINE, cell::TRIANGLE, cell::TRIANGLE]
        );
        assert_eq!(ds.cell_offsets, vec![0, 2, 5, 8]);
        assert_eq!(ds.connectivity, vec![0, 3, 0, 1, 2, 0, 2, 3]);
    }

    /// A legacy BINARY file with FIELD data, written byte by byte the way VTK writes it.
    fn binary_legacy() -> Vec<u8> {
        let mut f =
            b"# vtk DataFile Version 5.1\ntest\nBINARY\nDATASET UNSTRUCTURED_GRID\n".to_vec();
        f.extend(b"POINTS 4 float\n");
        for v in [0f32, 0., 0., 1., 0., 0., 0., 1., 0., 0., 0., 1.] {
            f.extend(v.to_be_bytes());
        }
        f.push(b'\n');
        f.extend(b"CELLS 1 5\n");
        for v in [4i32, 0, 1, 2, 3] {
            f.extend(v.to_be_bytes());
        }
        f.push(b'\n');
        f.extend(b"CELL_TYPES 1\n");
        f.extend(10i32.to_be_bytes());
        f.push(b'\n');
        f.extend(b"METADATA\nINFORMATION 0\n\n");
        f.extend(b"POINT_DATA 4\nFIELD FieldData 2\n");
        f.extend(b"rho 1 4 double\n");
        for v in [1.5f64, 2.5, 3.5, 4.5] {
            f.extend(v.to_be_bytes());
        }
        f.push(b'\n');
        f.extend(b"vel 3 4 float\n");
        for v in 0..12 {
            f.extend((v as f32).to_be_bytes());
        }
        f.push(b'\n');
        f.extend(b"CELL_DATA 1\nSCALARS mat int 1\nLOOKUP_TABLE default\n");
        f.extend(3i32.to_be_bytes());
        f.push(b'\n');
        f.extend(b"FIELD attributes 1\nstress 3 1 double\n");
        for v in [0.5f64, -0.25, 2.0] {
            f.extend(v.to_be_bytes());
        }
        f.push(b'\n');
        f.extend(b"LOOKUP_TABLE mytable 2\n");
        for v in 0..8 {
            f.extend((v as f32).to_be_bytes());
        }
        f.push(b'\n');
        f
    }

    #[test]
    fn legacy_binary_reads_field_data() {
        let bytes = binary_legacy();
        let ds = parse_legacy(&bytes).unwrap();
        ds.validate().unwrap();
        assert_eq!(ds.points[1], [1., 0., 0.]);
        assert_eq!(ds.connectivity, vec![0, 1, 2, 3]);
        let step = &ds.steps[0];
        assert_eq!(step.point_data.len(), 2);
        assert_eq!(
            step.point_data[0],
            Array::new("rho", 1, vec![1.5, 2.5, 3.5, 4.5])
        );
        assert_eq!(step.point_data[1].components, 3);
        assert_eq!(step.point_data[1].tuple(3), &[9., 10., 11.]);
        assert_eq!(step.cell_data[0], Array::new("mat", 1, vec![3.]));
        assert_eq!(
            step.cell_data[1],
            Array::new("stress", 3, vec![0.5, -0.25, 2.0])
        );
    }

    #[test]
    fn legacy_refuses_other_datasets_and_cut_files_fail() {
        let text =
            "# vtk DataFile Version 3.0\nx\nASCII\nDATASET STRUCTURED_POINTS\nDIMENSIONS 2 2 2\n";
        let err = parse_legacy(text.as_bytes()).unwrap_err();
        assert!(err.contains("meshio"), "{err}");
        assert!(err.contains("only UNSTRUCTURED_GRID and POLYDATA"), "{err}");

        let bytes = binary_legacy();
        for n in 0..bytes.len() {
            let _ = parse_legacy(&bytes[..n]);
        }
        assert!(parse_legacy(&bytes[..bytes.len() / 2]).is_err());
    }

    #[test]
    fn pvd_orders_steps_by_time_and_skips_other_parts() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("out_000000.vtu"),
            grid_file(
                "UnstructuredGrid",
                LE32,
                Mode::Ascii,
                &[tetra_piece_t(&[1., 2., 3., 4.])],
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("out_000001.vtu"),
            grid_file(
                "UnstructuredGrid",
                LE32,
                Mode::Ascii,
                &[tetra_piece_t(&[5., 6., 7., 8.])],
            ),
        )
        .unwrap();
        let pvd = r#"<?xml version="1.0"?>
<VTKFile type="Collection" version="0.1">
  <Collection>
    <DataSet timestep="1" part="0" file="out_000001.vtu"/>
    <DataSet timestep="0.5" part="0" file="out_000000.vtu"/>
    <DataSet timestep="1" part="1" file="missing.vtu"/>
  </Collection>
</VTKFile>
"#;
        let path = dir.path().join("run.pvd");
        fs::write(&path, pvd).unwrap();
        let ds = read_pvd(&path).unwrap();
        ds.validate().unwrap();
        assert_eq!(ds.steps.len(), 2);
        assert_eq!(ds.steps[0], tetra_step(&[1., 2., 3., 4.], 0.5));
        assert_eq!(ds.steps[1], tetra_step(&[5., 6., 7., 8.], 1.0));
        assert_eq!(ds.points.len(), 4);
    }

    #[test]
    fn series_file_lists_steps_in_time_order() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("a.vtu"),
            grid_file(
                "UnstructuredGrid",
                LE32,
                Mode::Ascii,
                &[tetra_piece_t(&[1., 2., 3., 4.])],
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("b.vtu"),
            grid_file(
                "UnstructuredGrid",
                LE32,
                Mode::Ascii,
                &[tetra_piece_t(&[5., 6., 7., 8.])],
            ),
        )
        .unwrap();
        let series = r#"{"file-series-version": "1.0", "files": [{"name": "b.vtu", "time": 2}, {"name": "a.vtu", "time": 1}]}"#;
        let path = dir.path().join("run.series");
        fs::write(&path, series).unwrap();
        let ds = read_series(&path).unwrap();
        assert_eq!(ds.steps.len(), 2);
        assert_eq!(ds.steps[0], tetra_step(&[1., 2., 3., 4.], 1.0));
        assert_eq!(ds.steps[1], tetra_step(&[5., 6., 7., 8.], 2.0));

        let bad = dir.path().join("bad.series");
        fs::write(&bad, r#"{"files": [{"name": "a.vtu"}]}"#).unwrap();
        assert!(
            read_series(&bad)
                .unwrap_err()
                .to_string()
                .contains("no numeric `time`")
        );
    }

    #[test]
    fn truncated_xml_and_bad_compression_fail_cleanly() {
        let bytes = grid_file(
            "UnstructuredGrid",
            LE32,
            Mode::Inline { separate: true },
            &[tetra_piece()],
        );
        let text = String::from_utf8(bytes).unwrap();
        let broken = text.replace("format=\"binary\">", "format=\"binary\">!!!!");
        assert!(parse_xml(broken.as_bytes()).is_err());
        let zero = "<VTKFile type=\"UnstructuredGrid\" byte_order=\"LittleEndian\" header_type=\"UInt32\"><UnstructuredGrid><Piece><Points><DataArray type=\"Float64\" NumberOfComponents=\"3\" format=\"binary\">AAAA</DataArray></Points></Piece></UnstructuredGrid></VTKFile>";
        assert!(parse_xml(zero.as_bytes()).is_err());
    }
}
