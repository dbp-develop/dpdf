//! The content interpreter that applies (or verifies) redaction on one content scope: a page's
//! streams, a form XObject's, or a tiling pattern's.
//!
//! It tracks just enough graphics state to place every glyph, image and path in user space:
//! the CTM stack, the text state (font, size, spacing, scaling, rise, leading), Pattern colour,
//! and the text matrices. In apply mode it rewrites the operators:
//! - text: glyphs whose boxes overlap a region are cut out of `Tj`/`TJ`/`'`/`"`, replaced by a
//!   `TJ` displacement of the same width so the remaining text stays exactly where it was;
//! - images: fully covered → the `Do` is removed; partly covered → the covered pixels are
//!   cleared in a copy of the image (or the image is removed when its codec can't be re-encoded);
//!   inline images under a region are removed;
//! - vectors: fully covered paths are removed; partly covered ones are clipped so nothing shows
//!   inside the regions; shadings under a mark are dropped (not merely clipped) so their samples
//!   cannot survive;
//! - form XObjects under a region are rewritten recursively into new objects (copy-on-write, so
//!   other pages using the original are untouched);
//! - tiling `/Pattern` resources painted under a mark are rewritten the same way (or removed
//!   when they cannot be read), and the resource entry is pointed at the cleaned copy.
//!
//! In verify mode nothing changes; glyphs, inline images, image XObjects, shadings and pattern
//! content that still overlap a region are counted.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use pdfcraft_content::{Matrix, Op, Pieces, contains, num, overlaps, serialize_ops, string};
use pdfcraft_cos::{CosError, Dict, Document, ObjRef, Object, Stream};

use crate::{RedactError, Report, image, page_streams, tags};
use pdfcraft_fonts::pdf::Metrics;

const MAX_DEPTH: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Apply,
    Verify,
}

#[derive(Clone)]
struct Gs {
    ctm: Matrix,
    font: Rc<Metrics>,
    /// The current font writes vertically (a Type0 font with an `-V` encoding or a CMap whose
    /// `/WMode` is 1). Glyph layout here is horizontal, so such text cannot be placed under a
    /// region; apply fails closed when it meets any (see `show`).
    vertical: bool,
    size: f64,
    char_spacing: f64,
    word_spacing: f64,
    render_mode: i64,
    scale: f64,
    leading: f64,
    rise: f64,
    /// Fill colour space is `/Pattern` (directly or via a ColorSpace resource).
    fill_pattern: bool,
    /// Stroke colour space is `/Pattern`.
    stroke_pattern: bool,
    /// Pattern resource name for fill (`scn`), when `fill_pattern`.
    fill_pattern_name: Option<Vec<u8>>,
    /// Pattern resource name for stroke (`SCN`), when `stroke_pattern`.
    stroke_pattern_name: Option<Vec<u8>>,
    /// Fill Pattern colour was inherited from the caller (ISO form execution); resolve the name
    /// against the caller's `/Pattern` map even when the form defines the same name locally.
    fill_from_caller: bool,
    /// Stroke Pattern colour was inherited from the caller.
    stroke_from_caller: bool,
}

/// Whether a Pattern rewrite/doom targets this scope's local map or an inherited fill/stroke map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PatternOwnership {
    Local,
    InheritedFill,
    InheritedStroke,
}

impl PatternOwnership {
    fn fill(from_caller: bool) -> Self {
        if from_caller { Self::InheritedFill } else { Self::Local }
    }

    fn stroke(from_caller: bool) -> Self {
        if from_caller { Self::InheritedStroke } else { Self::Local }
    }
}

/// Record a doomed Pattern name against the correct ownership lists (and drop local map entries).
fn record_pattern_doom(out: &mut Output, patterns: &mut Dict, name: &[u8], ownership: PatternOwnership) {
    if !out.replaced_patterns.iter().any(|n| n == name) {
        out.replaced_patterns.push(name.to_vec());
    }
    match ownership {
        PatternOwnership::Local => {
            patterns.remove(name);
            if !out.local_replaced_patterns.iter().any(|n| n == name) {
                out.local_replaced_patterns.push(name.to_vec());
            }
        }
        PatternOwnership::InheritedFill => {
            if !out.inherited_fill_rewrites.iter().any(|n| n == name) {
                out.inherited_fill_rewrites.push(name.to_vec());
            }
        }
        PatternOwnership::InheritedStroke => {
            if !out.inherited_stroke_rewrites.iter().any(|n| n == name) {
                out.inherited_stroke_rewrites.push(name.to_vec());
            }
        }
    }
}

fn already_rewrote_pattern(out: &Output, name: &[u8], ownership: PatternOwnership) -> bool {
    match ownership {
        PatternOwnership::Local => out.local_replaced_patterns.iter().any(|n| n == name),
        PatternOwnership::InheritedFill => out.inherited_fill_rewrites.iter().any(|n| n == name),
        PatternOwnership::InheritedStroke => out.inherited_stroke_rewrites.iter().any(|n| n == name),
    }
}

/// Cleaned Pattern resource replacement, tagged with which map it belongs on.
#[derive(Clone, Debug)]
pub(crate) struct PatternRewrite {
    pub name: Vec<u8>,
    pub obj: ObjRef,
    pub ownership: PatternOwnership,
}

/// Soft (candidate) Pattern doom: not yet in [`Output::doomed`]; commit after usage check.
#[derive(Clone, Debug)]
pub(crate) struct CandidatePatternDoom {
    pub name: Vec<u8>,
    pub entry: Object,
    pub ownership: PatternOwnership,
}

/// Drop leftover private COS from a rewritten Form/Pattern/Image stream dictionary.
/// Document-level sanitize does not strip these on XObjects.
fn strip_xobject_private_keys(dict: &mut Dict) {
    dict.remove(b"Length");
    dict.remove(b"PieceInfo");
    dict.remove(b"AF");
    dict.remove(b"Metadata");
    dict.remove(b"OPI");
}

/// Form/tiling must still rewrite when content is unchanged but these extras would survive.
fn xobject_has_private_extras(dict: &Dict) -> bool {
    dict.contains(b"PieceInfo") || dict.contains(b"AF") || dict.contains(b"Metadata") || dict.contains(b"OPI")
}

/// Pattern colour inherited by a nested form XObject (ISO 32000 form execution).
///
/// Fill and stroke each carry their own resolve map: one channel may still be ISO-inherited from
/// the grandparent while the other was reselected against this form's local `/Pattern`.
#[derive(Clone, Default)]
struct InheritedPaint {
    fill_pattern: bool,
    stroke_pattern: bool,
    fill_pattern_name: Option<Vec<u8>>,
    stroke_pattern_name: Option<Vec<u8>>,
    /// Nested form must treat selected Pattern colour as inherited-from-parent.
    fill_from_caller: bool,
    stroke_from_caller: bool,
    /// Map that resolves fill colour when `fill_from_caller` (grandparent caller or parent local).
    fill_patterns: Dict,
    /// Map that resolves stroke colour when `stroke_from_caller`.
    stroke_patterns: Dict,
}

impl InheritedPaint {
    /// Build paint for a nested form: each channel that has Pattern colour becomes
    /// `*_from_caller` on the child, resolving against the parent's caller map when the parent
    /// still has `*_from_caller`, otherwise against the parent's local `/Pattern` map.
    fn from_gs(gs: &Gs, local_patterns: &Dict, caller_patterns_fill: &Dict, caller_patterns_stroke: &Dict) -> Self {
        Self {
            fill_pattern: gs.fill_pattern,
            stroke_pattern: gs.stroke_pattern,
            fill_pattern_name: gs.fill_pattern_name.clone(),
            stroke_pattern_name: gs.stroke_pattern_name.clone(),
            fill_from_caller: gs.fill_pattern && gs.fill_pattern_name.is_some(),
            stroke_from_caller: gs.stroke_pattern && gs.stroke_pattern_name.is_some(),
            fill_patterns: if gs.fill_from_caller { caller_patterns_fill.clone() } else { local_patterns.clone() },
            stroke_patterns: if gs.stroke_from_caller { caller_patterns_stroke.clone() } else { local_patterns.clone() },
        }
    }
}

/// What processing a scope produced.
#[derive(Default)]
pub(crate) struct Output {
    /// The rewritten streams (`None` = unchanged).
    pub streams: Vec<Option<Vec<u8>>>,
    /// New XObjects the rewritten content refers to: (resource name, object).
    pub xobjects: Vec<(Vec<u8>, ObjRef)>,
    /// Pattern resource rewrites tagged by ownership (local vs inherited fill/stroke map).
    pub patterns: Vec<PatternRewrite>,
    /// Resource names whose `Do` this scope dropped or pointed at a cleaned copy, so the caller
    /// can unlink the original from the resource dictionary (a full save keeps whatever is still
    /// referenced, which would otherwise retain the removed image or form bytes).
    pub replaced: Vec<Vec<u8>>,
    /// Pattern names cleared or replaced (for pruning unused entries). Names with no matching
    /// entry in [`Self::patterns`] were doomed (Type 2 / unreadable / depth-capped) and must be
    /// removed even when `scn`/`SCN` still names them. Union of local and inherited (name only;
    /// install paths filter via ownership / local_replaced / inherited_* lists).
    pub replaced_patterns: Vec<Vec<u8>>,
    /// Pattern names rewritten/doomed against *this* scope's `/Pattern` map (not the caller's).
    /// Dedupe and form `cleaned_res` install use this, separate from inherited same-name paint.
    pub local_replaced_patterns: Vec<Vec<u8>>,
    /// Pattern names rewritten/doomed against the inherited *fill* map.
    pub inherited_fill_rewrites: Vec<Vec<u8>>,
    /// Pattern names rewritten/doomed against the inherited *stroke* map.
    pub inherited_stroke_rewrites: Vec<Vec<u8>>,
    /// Soft Pattern dooms after hidden-layer strip: holder may still paint the shared object.
    /// Tagged by ownership; [`install_patterns`] may keep the name when still painted, then
    /// [`commit_candidate_pattern_dooms`] dooms only names that were actually removed.
    pub candidate_pattern_dooms: Vec<CandidatePatternDoom>,
    /// Shading resource names this scope dropped (`sh` under a mark). Pruned from `/Shading`,
    /// never from `/XObject` (a shared name must not delete an unrelated image or form).
    pub replaced_shadings: Vec<Vec<u8>>,
    /// The original objects behind `replaced`, nested scopes included. Other resource
    /// dictionaries may name them too (an inherited or shared /Resources, or the caller's when a
    /// form has none of its own): [`unlink_doomed`] removes those entries.
    pub doomed: Vec<ObjRef>,
    /// Original property values retired by this scope or a nested form. Other resource holders
    /// may still name them; unlink only entries no surviving content uses.
    pub retired_properties: Vec<Object>,
    /// Glyphs / inline images / image XObjects / pattern content / shadings still overlapping a
    /// region (verify mode).
    pub residue: usize,
    /// Apply mode met vertical-writing text (which it cannot remove) while a redaction region was
    /// in force: the operation must fail closed rather than leave that text under the mark.
    pub vertical: bool,
    pub tag_changes: Vec<(ObjRef, ObjRef, HashSet<i64>, HashSet<i64>)>,
    pub error: Option<CosError>,
}

pub(crate) struct Scope<'a> {
    pub rects: &'a [[f64; 4]],
    pub mode: Mode,
    pub report: &'a mut Report,
    /// Sanitize: remove hidden text (invisible render modes, or wholly outside this page box).
    pub hidden_text: Option<[f64; 4]>,
    /// Sanitize: optional content groups (and membership dictionaries) that are off; content
    /// marked with them is removed.
    pub hidden_layers: Vec<ObjRef>,
    /// Content removed from hidden layers (blocks and XObjects).
    pub layer_blocks: usize,
    /// Treat every bbox as under a mark (tiling-pattern cells painted into a redaction region).
    pub cover_all: bool,
    fonts: HashMap<Vec<u8>, Rc<Metrics>>,
    used_names: Vec<Vec<u8>>,
    depth: usize,
}

impl<'a> Scope<'a> {
    pub fn new(rects: &'a [[f64; 4]], mode: Mode, report: &'a mut Report) -> Self {
        Scope {
            rects,
            mode,
            report,
            hidden_text: None,
            hidden_layers: Vec::new(),
            layer_blocks: 0,
            cover_all: false,
            fonts: HashMap::new(),
            used_names: Vec::new(),
            depth: 0,
        }
    }

    /// Sanitizing visits every form XObject (not only those under a region).
    fn everywhere(&self) -> bool {
        self.hidden_text.is_some() || !self.hidden_layers.is_empty() || self.cover_all
    }

    /// Is this optional-content reference (an OCG or OCMD) hidden?
    fn layer_hidden(&self, doc: &Document, o: &Object) -> bool {
        if self.hidden_layers.is_empty() {
            return false;
        }
        if let Some(r) = o.as_ref()
            && self.hidden_layers.contains(&r)
        {
            return true;
        }
        // A membership dictionary (default policy AnyOn): hidden when all its groups are.
        let d = doc.resolve(o);
        let Some(d) = d.as_dict() else { return false };
        if d.name(b"Type") != Some(b"OCMD") {
            return false;
        }
        let groups: Vec<ObjRef> = match d.get(b"OCGs").map(|g| (*doc.resolve(g)).clone()) {
            Some(Object::Array(a)) => a.iter().filter_map(Object::as_ref).collect(),
            Some(_) => d.get(b"OCGs").and_then(Object::as_ref).into_iter().collect(),
            None => Vec::new(),
        };
        !groups.is_empty() && groups.iter().all(|g| self.hidden_layers.contains(g))
    }

    fn hits(&self, b: [f64; 4]) -> bool {
        self.cover_all || self.rects.iter().any(|r| overlaps(*r, b, 0.0))
    }

    fn covered(&self, b: [f64; 4]) -> bool {
        self.cover_all || self.rects.iter().any(|r| contains(*r, b, 0.01))
    }

    /// Does a glyph box count as under a region? Any real overlap does (more than a fifth of
    /// the glyph or a point, whichever is less, in both directions), so neighbours that only
    /// touch an edge survive while partly covered glyphs go. Degenerate boxes (zero-size text)
    /// count when their origin is inside.
    fn glyph_hit(&self, b: [f64; 4], origin: (f64, f64)) -> bool {
        if self.cover_all {
            return true;
        }
        let (gw, gh) = (b[2] - b[0], b[3] - b[1]);
        if gw < 0.01 || gh < 0.01 {
            return self.rects.iter().any(|r| origin.0 >= r[0] && origin.0 <= r[2] && origin.1 >= r[1] && origin.1 <= r[3]);
        }
        let (mx, my) = ((gw * 0.2).min(1.0), (gh * 0.2).min(1.0));
        self.rects.iter().any(|r| {
            let ox = b[2].min(r[2]) - b[0].max(r[0]);
            let oy = b[3].min(r[3]) - b[1].max(r[1]);
            ox > mx && oy > my
        })
    }
}

fn res_dict(doc: &Document, res: &Dict, key: &[u8]) -> Dict {
    res.get(key).map(|o| doc.resolve(o)).and_then(|o| o.as_dict().cloned()).unwrap_or_default()
}

/// Does this font write vertically? Only a Type0 (composite) font can: its `/Encoding` is a
/// predefined CMap name ending in `-V` (Identity-V and the like), or an embedded CMap stream
/// whose `/WMode` is 1 (ISO 32000-2 §9.7.5).
fn is_vertical(doc: &Document, font: &Dict) -> bool {
    if font.name(b"Subtype") != Some(b"Type0".as_slice()) {
        return false;
    }
    match font.get(b"Encoding").map(|e| doc.resolve(e)).as_deref() {
        Some(Object::Name(n)) => n.ends_with(b"-V"),
        Some(Object::Stream(s)) => s.dict.int(b"WMode") == Some(1),
        _ => false,
    }
}

fn fresh_name(scope: &mut Scope<'_>, xobjects: &Dict) -> Vec<u8> {
    let mut i = scope.used_names.len() + 1;
    loop {
        let n = format!("PCRedacted{i}").into_bytes();
        if !xobjects.contains(&n) && !scope.used_names.contains(&n) {
            scope.used_names.push(n.clone());
            return n;
        }
        i += 1;
    }
}

/// Drop every `replaced` resource name whose `Do` no longer appears in the rewritten `content`,
/// so a full-rewrite save stops reaching the original image or form it named. A name that some
/// surviving `Do` still draws (the same image shown again outside a mark) is kept.
pub(crate) fn prune(xo: &mut Dict, replaced: &[Vec<u8>], content: &[Vec<u8>]) {
    if replaced.is_empty() {
        return;
    }
    let joined = Pieces::join(content);
    let ops = joined.parse().ops;
    let still_drawn = |n: &[u8]| ops.iter().any(|op| op.is("Do") && op.name(0) == Some(n));
    for n in replaced {
        if !still_drawn(n) {
            xo.remove(n);
        }
    }
}

/// Whether `content` draws the XObject `name` of the resource dictionary `xo`: directly, or
/// through a form that has no /Resources of its own (such a form draws through its caller's).
/// `None` when that cannot be told (a form that will not decode, or nesting past the limit).
fn content_draws(doc: &Document, content: &[Vec<u8>], xo: &Dict, name: &[u8], depth: usize, seen: &mut HashSet<ObjRef>) -> Option<bool> {
    let joined = Pieces::join(content);
    let ops = joined.parse().ops;
    for op in ops.iter().filter(|op| op.is("Do")) {
        let Some(n) = op.name(0) else { continue };
        if n == name {
            return Some(true);
        }
        let Some(r) = xo.get(n).and_then(Object::as_ref) else { continue };
        let obj = doc.get(r);
        let Object::Stream(s) = &*obj else { continue };
        if s.dict.name(b"Subtype") != Some(b"Form") || s.dict.contains(b"Resources") || !seen.insert(r) {
            continue;
        }
        if depth >= MAX_DEPTH {
            return None;
        }
        let Ok(data) = s.decoded() else { return None };
        match content_draws(doc, std::slice::from_ref(&data), xo, name, depth + 1, seen) {
            Some(false) => {}
            other => return other,
        }
    }
    Some(false)
}

fn content_uses_named_resource(
    doc: &Document,
    content: &[Vec<u8>],
    xo: &Dict,
    name: &[u8],
    depth: usize,
    seen: &mut HashSet<ObjRef>,
    matches: fn(&Op, &[u8]) -> bool,
) -> Option<bool> {
    let joined = Pieces::join(content);
    let ops = joined.parse().ops;
    if ops.iter().any(|op| matches(op, name)) {
        return Some(true);
    }
    for op in ops.iter().filter(|op| op.is("Do")) {
        let Some(n) = op.name(0) else { continue };
        let Some(r) = xo.get(n).and_then(Object::as_ref) else { continue };
        let obj = doc.get(r);
        let Object::Stream(s) = &*obj else { continue };
        if s.dict.name(b"Subtype") != Some(b"Form") || s.dict.contains(b"Resources") || !seen.insert(r) {
            continue;
        }
        if depth >= MAX_DEPTH {
            return None;
        }
        let Ok(data) = s.decoded() else { return None };
        match content_uses_named_resource(doc, std::slice::from_ref(&data), xo, name, depth + 1, seen, matches) {
            Some(false) => {}
            other => return other,
        }
    }
    Some(false)
}

/// Pattern colour / text-render state tracked while scanning whether content still paints a name.
#[derive(Clone, Default)]
struct PatternScan {
    fill_pattern: bool,
    stroke_pattern: bool,
    fill_name: Option<Vec<u8>>,
    stroke_name: Option<Vec<u8>>,
    /// Current fill pattern name resolves against the holder `/Pattern` being queried.
    fill_holder: bool,
    /// Current stroke pattern name resolves against the holder `/Pattern` being queried.
    stroke_holder: bool,
    render_mode: i64,
}

/// Whether colour operators in this content stream select names from the holder resource dict
/// (`content_uses_pattern`'s `resources`) or from a nested form's own `/Resources`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PatternNameScope {
    Holder,
    Foreign,
}

/// Memo key for scanning a form under a particular Pattern colour / scope state. Sibling `Do`s of
/// the same form with different colour state must re-scan; identical state must not (DAG fan-out).
/// `resources_fp` distinguishes resource-less forms under different Foreign parent resource maps.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PatternVisitKey {
    obj: ObjRef,
    fill_pattern: bool,
    stroke_pattern: bool,
    fill_name: Option<Vec<u8>>,
    stroke_name: Option<Vec<u8>>,
    fill_holder: bool,
    stroke_holder: bool,
    render_mode: i64,
    name_scope: PatternNameScope,
    resources_fp: u64,
}

impl PatternVisitKey {
    fn new(obj: ObjRef, gs: &PatternScan, name_scope: PatternNameScope, resources_fp: u64) -> Self {
        Self {
            obj,
            fill_pattern: gs.fill_pattern,
            stroke_pattern: gs.stroke_pattern,
            fill_name: gs.fill_name.clone(),
            stroke_name: gs.stroke_name.clone(),
            fill_holder: gs.fill_holder,
            stroke_holder: gs.stroke_holder,
            render_mode: gs.render_mode,
            name_scope,
            resources_fp,
        }
    }
}

/// Fingerprint of resource bindings a form body resolves against (XObject/ColorSpace/Pattern refs).
fn resources_fingerprint(doc: &Document, resources: &Dict) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for key in [b"XObject".as_slice(), b"ColorSpace", b"Pattern", b"Shading"] {
        let d = res_dict(doc, resources, key);
        let mut names: Vec<_> = d.iter().map(|(n, _)| n.to_vec()).collect();
        names.sort();
        for n in names {
            n.hash(&mut hasher);
            match d.get(&n) {
                Some(Object::Ref(r)) => {
                    r.num.hash(&mut hasher);
                    r.generation.hash(&mut hasher);
                }
                Some(Object::Name(nm)) => nm.hash(&mut hasher),
                Some(Object::Array(a)) => {
                    for o in a {
                        if let Object::Ref(r) = o {
                            r.num.hash(&mut hasher);
                            r.generation.hash(&mut hasher);
                        } else if let Object::Name(nm) = o {
                            nm.hash(&mut hasher);
                        }
                    }
                }
                _ => 0u8.hash(&mut hasher),
            }
        }
    }
    hasher.finish()
}

/// Cycle path plus memo of completed `(ObjRef, pattern-state)` visits for `content_uses_pattern`.
#[derive(Default)]
struct PatternUseScan {
    /// Objects currently on the recursion stack (cycle guard).
    path: HashSet<ObjRef>,
    /// Completed scans: `true` = form paints the queried holder name under that state.
    memo: HashMap<PatternVisitKey, bool>,
}

/// Bound on distinct `(ObjRef, pattern-state)` visits so a hostile form DAG cannot explode work.
const MAX_PATTERN_VISITS: usize = 4096;

fn content_uses_pattern(doc: &Document, content: &[Vec<u8>], resources: &Dict, name: &[u8], depth: usize) -> Option<bool> {
    let mut scan = PatternUseScan::default();
    content_uses_pattern_state(doc, content, resources, name, depth, &mut scan, PatternScan::default(), PatternNameScope::Holder)
}

/// Whether surviving content still paints an *inherited* Pattern name (caller map), ignoring
/// form-local `scn`/`SCN` of the same name (`PatternNameScope::Foreign`).
fn inherited_pattern_still_used(doc: &Document, content: &[Vec<u8>], resources: &Dict, name: &[u8], ownership: PatternOwnership) -> Option<bool> {
    let mut gs = PatternScan::default();
    match ownership {
        PatternOwnership::InheritedFill => {
            gs.fill_pattern = true;
            gs.fill_name = Some(name.to_vec());
            gs.fill_holder = true;
        }
        PatternOwnership::InheritedStroke => {
            gs.stroke_pattern = true;
            gs.stroke_name = Some(name.to_vec());
            gs.stroke_holder = true;
        }
        PatternOwnership::Local => {
            return content_uses_pattern(doc, content, resources, name, 0);
        }
    }
    let mut scan = PatternUseScan::default();
    content_uses_pattern_state(doc, content, resources, name, 0, &mut scan, gs, PatternNameScope::Foreign)
}

#[allow(clippy::too_many_arguments)]
fn content_uses_pattern_state(
    doc: &Document,
    content: &[Vec<u8>],
    resources: &Dict,
    name: &[u8],
    depth: usize,
    scan: &mut PatternUseScan,
    mut gs: PatternScan,
    name_scope: PatternNameScope,
) -> Option<bool> {
    let joined = Pieces::join(content);
    let ops = joined.parse().ops;
    let color_spaces = res_dict(doc, resources, b"ColorSpace");
    let xo = res_dict(doc, resources, b"XObject");
    let mut stack: Vec<PatternScan> = Vec::new();
    for op in &ops {
        match op.op.as_slice() {
            b"q" => stack.push(gs.clone()),
            b"Q" => {
                if let Some(prev) = stack.pop() {
                    gs = prev;
                }
            }
            b"CS" | b"cs" => {
                let pattern = is_pattern_color_space(doc, op, &color_spaces);
                if op.is("CS") {
                    gs.stroke_pattern = pattern;
                    if !pattern {
                        gs.stroke_name = None;
                        gs.stroke_holder = false;
                    }
                } else {
                    gs.fill_pattern = pattern;
                    if !pattern {
                        gs.fill_name = None;
                        gs.fill_holder = false;
                    }
                }
            }
            b"SCN" | b"scn" => {
                let selected = op.operands.iter().rev().find_map(Object::as_name).map(|n| n.to_vec());
                let holder = name_scope == PatternNameScope::Holder;
                if op.is("SCN") {
                    gs.stroke_name = selected;
                    gs.stroke_holder = holder;
                } else {
                    gs.fill_name = selected;
                    gs.fill_holder = holder;
                }
            }
            b"G" | b"RG" | b"K" => {
                gs.stroke_pattern = false;
                gs.stroke_name = None;
                gs.stroke_holder = false;
            }
            b"g" | b"rg" | b"k" => {
                gs.fill_pattern = false;
                gs.fill_name = None;
                gs.fill_holder = false;
            }
            b"Tr" => {
                gs.render_mode = op.num(0).unwrap_or(0.0) as i64;
            }
            b"Tj" | b"TJ" | b"'" | b"\"" => {
                let fill = matches!(gs.render_mode, 0 | 2 | 4 | 6);
                let stroke = matches!(gs.render_mode, 1 | 2 | 5 | 6);
                let paints_text = match op.op.as_slice() {
                    b"TJ" => op
                        .operands
                        .first()
                        .and_then(Object::as_array)
                        .is_some_and(|a| a.iter().any(|o| matches!(o, Object::String(s) if !s.bytes.is_empty()))),
                    _ => op.operands.iter().any(|o| matches!(o, Object::String(s) if !s.bytes.is_empty())),
                };
                if paints_text
                    && ((fill && gs.fill_holder && gs.fill_pattern && gs.fill_name.as_deref() == Some(name))
                        || (stroke && gs.stroke_holder && gs.stroke_pattern && gs.stroke_name.as_deref() == Some(name)))
                {
                    return Some(true);
                }
            }
            b"S" | b"s" if gs.stroke_holder && gs.stroke_pattern && gs.stroke_name.as_deref() == Some(name) => {
                return Some(true);
            }
            b"f" | b"F" | b"f*" if gs.fill_holder && gs.fill_pattern && gs.fill_name.as_deref() == Some(name) => {
                return Some(true);
            }
            b"B" | b"B*" | b"b" | b"b*"
                if (gs.fill_holder && gs.fill_pattern && gs.fill_name.as_deref() == Some(name))
                    || (gs.stroke_holder && gs.stroke_pattern && gs.stroke_name.as_deref() == Some(name)) =>
            {
                return Some(true);
            }
            b"Do" => {
                let Some(n) = op.name(0) else { continue };
                let Some(r) = xo.get(n).and_then(Object::as_ref) else { continue };
                let obj = doc.get(r);
                let Object::Stream(s) = &*obj else { continue };
                if s.dict.name(b"Subtype") != Some(b"Form") {
                    continue;
                }
                // Cycle: the same form already on this recursion path.
                if !scan.path.insert(r) {
                    continue;
                }
                if depth >= MAX_DEPTH {
                    scan.path.remove(&r);
                    return None;
                }
                // Forms inherit Pattern colour; a form with its own `/Resources` selects Pattern
                // names against that dict (Foreign). Resource-less children keep the parent's
                // scope — they inherit the foreign form's Resources, so scn must stay Foreign.
                let form_has_own = s.dict.contains(b"Resources");
                let form_res = s.dict.get(b"Resources").and_then(|r| doc.resolve(r).as_dict().cloned()).unwrap_or_else(|| resources.clone());
                let child_scope = if form_has_own { PatternNameScope::Foreign } else { name_scope };
                // Memo by body scope, Pattern colour state, and the resource map the body resolves
                // against (resource-less forms under different Foreign parents must not share a slot).
                let key = PatternVisitKey::new(r, &gs, child_scope, resources_fingerprint(doc, &form_res));
                if let Some(&cached) = scan.memo.get(&key) {
                    scan.path.remove(&r);
                    if cached {
                        return Some(true);
                    }
                    continue;
                }
                if scan.memo.len() >= MAX_PATTERN_VISITS {
                    scan.path.remove(&r);
                    return None;
                }
                let Ok(data) = s.decoded() else {
                    scan.path.remove(&r);
                    return None;
                };
                let used = content_uses_pattern_state(doc, std::slice::from_ref(&data), &form_res, name, depth + 1, scan, gs.clone(), child_scope);
                scan.path.remove(&r);
                match used {
                    Some(v) => {
                        scan.memo.insert(key, v);
                        if v {
                            return Some(true);
                        }
                    }
                    None => return None,
                }
            }
            _ => {}
        }
    }
    Some(false)
}

fn content_uses_shading(doc: &Document, content: &[Vec<u8>], xo: &Dict, name: &[u8], depth: usize, seen: &mut HashSet<ObjRef>) -> Option<bool> {
    content_uses_named_resource(doc, content, xo, name, depth, seen, |op, wanted| op.is("sh") && op.name(0) == Some(wanted))
}

/// Unlink the XObjects a rewrite dropped or replaced (`doomed`) from every page-tree resource
/// dictionary that still names them. The rewritten page has its own pruned /Resources, but the
/// originals stay reachable, and so stay in a full-rewrite save, when:
/// - the page inherited its /Resources from a /Pages node, which still lists them;
/// - several pages share one resource dictionary, and another page still refers to it;
/// - a form without /Resources drew them through the page's dictionary.
///
/// An entry goes unless a page that draws through that dictionary still draws the name (the same
/// image shown on another page, or again outside a mark). A dictionary that loses an entry is
/// replaced by a private copy on its node, so a dictionary object shared with other nodes is
/// left as it is for them. Retired properties are likewise unlinked only when none of the
/// holder's pages or inheriting forms names them. Fails closed when use cannot be determined.
pub(crate) fn unlink_doomed(doc: &mut Document, doomed: &[ObjRef], retired_properties: &[Object]) -> Result<(), RedactError> {
    if doomed.is_empty() && retired_properties.is_empty() {
        return Ok(());
    }
    let doomed: HashSet<ObjRef> = doomed.iter().copied().collect();
    let Some(top) = doc.root().and_then(|root| doc.get(root).as_dict().and_then(|d| d.reference(b"Pages"))) else { return Ok(()) };
    // Every page-tree node with a /Resources of its own, and the pages that draw through it
    // (the nearest such node above a page, or the page itself). Cycles are cut as in
    // `pdfcraft_model::pages`.
    let mut holders: Vec<(ObjRef, Vec<ObjRef>)> = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<(ObjRef, Option<usize>)> = vec![(top, None)];
    while let Some((node, mut holder)) = stack.pop() {
        if !seen.insert(node) || seen.len() > 1_000_000 {
            continue;
        }
        let obj = doc.get(node);
        let Some(d) = obj.as_dict() else { continue };
        if d.contains(b"Resources") {
            holders.push((node, Vec::new()));
            holder = Some(holders.len() - 1);
        }
        let is_pages = d.name(b"Type") == Some(b"Pages") || (d.contains(b"Kids") && d.name(b"Type") != Some(b"Page"));
        if is_pages {
            let kids = d.get(b"Kids").map(|k| doc.resolve(k)).and_then(|k| k.as_array().cloned()).unwrap_or_default();
            stack.extend(kids.iter().filter_map(Object::as_ref).map(|k| (k, holder)));
        } else if let Some(h) = holder.and_then(|i| holders.get_mut(i)) {
            h.1.push(node);
        }
    }
    let index: HashMap<ObjRef, usize> = pdfcraft_model::pages(doc).iter().enumerate().map(|(i, p)| (p.obj, i)).collect();
    let holder_nodes: Vec<ObjRef> = holders.iter().map(|(node, _)| *node).collect();
    for (node, users) in holders {
        let Some(mut res) = doc.get(node).as_dict().and_then(|d| d.get(b"Resources")).and_then(|r| doc.resolve(r).as_dict().cloned()) else {
            continue;
        };
        let mut xo = res_dict(doc, &res, b"XObject");
        let names: Vec<Vec<u8>> = xo.iter().filter(|(_, v)| v.as_ref().is_some_and(|r| doomed.contains(&r))).map(|(n, _)| n.to_vec()).collect();
        let properties = res_dict(doc, &res, b"Properties");
        let property_names: Vec<Vec<u8>> = properties.iter().filter(|(_, v)| retired_properties.contains(v)).map(|(n, _)| n.to_vec()).collect();
        let mut pattern_dict = res_dict(doc, &res, b"Pattern");
        let pattern_names: Vec<Vec<u8>> =
            pattern_dict.iter().filter(|(_, v)| v.as_ref().is_some_and(|r| doomed.contains(&r))).map(|(n, _)| n.to_vec()).collect();
        let mut shading_dict = res_dict(doc, &res, b"Shading");
        let shading_names: Vec<Vec<u8>> =
            shading_dict.iter().filter(|(_, v)| v.as_ref().is_some_and(|r| doomed.contains(&r))).map(|(n, _)| n.to_vec()).collect();
        if names.is_empty() && property_names.is_empty() && pattern_names.is_empty() && shading_names.is_empty() {
            continue;
        }
        let mut contents = Vec::with_capacity(users.len());
        for user in &users {
            let page = doc.get(*user).as_dict().cloned().unwrap_or_default();
            // A page whose content cannot be read may still draw the name: fail closed.
            contents.push(page_streams(doc, &page, index.get(user).copied().unwrap_or(0))?.1);
        }
        let mut pruned = false;
        for n in names {
            let mut drawn = Some(false);
            for content in &contents {
                drawn = content_draws(doc, content, &xo, &n, 0, &mut HashSet::new());
                if drawn != Some(false) {
                    break;
                }
            }
            match drawn {
                Some(true) => {}
                Some(false) => {
                    xo.remove(&n);
                    pruned = true;
                }
                None => return Err(RedactError::Residue(1)),
            }
        }
        if pruned {
            res.set(b"XObject".to_vec(), Object::Dict(xo.clone()));
        }
        for n in &pattern_names {
            let mut used = Some(false);
            for content in &contents {
                used = content_uses_pattern(doc, content, &res, n, 0);
                if used != Some(false) {
                    break;
                }
            }
            match used {
                Some(true) => {}
                Some(false) => {
                    pattern_dict.remove(n);
                    pruned = true;
                }
                None => return Err(RedactError::Residue(1)),
            }
        }
        if !pattern_names.is_empty() || res.get(b"Pattern").is_some() {
            if pattern_dict.is_empty() {
                res.remove(b"Pattern");
            } else {
                res.set(b"Pattern".to_vec(), Object::Dict(pattern_dict));
            }
        }
        for n in &shading_names {
            let mut used = Some(false);
            for content in &contents {
                used = content_uses_shading(doc, content, &xo, n, 0, &mut HashSet::new());
                if used != Some(false) {
                    break;
                }
            }
            match used {
                Some(true) => {}
                Some(false) => {
                    shading_dict.remove(n);
                    pruned = true;
                }
                None => return Err(RedactError::Residue(1)),
            }
        }
        if !shading_names.is_empty() || res.get(b"Shading").is_some() {
            if shading_dict.is_empty() {
                res.remove(b"Shading");
            } else {
                res.set(b"Shading".to_vec(), Object::Dict(shading_dict));
            }
        }
        pruned |= prune_retired_properties(doc, &mut res, &property_names, &contents)?;
        if pruned {
            doc.update_dict(node, |d| d.set(b"Resources".to_vec(), Object::Dict(res)))?;
        }
    }
    // Form XObjects and tiling-pattern resource dictionaries also name doomed paint: walk them
    // too, or a full save keeps shading/pattern samples reachable through those dicts alone.
    // Retired properties on forms are cleared in the same walk.
    unlink_nested_resources(doc, &holder_nodes, &doomed, retired_properties)?;
    Ok(())
}

/// Retire only properties removed from a rewritten scope, preserving names still used by any
/// content sharing this holder. Different pages' streams must never be concatenated together.
fn prune_retired_properties(doc: &Document, res: &mut Dict, names: &[Vec<u8>], contents: &[Vec<Vec<u8>>]) -> Result<bool, CosError> {
    if names.is_empty() {
        return Ok(false);
    }
    let mut used = HashSet::new();
    for content in contents {
        for op in resource_ops(doc, res, content)? {
            if matches!(op.op.as_slice(), b"BDC" | b"DP")
                && let Some(name) = op.name(1)
            {
                used.insert(name.to_vec());
            }
        }
    }
    let mut properties = res_dict(doc, res, b"Properties");
    let mut pruned = false;
    for name in names {
        if !used.contains(name) {
            pruned |= properties.remove(name).is_some();
        }
    }
    if pruned {
        if properties.is_empty() {
            res.remove(b"Properties");
        } else {
            res.set(b"Properties".to_vec(), Object::Dict(properties));
        }
    }
    Ok(pruned)
}

/// Walk Form XObject and tiling-pattern `/Resources`, unlinking doomed XObject/Pattern/Shading
/// entries and retired properties. Resource-less forms inherit their caller's dict (already
/// handled by the page-tree pass); forms/patterns with their own dicts are updated here.
fn unlink_nested_resources(doc: &mut Document, holders: &[ObjRef], doomed: &HashSet<ObjRef>, retired: &[Object]) -> Result<(), CosError> {
    if doomed.is_empty() && retired.is_empty() {
        return Ok(());
    }
    let mut pending: Vec<Dict> = holders
        .iter()
        .filter_map(|r| doc.get(*r).as_dict().and_then(|d| d.get(b"Resources")).and_then(|r| doc.resolve(r).as_dict().cloned()))
        .collect();
    let mut seen = HashSet::new();
    while let Some(resources) = pending.pop() {
        for key in [b"XObject".as_slice(), b"Pattern"] {
            for (_, value) in res_dict(doc, &resources, key).iter() {
                let Some(reference) = value.as_ref() else { continue };
                if !seen.insert(reference) {
                    continue;
                }
                if seen.len() > 1_000_000 {
                    return Err(CosError::Syntax { offset: 0, detail: "redaction could not fully inspect nested paint resources".into() });
                }
                let object = doc.get(reference);
                let Object::Stream(stream) = &*object else { continue };
                let is_form = key == b"XObject" && stream.dict.name(b"Subtype") == Some(b"Form");
                let is_tiling = key == b"Pattern" && stream.dict.int(b"PatternType").unwrap_or(0) == 1;
                if !is_form && !is_tiling {
                    continue;
                }
                let Some(mut res) = stream.dict.get(b"Resources").and_then(|r| doc.resolve(r).as_dict().cloned()) else {
                    continue;
                };
                let property_names: Vec<Vec<u8>> =
                    res_dict(doc, &res, b"Properties").iter().filter(|(_, value)| retired.contains(value)).map(|(name, _)| name.to_vec()).collect();
                let content = match stream.decoded() {
                    Ok(d) => vec![d],
                    Err(error) => {
                        // Doomed paint can still be unlinked without reading the stream. Retired
                        // properties need a usage scan: fail closed when the form will not decode.
                        if !property_names.is_empty() {
                            return Err(error);
                        }
                        let pruned = prune_unused_doomed_entries(doc, &mut res, doomed, &[])?;
                        if pruned {
                            doc.update_dict(reference, |d| d.set(b"Resources".to_vec(), Object::Dict(res.clone())))?;
                        }
                        pending.push(res);
                        continue;
                    }
                };
                let mut pruned = prune_unused_doomed_entries(doc, &mut res, doomed, &content)?;
                if !property_names.is_empty() {
                    pruned |= prune_retired_properties(doc, &mut res, &property_names, std::slice::from_ref(&content))?;
                }
                if pruned {
                    doc.update_dict(reference, |d| d.set(b"Resources".to_vec(), Object::Dict(res.clone())))?;
                }
                pending.push(res);
            }
        }
    }
    Ok(())
}

/// Drop doomed entries from this holder only when its surviving content no longer uses them.
fn prune_unused_doomed_entries(doc: &Document, res: &mut Dict, doomed: &HashSet<ObjRef>, content: &[Vec<u8>]) -> Result<bool, CosError> {
    let mut pruned = false;
    let mut xo = res_dict(doc, res, b"XObject");
    let doomed_xo: Vec<Vec<u8>> = xo.iter().filter(|(_, v)| v.as_ref().is_some_and(|r| doomed.contains(&r))).map(|(n, _)| n.to_vec()).collect();
    for name in doomed_xo {
        match content_draws(doc, content, &xo, &name, 0, &mut HashSet::new()) {
            Some(true) => {}
            Some(false) => {
                xo.remove(&name);
                pruned = true;
            }
            None => return Err(CosError::Syntax { offset: 0, detail: "redaction could not fully inspect shared XObject resources".into() }),
        }
    }
    if !xo.is_empty() || res.get(b"XObject").is_some() {
        if xo.is_empty() {
            res.remove(b"XObject");
        } else {
            res.set(b"XObject".to_vec(), Object::Dict(xo.clone()));
        }
    }
    let mut patterns = res_dict(doc, res, b"Pattern");
    let doomed_patterns: Vec<Vec<u8>> =
        patterns.iter().filter(|(_, v)| v.as_ref().is_some_and(|r| doomed.contains(&r))).map(|(n, _)| n.to_vec()).collect();
    for name in doomed_patterns {
        match content_uses_pattern(doc, content, res, &name, 0) {
            Some(true) => {}
            Some(false) => {
                patterns.remove(&name);
                pruned = true;
            }
            None => return Err(CosError::Syntax { offset: 0, detail: "redaction could not fully inspect shared pattern resources".into() }),
        }
    }
    if !patterns.is_empty() || res.get(b"Pattern").is_some() {
        if patterns.is_empty() {
            res.remove(b"Pattern");
        } else {
            res.set(b"Pattern".to_vec(), Object::Dict(patterns));
        }
    }
    let mut shadings = res_dict(doc, res, b"Shading");
    let doomed_shadings: Vec<Vec<u8>> =
        shadings.iter().filter(|(_, v)| v.as_ref().is_some_and(|r| doomed.contains(&r))).map(|(n, _)| n.to_vec()).collect();
    for name in doomed_shadings {
        match content_uses_shading(doc, content, &xo, &name, 0, &mut HashSet::new()) {
            Some(true) => {}
            Some(false) => {
                shadings.remove(&name);
                pruned = true;
            }
            None => return Err(CosError::Syntax { offset: 0, detail: "redaction could not fully inspect shared shading resources".into() }),
        }
    }
    if !shadings.is_empty() || res.get(b"Shading").is_some() {
        if shadings.is_empty() {
            res.remove(b"Shading");
        } else {
            res.set(b"Shading".to_vec(), Object::Dict(shadings));
        }
    }
    Ok(pruned)
}

/// The clip that hides everything inside each region: one even-odd clip per region (a big
/// rectangle with the region cut out), in the current user space. Returns `None` when the CTM
/// can't be inverted (nothing is painted then anyway).
fn clip_out(rects: &[[f64; 4]], ctm: &Matrix, around: [f64; 4]) -> Option<Vec<Op>> {
    let inv = ctm.invert()?;
    let mut ops = Vec::new();
    let big = [around[0] - 10.0, around[1] - 10.0, around[2] + 10.0, around[3] + 10.0];
    for r in rects.iter().filter(|r| overlaps(**r, around, 0.0)) {
        let outer = [(big[0], big[1]), (big[2], big[1]), (big[2], big[3]), (big[0], big[3])];
        let inner = [(r[0], r[1]), (r[0], r[3]), (r[2], r[3]), (r[2], r[1])];
        for poly in [outer, inner] {
            for (k, (x, y)) in poly.iter().enumerate() {
                let (u, v) = inv.apply(*x, *y);
                ops.push(Op::new(if k == 0 { "m" } else { "l" }, vec![num(u), num(v)]));
            }
            ops.push(Op::new("h", vec![]));
        }
        ops.push(Op::new("W*", vec![]));
        ops.push(Op::new("n", vec![]));
    }
    Some(ops)
}

fn resource_ops(doc: &Document, res: &Dict, content: &[Vec<u8>]) -> Result<Vec<Op>, CosError> {
    let parsed = Pieces::join(content).parse();
    if parsed.skipped > 0 || parsed.ops.len() > 2_000_000 {
        return Err(CosError::Syntax { offset: 0, detail: "redaction could not fully inspect property resources".into() });
    }
    let mut ops = parsed.ops;
    let xobjects = res_dict(doc, res, b"XObject");
    let mut seen = HashSet::new();
    let mut cursor = 0;
    while cursor < ops.len() {
        let op = &ops[cursor];
        if op.is("Do")
            && let Some(r) = op.name(0).and_then(|n| xobjects.get(n)).and_then(Object::as_ref)
            && seen.insert(r)
            && let Object::Stream(s) = &*doc.get(r)
            && s.dict.name(b"Subtype") == Some(b"Form")
            && s.dict.get(b"Resources").is_none_or(|r| doc.resolve(r).as_dict().is_none())
        {
            let parsed = pdfcraft_content::parse(&s.decoded()?);
            if seen.len() > 2_000_000 || ops.len().saturating_add(parsed.ops.len()) > 2_000_000 || parsed.skipped > 0 {
                return Err(CosError::Syntax { offset: 0, detail: "redaction could not fully inspect inherited form resources".into() });
            }
            ops.extend(parsed.ops);
        }
        cursor += 1;
    }
    Ok(ops)
}

pub(crate) fn prune_properties(doc: &Document, res: &mut Dict, content: &[Vec<u8>]) -> Result<Vec<Object>, CosError> {
    let mut properties = res_dict(doc, res, b"Properties");
    if properties.is_empty() {
        return Ok(Vec::new());
    }
    let mut retired = Vec::new();
    let ops = resource_ops(doc, res, content)?;
    let names: Vec<Vec<u8>> = properties.iter().map(|(n, _)| n.to_vec()).collect();
    for name in names {
        if !ops.iter().any(|op| matches!(op.op.as_slice(), b"BDC" | b"DP") && op.name(1) == Some(&name))
            && let Some(value) = properties.remove(&name)
        {
            retired.push(value);
        }
    }
    if properties.is_empty() {
        res.remove(b"Properties");
    } else {
        res.set(b"Properties".to_vec(), Object::Dict(properties));
    }
    Ok(retired)
}

fn prune_form_resources(doc: &Document, res: &mut Dict, content: &[Vec<u8>]) -> Result<(), CosError> {
    let ops = resource_ops(doc, res, content)?;
    let mut xo = res_dict(doc, res, b"XObject");
    let names: Vec<Vec<u8>> = xo.iter().map(|(n, _)| n.to_vec()).collect();
    for name in names {
        if !ops.iter().any(|op| op.is("Do") && op.name(0) == Some(&name)) {
            xo.remove(&name);
        }
    }
    res.set(b"XObject".to_vec(), Object::Dict(xo));
    Ok(())
}

/// One glyph of a shown string.
struct Glyph {
    bytes: std::ops::Range<usize>,
    /// Advance in unscaled text space (before `Th`).
    advance: f64,
    hit: bool,
}

/// Process a scope's content streams (state flows from one stream to the next).
pub(crate) fn process(doc: &mut Document, scope: &mut Scope<'_>, streams: &[Vec<u8>], resources: &Dict, ctm: Matrix) -> Output {
    process_with_paint(doc, scope, streams, resources, ctm, InheritedPaint::default())
}

fn process_with_paint(
    doc: &mut Document,
    scope: &mut Scope<'_>,
    streams: &[Vec<u8>],
    resources: &Dict,
    ctm: Matrix,
    inherit: InheritedPaint,
) -> Output {
    let mut out = Output::default();
    let fallback = Rc::new(Metrics::fallback());
    let mut gs = Gs {
        ctm,
        font: fallback.clone(),
        vertical: false,
        size: 0.0,
        char_spacing: 0.0,
        word_spacing: 0.0,
        render_mode: 0,
        scale: 1.0,
        leading: 0.0,
        rise: 0.0,
        fill_pattern: inherit.fill_pattern,
        stroke_pattern: inherit.stroke_pattern,
        // Explicit ownership from the parent — not recomputed from "any Pattern colour selected".
        fill_from_caller: inherit.fill_from_caller,
        stroke_from_caller: inherit.stroke_from_caller,
        fill_pattern_name: inherit.fill_pattern_name,
        stroke_pattern_name: inherit.stroke_pattern_name,
    };
    let mut stack: Vec<Gs> = Vec::new();
    let (mut tm, mut tlm) = (Matrix::IDENTITY, Matrix::IDENTITY);
    let fonts_res = res_dict(doc, resources, b"Font");
    let mut xobjects = res_dict(doc, resources, b"XObject");
    let mut patterns = res_dict(doc, resources, b"Pattern");
    // Per-channel caller maps for inherited colour. Merge names the form does not define so
    // resource-less-style lookups work; a form-local same name must not override inherited paint.
    let fill_caller_patterns = inherit.fill_patterns.clone();
    let stroke_caller_patterns = inherit.stroke_patterns.clone();
    for (name, value) in fill_caller_patterns.iter().chain(stroke_caller_patterns.iter()) {
        if !patterns.contains(name) {
            patterns.set(name.to_vec(), value.clone());
        }
    }
    let color_spaces = res_dict(doc, resources, b"ColorSpace");
    let mut shadings = res_dict(doc, resources, b"Shading");
    // The current path: its operators, its bounding box in user space, and whether it clips.
    let mut path: Vec<Op> = Vec::new();
    let mut path_box: Option<[f64; 4]> = None;
    let mut clip = false;
    let mut forced_change = false;

    // The streams are one content stream in pieces, which may be split between any two tokens
    // (ISO 32000-2 §7.8.2): an operator's operands can end one piece and the operator start the
    // next. Parse them joined, then give each operator back to the piece its keyword is in.
    let joined = Pieces::join(streams);
    let mut parsed = joined.parse();
    // A rewritten piece loses its comments, so keep where they began and ended: a comment that
    // ran on into the next piece still hides that piece's first line.
    let comment_edges = joined.comment_edges(&parsed);
    // Layer removal also changes enclosing replacement spans, so remember the operators before
    // any cleanup, not just the survivors of the layer pass.
    let original = parsed.ops.clone();
    if !scope.hidden_layers.is_empty() {
        let props = res_dict(doc, resources, b"Properties");
        // Seed from inherited Pattern colour so a form that only paints under a hidden OC still
        // attributes the caller's pattern name (ISO inherit has no scn in the form stream).
        let seed = HiddenLayerPatternGs {
            fill_pattern: gs.fill_pattern,
            stroke_pattern: gs.stroke_pattern,
            fill_name: gs.fill_pattern_name.clone(),
            stroke_name: gs.stroke_pattern_name.clone(),
            fill_from_caller: gs.fill_from_caller,
            stroke_from_caller: gs.stroke_from_caller,
            render_mode: gs.render_mode,
        };
        let stripped = strip_hidden_layers(doc, scope, parsed.ops, &props, &color_spaces, seed);
        parsed.ops = stripped.ops;
        if stripped.blocks > 0 {
            scope.layer_blocks += stripped.blocks;
            forced_change = true;
        }
        let stripped_shadings = stripped.shadings;
        let stripped_patterns = stripped.patterns;
        let visible_patterns = stripped.visible_patterns;
        // Ops under a hidden layer never reach the `sh` / pattern-paint handlers, so doom those
        // resources here when surviving content no longer paints them — including via resource-less
        // forms that inherit this scope's maps.
        let kept_bytes = serialize_ops(&parsed.ops);
        for name in stripped_shadings {
            // Fail closed: an unreadable nested form may still paint the shading.
            let still_used = content_uses_shading(doc, std::slice::from_ref(&kept_bytes), &xobjects, &name, 0, &mut HashSet::new()).unwrap_or(true);
            if still_used {
                continue;
            }
            let Some(entry) = shadings.get(&name).cloned() else { continue };
            if scope.mode == Mode::Verify {
                out.residue += 1;
                continue;
            }
            doom_paint_value(doc, &entry, &mut out.doomed);
            shadings.remove(&name);
            if !out.replaced_shadings.iter().any(|n| n == &name) {
                out.replaced_shadings.push(name);
            }
            forced_change = true;
        }
        for (name, ownership) in stripped_patterns {
            let still_visible = visible_patterns.iter().any(|(n, o)| n == &name && *o == ownership);
            // Inherited paint must not treat a form-local same-name `scn` as "still using" the
            // caller pattern — scan with Foreign scope and a from_caller colour seed so only
            // holder (inherited) paints count.
            let still_named = match ownership {
                PatternOwnership::Local => content_uses_pattern(doc, std::slice::from_ref(&kept_bytes), resources, &name, 0).unwrap_or(true),
                PatternOwnership::InheritedFill | PatternOwnership::InheritedStroke => {
                    inherited_pattern_still_used(doc, std::slice::from_ref(&kept_bytes), resources, &name, ownership).unwrap_or(true)
                }
            };
            if still_visible || still_named {
                continue;
            }
            let entry = match ownership {
                PatternOwnership::Local => patterns.get(&name).cloned(),
                PatternOwnership::InheritedFill => fill_caller_patterns.get(&name).cloned(),
                PatternOwnership::InheritedStroke => stroke_caller_patterns.get(&name).cloned(),
            };
            let Some(entry) = entry else { continue };
            if scope.mode == Mode::Verify {
                out.residue += 1;
                continue;
            }
            match ownership {
                PatternOwnership::Local => {
                    doom_paint_value(doc, &entry, &mut out.doomed);
                    record_pattern_doom(&mut out, &mut patterns, &name, ownership);
                }
                PatternOwnership::InheritedFill | PatternOwnership::InheritedStroke => {
                    // Candidate only: do not push the ObjRef into `doomed` here — the caller may
                    // still paint this shared pattern. Bubble a replacement-less name; the holder
                    // dooms/unlinks only after `install_patterns` confirms the name is unused.
                    record_pattern_doom(&mut out, &mut patterns, &name, ownership);
                    let entry_ref = entry.as_ref();
                    if !out.candidate_pattern_dooms.iter().any(|c| c.name == name && c.ownership == ownership && c.entry.as_ref() == entry_ref) {
                        out.candidate_pattern_dooms.push(CandidatePatternDoom { name: name.clone(), entry, ownership });
                    }
                }
            }
            forced_change = true;
        }
    }
    let mut pieces: Vec<Vec<Op>> = streams.iter().map(|_| Vec::new()).collect();
    let mut rewrite: Vec<bool> = vec![forced_change; streams.len()];
    for op in parsed.ops {
        let (first, last) = joined.pieces_of(&op);
        // An operator split across pieces is written whole into its keyword's piece, so every
        // piece it spans is rewritten.
        if first < last {
            for r in rewrite.iter_mut().take(last + 1).skip(first) {
                *r = true;
            }
        }
        if let Some(p) = pieces.get_mut(last) {
            p.push(op);
        }
    }

    let mut processed = Vec::new();
    for (piece, mut changed) in pieces.into_iter().zip(rewrite) {
        let mut ops: Vec<Op> = Vec::with_capacity(piece.len());
        for op in piece {
            let o = op.op.as_slice();
            // Path construction.
            if matches!(o, b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" | b"W" | b"W*") {
                let pts: Vec<(f64, f64)> = match o {
                    b"re" => op.nums::<4>().map(|[x, y, w, h]| vec![(x, y), (x + w, y), (x, y + h), (x + w, y + h)]).unwrap_or_default(),
                    b"h" | b"W" | b"W*" => Vec::new(),
                    _ => op.operands.iter().filter_map(Object::as_f64).collect::<Vec<_>>().as_chunks::<2>().0.iter().map(|p| (p[0], p[1])).collect(),
                };
                for (x, y) in pts {
                    let (u, v) = gs.ctm.apply(x, y);
                    path_box = Some(match path_box {
                        None => [u, v, u, v],
                        Some(b) => [b[0].min(u), b[1].min(v), b[2].max(u), b[3].max(v)],
                    });
                }
                clip |= matches!(o, b"W" | b"W*");
                path.push(op);
                continue;
            }
            if matches!(o, b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n") {
                let body = std::mem::take(&mut path);
                let bbox = path_box.take();
                let clips = std::mem::replace(&mut clip, false);
                let paint_hit = o != b"n" && bbox.is_some_and(|b| scope.hits(b));
                // Patterns painted under a mark must be rewritten (or counted) even when the path
                // clip hides them on screen — their content stream would otherwise survive.
                if paint_hit {
                    let fill = matches!(o, b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*");
                    let stroke = matches!(o, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*");
                    if fill
                        && gs.fill_pattern
                        && let Some(name) = gs.fill_pattern_name.clone()
                    {
                        let own = PatternOwnership::fill(gs.fill_from_caller);
                        let entry = if gs.fill_from_caller { fill_caller_patterns.get(&name).cloned() } else { patterns.get(&name).cloned() };
                        if let Some(entry) = entry {
                            rewrite_pattern(doc, scope, &name, &gs, resources, &mut patterns, entry, own, &mut out);
                        }
                    }
                    if stroke
                        && gs.stroke_pattern
                        && let Some(name) = gs.stroke_pattern_name.clone()
                    {
                        let own = PatternOwnership::stroke(gs.stroke_from_caller);
                        let entry = if gs.stroke_from_caller { stroke_caller_patterns.get(&name).cloned() } else { patterns.get(&name).cloned() };
                        if let Some(entry) = entry {
                            rewrite_pattern(doc, scope, &name, &gs, resources, &mut patterns, entry, own, &mut out);
                        }
                    }
                }
                let hit = scope.mode == Mode::Apply && paint_hit;
                if !hit {
                    ops.extend(body);
                    ops.push(op);
                    continue;
                }
                let b = bbox.unwrap_or_default();
                changed = true;
                if scope.covered(b) {
                    scope.report.paths_removed += 1;
                    if clips {
                        // Keep the clipping, drop the painting.
                        ops.extend(body);
                        ops.push(Op::new("n", vec![]));
                    }
                } else if clips {
                    // A clip-and-paint path can't be wrapped in q/Q without losing its clip:
                    // paint it clipped, then set its clip with a no-op path.
                    scope.report.paths_clipped += 1;
                    if let Some(c) = clip_out(scope.rects, &gs.ctm, b) {
                        let plain: Vec<Op> = body.iter().filter(|p| !p.is("W") && !p.is("W*")).cloned().collect();
                        ops.push(Op::new("q", vec![]));
                        ops.extend(c);
                        ops.extend(plain);
                        ops.push(op);
                        ops.push(Op::new("Q", vec![]));
                    }
                    ops.extend(body);
                    ops.push(Op::new("n", vec![]));
                } else {
                    scope.report.paths_clipped += 1;
                    if let Some(c) = clip_out(scope.rects, &gs.ctm, b) {
                        ops.push(Op::new("q", vec![]));
                        ops.extend(c);
                        ops.extend(body);
                        ops.push(op);
                        ops.push(Op::new("Q", vec![]));
                    }
                }
                continue;
            }
            if !path.is_empty() {
                // A path not ended by a painting operator: pass it through.
                ops.append(&mut path);
                path_box = None;
                clip = false;
            }
            match o {
                b"q" => stack.push(gs.clone()),
                b"Q" => {
                    if let Some(g) = stack.pop() {
                        gs = g;
                    }
                }
                b"cm" => {
                    if let Some(m) = op.nums::<6>() {
                        gs.ctm = Matrix(m).then(&gs.ctm);
                    }
                }
                b"BT" => {
                    tm = Matrix::IDENTITY;
                    tlm = Matrix::IDENTITY;
                }
                b"Tf" => {
                    gs.size = op.num(1).unwrap_or(gs.size);
                    if let Some(name) = op.name(0) {
                        let font_dict = fonts_res.get(name).and_then(|f| doc.resolve(f).as_dict().cloned());
                        gs.vertical = font_dict.as_ref().is_some_and(|d| is_vertical(doc, d));
                        gs.font = match scope.fonts.get(name) {
                            Some(f) => f.clone(),
                            None => {
                                let m = font_dict.as_ref().map(|d| Rc::new(Metrics::from_dict(doc, d))).unwrap_or_else(|| fallback.clone());
                                scope.fonts.insert(name.to_vec(), m.clone());
                                m
                            }
                        };
                    }
                }
                b"Tc" => gs.char_spacing = op.num(0).unwrap_or(0.0),
                b"Tw" => gs.word_spacing = op.num(0).unwrap_or(0.0),
                b"Tz" => gs.scale = op.num(0).unwrap_or(100.0) / 100.0,
                b"TL" => gs.leading = op.num(0).unwrap_or(0.0),
                b"Ts" => gs.rise = op.num(0).unwrap_or(0.0),
                b"Tr" => gs.render_mode = op.num(0).unwrap_or(0.0) as i64,
                b"Td" | b"TD" => {
                    if let Some([x, y]) = op.nums::<2>() {
                        if o == b"TD" {
                            gs.leading = -y;
                        }
                        tlm = Matrix::translate(x, y).then(&tlm);
                        tm = tlm;
                    }
                }
                b"Tm" => {
                    if let Some(m) = op.nums::<6>() {
                        tlm = Matrix(m);
                        tm = tlm;
                    }
                }
                b"T*" => {
                    tlm = Matrix::translate(0.0, -gs.leading).then(&tlm);
                    tm = tlm;
                }
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    if o == b"\"" {
                        gs.word_spacing = op.num(0).unwrap_or(gs.word_spacing);
                        gs.char_spacing = op.num(1).unwrap_or(gs.char_spacing);
                    }
                    if matches!(o, b"'" | b"\"") {
                        tlm = Matrix::translate(0.0, -gs.leading).then(&tlm);
                        tm = tlm;
                    }
                    let items: Vec<Object> = match o {
                        b"TJ" => op.operands.first().and_then(Object::as_array).cloned().unwrap_or_default(),
                        _ => op.operands.last().cloned().into_iter().collect(),
                    };
                    // Vertical-writing text is laid out horizontally by `show`, so its glyphs are
                    // never matched against a region. Rather than ship a document whose vertical
                    // text was silently left under a mark, record it so apply can fail closed.
                    // (Full vertical-text removal is a future enhancement.)
                    if gs.vertical
                        && scope.mode == Mode::Apply
                        && scope.hidden_text.is_none()
                        && !scope.rects.is_empty()
                        && items.iter().any(|o| matches!(o, Object::String(s) if !s.bytes.is_empty()))
                    {
                        out.vertical = true;
                    }
                    let (new_items, removed) = show(scope, &gs, &mut tm, &items);
                    if removed == 0 {
                        ops.push(op);
                        continue;
                    }
                    let fill_pattern_text = matches!(gs.render_mode, 0 | 2 | 4 | 6) && gs.fill_pattern;
                    let stroke_pattern_text = matches!(gs.render_mode, 1 | 2 | 5 | 6) && gs.stroke_pattern;
                    if fill_pattern_text && let Some(name) = gs.fill_pattern_name.clone() {
                        let own = PatternOwnership::fill(gs.fill_from_caller);
                        let entry = if gs.fill_from_caller { fill_caller_patterns.get(&name).cloned() } else { patterns.get(&name).cloned() };
                        if let Some(entry) = entry {
                            rewrite_pattern(doc, scope, &name, &gs, resources, &mut patterns, entry, own, &mut out);
                        }
                    }
                    if stroke_pattern_text && let Some(name) = gs.stroke_pattern_name.clone() {
                        let own = PatternOwnership::stroke(gs.stroke_from_caller);
                        let entry = if gs.stroke_from_caller { stroke_caller_patterns.get(&name).cloned() } else { patterns.get(&name).cloned() };
                        if let Some(entry) = entry {
                            rewrite_pattern(doc, scope, &name, &gs, resources, &mut patterns, entry, own, &mut out);
                        }
                    }
                    if scope.mode == Mode::Verify {
                        out.residue += removed;
                        ops.push(op);
                        continue;
                    }
                    changed = true;
                    scope.report.glyphs += removed;
                    match o {
                        b"\"" => {
                            ops.push(Op::new("Tw", vec![num(gs.word_spacing)]));
                            ops.push(Op::new("Tc", vec![num(gs.char_spacing)]));
                            ops.push(Op::new("T*", vec![]));
                        }
                        b"'" => ops.push(Op::new("T*", vec![])),
                        _ => {}
                    }
                    ops.push(Op::new("TJ", vec![Object::Array(new_items)]));
                    continue;
                }
                b"BI" => {
                    let b = gs.ctm.bbox([0.0, 0.0, 1.0, 1.0]);
                    if scope.hits(b) {
                        if scope.mode == Mode::Verify {
                            out.residue += 1;
                        } else {
                            scope.report.images_removed += 1;
                            changed = true;
                            continue;
                        }
                    }
                }
                b"sh" => {
                    // A shading under a mark keeps its samples if only clipped; drop the paint
                    // and unlink the shading so a reader that ignores clips cannot recover them.
                    // Direct (non-indirect) /Shading dictionaries are removed by name the same way.
                    let hits = scope.cover_all || (!scope.rects.is_empty() && scope.hits([-1e6, -1e6, 1e6, 1e6]));
                    if hits {
                        if scope.mode == Mode::Verify {
                            out.residue += 1;
                            ops.push(op);
                            continue;
                        }
                        if let Some(name) = op.name(0).map(|n| n.to_vec())
                            && let Some(entry) = shadings.get(&name).cloned()
                        {
                            doom_paint_value(doc, &entry, &mut out.doomed);
                            shadings.remove(&name);
                            out.replaced_shadings.push(name);
                        }
                        changed = true;
                        continue;
                    }
                }
                b"CS" | b"cs" => {
                    let stroke = o == b"CS";
                    let pattern = is_pattern_color_space(doc, &op, &color_spaces);
                    if stroke {
                        gs.stroke_pattern = pattern;
                        if !pattern {
                            gs.stroke_pattern_name = None;
                            gs.stroke_from_caller = false;
                        }
                    } else {
                        gs.fill_pattern = pattern;
                        if !pattern {
                            gs.fill_pattern_name = None;
                            gs.fill_from_caller = false;
                        }
                    }
                }
                b"SCN" | b"scn" if (o == b"SCN" && gs.stroke_pattern) || (o == b"scn" && gs.fill_pattern) => {
                    let name = op.operands.iter().rev().find_map(Object::as_name).map(|n| n.to_vec());
                    // Local colour selection resolves against this scope's resources, not the caller.
                    if o == b"SCN" {
                        gs.stroke_pattern_name = name;
                        gs.stroke_from_caller = false;
                    } else {
                        gs.fill_pattern_name = name;
                        gs.fill_from_caller = false;
                    }
                }
                b"G" | b"RG" | b"K" => {
                    gs.stroke_pattern = false;
                    gs.stroke_pattern_name = None;
                    gs.stroke_from_caller = false;
                }
                b"g" | b"rg" | b"k" => {
                    gs.fill_pattern = false;
                    gs.fill_pattern_name = None;
                    gs.fill_from_caller = false;
                }
                b"Do" => {
                    if let Some(new) =
                        xobject(doc, scope, &op, &gs, resources, &mut xobjects, &patterns, &fill_caller_patterns, &stroke_caller_patterns, &mut out)
                    {
                        changed = true;
                        if let Some(n) = new {
                            ops.push(n);
                        }
                        continue;
                    }
                }
                _ => {}
            }
            ops.push(op);
        }
        if !path.is_empty() {
            ops.append(&mut path);
        }
        processed.push((ops, changed));
    }
    if scope.mode == Mode::Apply {
        clean_replacements(doc, resources, &original, &mut processed, scope.report);
    }
    for ((ops, changed), (comment_in, comment_out)) in processed.into_iter().zip(comment_edges) {
        out.streams.push(changed.then(|| {
            // The piece before still ends inside a comment: end it before the first operator.
            let mut bytes = if comment_in { b"\n".to_vec() } else { Vec::new() };
            bytes.extend(serialize_ops(&ops));
            // The piece ended inside a comment that hid the start of the next one: keep it open.
            if comment_out {
                bytes.push(b'%');
            }
            bytes
        }));
    }
    out
}

fn clean_replacements(doc: &Document, resources: &Dict, original: &[Op], processed: &mut [(Vec<Op>, bool)], report: &mut Report) {
    let originals: HashMap<usize, &Op> = original.iter().map(|op| (op.span.start, op)).collect();
    let unchanged: HashSet<usize> =
        processed.iter().flat_map(|(ops, _)| ops).filter(|op| originals.get(&op.span.start) == Some(op)).map(|op| op.span.start).collect();
    let mut stack = Vec::new();
    let mut affected = HashSet::new();
    for op in original {
        match op.op.as_slice() {
            b"BDC" | b"BMC" => stack.push(op.span.start),
            b"EMC" => {
                stack.pop();
            }
            _ if !unchanged.contains(&op.span.start) => affected.extend(stack.iter().copied()),
            _ => {}
        }
    }
    let properties = res_dict(doc, resources, b"Properties");
    for (ops, changed) in processed {
        for op in ops {
            if !op.is("BDC") || !affected.contains(&op.span.start) {
                continue;
            }
            let property = match op.operands.get(1) {
                Some(Object::Name(name)) => properties.get(name).map(|p| doc.resolve(p)),
                Some(p) => Some(doc.resolve(p)),
                None => None,
            };
            if let Some(mut dict) = property.and_then(|p| p.as_dict().cloned()) {
                let mut stripped = false;
                for key in [&b"ActualText"[..], b"Alt", b"E", b"T"] {
                    stripped |= dict.remove(key).is_some();
                }
                if stripped && let Some(property) = op.operands.get_mut(1) {
                    *property = Object::Dict(dict);
                    *changed = true;
                    report.replacement_text += 1;
                }
            }
        }
    }
}

/// Lay out a shown string (or `TJ` array) glyph by glyph, advancing `tm`. Returns the `TJ`
/// items with the glyphs under a region replaced by displacements, and how many were removed.
fn show(scope: &Scope<'_>, gs: &Gs, tm: &mut Matrix, items: &[Object]) -> (Vec<Object>, usize) {
    let f = &gs.font;
    let size = gs.size;
    let mut out: Vec<Object> = Vec::new();
    let mut removed = 0;
    let push_num = |out: &mut Vec<Object>, v: f64| {
        if v == 0.0 {
            return;
        }
        if let Some(last) = out.last_mut()
            && let Some(prev) = last.as_f64()
        {
            *last = num(prev + v);
            return;
        }
        out.push(num(v));
    };
    for item in items {
        match item {
            Object::String(s) => {
                let bytes = &s.bytes;
                let mut glyphs = Vec::new();
                let mut pos = 0;
                for (code, len) in f.codes(bytes) {
                    let w0 = f.width(code);
                    let spacing = gs.char_spacing + if f.is_space(code, len) { gs.word_spacing } else { 0.0 };
                    let trm = Matrix([size * gs.scale, 0.0, 0.0, size, 0.0, gs.rise]).then(tm).then(&gs.ctm);
                    let b = trm.bbox([0.0, f.descent, w0, f.ascent]);
                    let origin = trm.apply(0.0, 0.0);
                    let advance = w0 * size + spacing;
                    let hit = match scope.hidden_text {
                        // Invisible (Tr 3) and clip-only (Tr 7) text, or text wholly off the page.
                        Some(page) => {
                            let degenerate = b[2] - b[0] < 0.01 && b[3] - b[1] < 0.01;
                            matches!(gs.render_mode, 3 | 7) || !(overlaps(page, b, 0.0) || degenerate)
                        }
                        None => scope.glyph_hit(b, origin),
                    };
                    glyphs.push(Glyph { bytes: pos..pos + len, advance, hit });
                    *tm = Matrix::translate(advance * gs.scale, 0.0).then(tm);
                    pos += len;
                }
                let mut run: Vec<u8> = Vec::new();
                for g in &glyphs {
                    if g.hit {
                        removed += 1;
                        if !run.is_empty() {
                            out.push(string(std::mem::take(&mut run)));
                        }
                        // A TJ number moves by -n/1000 × size (× Th): the removed advance.
                        if size != 0.0 {
                            push_num(&mut out, -g.advance * 1000.0 / size);
                        }
                    } else {
                        run.extend_from_slice(&bytes[g.bytes.clone()]);
                    }
                }
                if !run.is_empty() {
                    out.push(string(run));
                }
            }
            other => {
                if let Some(v) = other.as_f64() {
                    *tm = Matrix::translate(-v / 1000.0 * size * gs.scale, 0.0).then(tm);
                    push_num(&mut out, v);
                }
            }
        }
    }
    (out, removed)
}

/// `Do`: `None` = leave the operator alone; `Some(None)` = drop it; `Some(Some(op))` = replace it.
/// `patterns` is this scope's working `/Pattern` map; `fill_caller_patterns` /
/// `stroke_caller_patterns` are the per-channel ISO-inherited maps for colour still marked
/// `*_from_caller` (must not be shadowed by a form-local same name).
#[allow(clippy::too_many_arguments)]
fn xobject(
    doc: &mut Document,
    scope: &mut Scope<'_>,
    op: &Op,
    gs: &Gs,
    resources: &Dict,
    xobjects: &mut Dict,
    patterns: &Dict,
    fill_caller_patterns: &Dict,
    stroke_caller_patterns: &Dict,
    out: &mut Output,
) -> Option<Option<Op>> {
    let name = op.name(0)?.to_vec();
    let r = xobjects.get(&name)?.as_ref()?;
    let obj = doc.get(r);
    let Object::Stream(s) = &*obj else { return None };
    match s.dict.name(b"Subtype") {
        _ if s.dict.get(b"OC").is_some_and(|oc| scope.layer_hidden(doc, oc)) => {
            if scope.mode == Mode::Verify {
                return None;
            }
            scope.layer_blocks += 1;
            out.replaced.push(name);
            out.doomed.push(r);
            Some(None)
        }
        Some(b"Image") => {
            let b = gs.ctm.bbox([0.0, 0.0, 1.0, 1.0]);
            if !scope.hits(b) {
                return None;
            }
            // Tiling-pattern rewrite sets `cover_all`: every sample in the cell is under a mark
            // even when the cell's CTM does not overlap `scope.rects`. Pass a covering rect so
            // verify/clear see the same fail-closed geometry as `hits` / `covered`.
            let cover = [[-1.0e6, -1.0e6, 1.0e6, 1.0e6]];
            let clear_rects: &[[f64; 4]] = if scope.cover_all { &cover } else { scope.rects };
            if scope.mode == Mode::Verify {
                // Cleared copies still paint under the mark with blank pixels — those are fine.
                // Residue is only uncleared samples (or an undecodable image that should have been
                // removed): the same clear path apply uses.
                match image::clear(doc, s, &gs.ctm, clear_rects) {
                    Ok(None) => return None,
                    Ok(Some(_)) | Err(()) => {
                        out.residue += 1;
                        return None;
                    }
                }
            }
            if scope.covered(b) {
                scope.report.images_removed += 1;
                out.replaced.push(name);
                out.doomed.push(r);
                return Some(None);
            }
            match image::clear(doc, s, &gs.ctm, clear_rects) {
                Ok(None) => None,
                Ok(Some(new)) => {
                    let nr = doc.add(Object::Stream(new));
                    let n = fresh_name(scope, xobjects);
                    xobjects.set(n.clone(), Object::Ref(nr));
                    out.xobjects.push((n.clone(), nr));
                    out.replaced.push(name);
                    out.doomed.push(r);
                    scope.report.images_cleared += 1;
                    Some(Some(Op::new("Do", vec![Object::Name(n)])))
                }
                Err(()) => {
                    scope.report.images_removed += 1;
                    out.replaced.push(name);
                    out.doomed.push(r);
                    Some(None)
                }
            }
        }
        Some(b"Form") => {
            let m = s.dict.get(b"Matrix").and_then(|m| Matrix::from_operands(doc.resolve(m).as_array()?)).unwrap_or_default();
            let fctm = m.then(&gs.ctm);
            let bbox = s.dict.get(b"BBox").and_then(|b| {
                let v: Vec<f64> = doc.resolve(b).as_array()?.iter().filter_map(Object::as_f64).collect();
                (v.len() == 4).then(|| [v[0].min(v[2]), v[1].min(v[3]), v[0].max(v[2]), v[1].max(v[3])])
            });
            if let Some(bb) = bbox
                && !scope.everywhere()
                && !scope.hits(fctm.bbox(bb))
            {
                return None;
            }
            if scope.depth >= MAX_DEPTH {
                if scope.mode == Mode::Verify {
                    return None;
                }
                scope.report.forms_removed += 1;
                out.replaced.push(name);
                out.doomed.push(r);
                return Some(None);
            }
            let data = match s.decoded() {
                Ok(d) => d,
                Err(_) if scope.mode == Mode::Apply => {
                    scope.report.forms_removed += 1;
                    out.replaced.push(name);
                    out.doomed.push(r);
                    return Some(None);
                }
                Err(_) => return None,
            };
            let own = s.dict.get(b"Resources").and_then(|r| doc.resolve(r).as_dict().cloned());
            let form_has_own_resources = own.is_some();
            let res = own.clone().unwrap_or_else(|| resources.clone());
            let saved_fonts = std::mem::take(&mut scope.fonts);
            scope.depth += 1;
            // Forms inherit the caller's Pattern colour (ISO 32000 §8.10); tiling patterns do not.
            // Per-channel maps: fill may still resolve against the grandparent while stroke uses
            // this form's local `/Pattern` (or the reverse).
            //
            // Bubble/install ownership uses `*_from_caller` only — never "any Pattern colour
            // selected". Page `scn` clears the bit; `InheritedPaint::from_gs` still marks the
            // child as inheriting, resolving against this scope's local map, so page→form install
            // lands on the page via Local (not Inherited*) bubbling below.
            let fill_targets_our_caller = gs.fill_from_caller;
            let stroke_targets_our_caller = gs.stroke_from_caller;
            let inner = process_with_paint(
                doc,
                scope,
                std::slice::from_ref(&data),
                &res,
                fctm,
                InheritedPaint::from_gs(gs, patterns, fill_caller_patterns, stroke_caller_patterns),
            );
            scope.depth -= 1;
            scope.fonts = saved_fonts;
            out.residue += inner.residue;
            out.vertical |= inner.vertical;
            out.doomed.extend_from_slice(&inner.doomed);
            out.replaced_shadings.extend(inner.replaced_shadings.iter().cloned());

            // Soft candidates that target this form's local map — commit after form install.
            // Mirror pattern-rewrite bubbling: only `Local` ownership installs on the form;
            // `Inherited*` that resolved against our local map bubble as `Local` on `out` so the
            // parent form's Do handler (not this nested dict) commits them.
            let mut form_candidate_dooms: Vec<CandidatePatternDoom> = Vec::new();
            let push_candidate = |into: &mut Vec<CandidatePatternDoom>, c: CandidatePatternDoom| {
                let c_ref = c.entry.as_ref();
                if !into.iter().any(|e| e.name == c.name && e.ownership == c.ownership && e.entry.as_ref() == c_ref) {
                    into.push(c);
                }
            };
            for c in inner.candidate_pattern_dooms {
                match c.ownership {
                    PatternOwnership::Local => {
                        if form_has_own_resources {
                            push_candidate(&mut form_candidate_dooms, c);
                        } else {
                            push_candidate(&mut out.candidate_pattern_dooms, c);
                        }
                    }
                    PatternOwnership::InheritedFill | PatternOwnership::InheritedStroke => {
                        let to_our_caller = match c.ownership {
                            PatternOwnership::InheritedFill => fill_targets_our_caller,
                            PatternOwnership::InheritedStroke => stroke_targets_our_caller,
                            PatternOwnership::Local => false,
                        };
                        if to_our_caller {
                            push_candidate(&mut out.candidate_pattern_dooms, c);
                        } else {
                            push_candidate(
                                &mut out.candidate_pattern_dooms,
                                CandidatePatternDoom { name: c.name, entry: c.entry, ownership: PatternOwnership::Local },
                            );
                        }
                    }
                }
            }

            // Classify child pattern rewrites onto our local map vs our caller maps.
            let mut form_pattern_replacements: Vec<(Vec<u8>, ObjRef)> = Vec::new();
            let mut form_replaced_patterns: Vec<Vec<u8>> = Vec::new();
            let push_form_replaced = |replaced: &mut Vec<Vec<u8>>, name: &[u8]| {
                if !replaced.iter().any(|n| n == name) {
                    replaced.push(name.to_vec());
                }
            };
            let push_form_replacement = |pats: &mut Vec<(Vec<u8>, ObjRef)>, name: &[u8], obj: ObjRef| {
                if let Some((_, existing)) = pats.iter_mut().find(|(n, _)| n == name) {
                    *existing = obj;
                } else {
                    pats.push((name.to_vec(), obj));
                }
            };

            let bubble_as_our_local = |out: &mut Output, name: &[u8], obj: Option<ObjRef>| {
                if let Some(obj) = obj {
                    out.patterns.push(PatternRewrite { name: name.to_vec(), obj, ownership: PatternOwnership::Local });
                }
                if !out.replaced_patterns.iter().any(|n| n == name) {
                    out.replaced_patterns.push(name.to_vec());
                }
                if !out.local_replaced_patterns.iter().any(|n| n == name) {
                    out.local_replaced_patterns.push(name.to_vec());
                }
            };
            let bubble_as_inherited = |out: &mut Output, name: &[u8], obj: Option<ObjRef>, ownership: PatternOwnership| {
                if let Some(obj) = obj {
                    out.patterns.push(PatternRewrite { name: name.to_vec(), obj, ownership });
                }
                if !out.replaced_patterns.iter().any(|n| n == name) {
                    out.replaced_patterns.push(name.to_vec());
                }
                match ownership {
                    PatternOwnership::InheritedFill => {
                        if !out.inherited_fill_rewrites.iter().any(|n| n == name) {
                            out.inherited_fill_rewrites.push(name.to_vec());
                        }
                    }
                    PatternOwnership::InheritedStroke => {
                        if !out.inherited_stroke_rewrites.iter().any(|n| n == name) {
                            out.inherited_stroke_rewrites.push(name.to_vec());
                        }
                    }
                    PatternOwnership::Local => {}
                }
            };

            for pr in &inner.patterns {
                match pr.ownership {
                    PatternOwnership::Local => {
                        if form_has_own_resources {
                            // Form selected its own pattern — install on cleaned_res only.
                            push_form_replacement(&mut form_pattern_replacements, &pr.name, pr.obj);
                            push_form_replaced(&mut form_replaced_patterns, &pr.name);
                        } else {
                            bubble_as_our_local(out, &pr.name, Some(pr.obj));
                        }
                    }
                    PatternOwnership::InheritedFill | PatternOwnership::InheritedStroke => {
                        let to_our_caller = match pr.ownership {
                            PatternOwnership::InheritedFill => fill_targets_our_caller,
                            PatternOwnership::InheritedStroke => stroke_targets_our_caller,
                            PatternOwnership::Local => false,
                        };
                        if to_our_caller {
                            // Child inherited against our caller map.
                            bubble_as_inherited(out, &pr.name, Some(pr.obj), pr.ownership);
                        } else {
                            // Child inherited against our local map (e.g. page→form after scn).
                            // Never install that onto the nested form's Resources.
                            bubble_as_our_local(out, &pr.name, Some(pr.obj));
                        }
                    }
                }
            }
            // Doomed-only names (no cleaned replacement object).
            for name in &inner.local_replaced_patterns {
                if inner.patterns.iter().any(|p| p.name == *name && p.ownership == PatternOwnership::Local) {
                    continue;
                }
                if form_has_own_resources {
                    push_form_replaced(&mut form_replaced_patterns, name);
                } else {
                    bubble_as_our_local(out, name, None);
                }
            }
            for name in &inner.inherited_fill_rewrites {
                if inner.patterns.iter().any(|p| p.name == *name && p.ownership == PatternOwnership::InheritedFill) {
                    continue;
                }
                if fill_targets_our_caller {
                    bubble_as_inherited(out, name, None, PatternOwnership::InheritedFill);
                } else {
                    bubble_as_our_local(out, name, None);
                }
            }
            for name in &inner.inherited_stroke_rewrites {
                if inner.patterns.iter().any(|p| p.name == *name && p.ownership == PatternOwnership::InheritedStroke) {
                    continue;
                }
                if stroke_targets_our_caller {
                    bubble_as_inherited(out, name, None, PatternOwnership::InheritedStroke);
                } else {
                    bubble_as_our_local(out, name, None);
                }
            }

            out.retired_properties.extend(inner.retired_properties);
            out.tag_changes.extend(inner.tag_changes);
            out.error = inner.error.or(out.error.take());
            // Force-strip private extras only under a redaction mark (non-empty rects) or tiling
            // `cover_all` — not sanitize HiddenText/HiddenLayers content passes (`everywhere()`
            // via hidden_* with empty rects), which must not false-report or strip PieceInfo/AF.
            let under_mark = scope.cover_all || !scope.rects.is_empty();
            let strip_private = under_mark && xobject_has_private_extras(&s.dict);
            if scope.mode == Mode::Verify {
                if strip_private {
                    out.residue = out.residue.saturating_add(1);
                }
                return None;
            }
            let new_data = inner.streams.into_iter().next().flatten();
            if new_data.is_none()
                && inner.xobjects.is_empty()
                && inner.replaced.is_empty()
                && form_pattern_replacements.is_empty()
                && form_replaced_patterns.is_empty()
                && form_candidate_dooms.is_empty()
                && inner.replaced_shadings.is_empty()
                && !strip_private
            {
                return None;
            }
            let mut dict = s.dict.clone();
            strip_xobject_private_keys(&mut dict);
            let mut cleaned_res = res.clone();
            // Install rewritten nested forms before finding live property names: a new form may
            // still inherit its caller's resources, and its new Do name must resolve here.
            if !inner.xobjects.is_empty() || !inner.replaced.is_empty() {
                let mut xo = res_dict(doc, &cleaned_res, b"XObject");
                if let Some(data) = &new_data {
                    prune(&mut xo, &inner.replaced, std::slice::from_ref(data));
                }
                for (name, reference) in &inner.xobjects {
                    xo.set(name.clone(), Object::Ref(*reference));
                }
                cleaned_res.set(b"XObject".to_vec(), Object::Dict(xo));
            }
            for c in &form_candidate_dooms {
                push_form_replaced(&mut form_replaced_patterns, &c.name);
            }
            if !form_pattern_replacements.is_empty() || !form_replaced_patterns.is_empty() {
                let mut pat = res_dict(doc, &cleaned_res, b"Pattern");
                // Doomed patterns (no cleaned replacement) must drop even when scn/SCN remains.
                // Never install inherited (caller-map) rewrites onto the form-local Pattern dict.
                let pattern_content: &[Vec<u8>] = new_data.as_slice();
                let soft: Vec<Vec<u8>> = form_candidate_dooms.iter().map(|c| c.name.clone()).collect();
                match install_patterns(doc, &mut pat, &form_pattern_replacements, &form_replaced_patterns, &cleaned_res, pattern_content, &soft) {
                    Ok(removed) => commit_candidate_pattern_dooms(doc, &form_candidate_dooms, &removed, &mut out.doomed),
                    Err(error) => {
                        out.error = Some(error);
                        return None;
                    }
                }
                if pat.is_empty() {
                    cleaned_res.remove(b"Pattern");
                } else {
                    cleaned_res.set(b"Pattern".to_vec(), Object::Dict(pat));
                }
            }
            if !inner.replaced_shadings.is_empty() {
                let mut sh = res_dict(doc, &cleaned_res, b"Shading");
                install_shadings(&mut sh, &inner.replaced_shadings);
                if sh.is_empty() {
                    cleaned_res.remove(b"Shading");
                } else {
                    cleaned_res.set(b"Shading".to_vec(), Object::Dict(sh));
                }
            }
            if let Some(data) = &new_data {
                let content = std::slice::from_ref(data);
                match prune_properties(doc, &mut cleaned_res, content) {
                    Ok(retired) => out.retired_properties.extend(retired),
                    Err(error) => {
                        out.error = Some(error);
                        return None;
                    }
                }
                if let Err(error) = prune_form_resources(doc, &mut cleaned_res, content) {
                    out.error = Some(error);
                    return None;
                }
            }
            if cleaned_res != res {
                dict.set(b"Resources".to_vec(), Object::Dict(cleaned_res));
            }
            let (changed, empty) = tags::touched(doc, &res, &data, new_data.as_deref().unwrap_or(&data));
            let stream = match new_data {
                Some(d) => Stream::flate(dict, &d),
                None => Stream { dict, raw: s.raw.clone() },
            };
            let nr = doc.add(Object::Stream(stream));
            out.tag_changes.push((r, nr, changed, empty));
            let n = fresh_name(scope, xobjects);
            xobjects.set(n.clone(), Object::Ref(nr));
            out.xobjects.push((n.clone(), nr));
            out.replaced.push(name);
            out.doomed.push(r);
            scope.report.forms_rewritten += 1;
            Some(Some(Op::new("Do", vec![Object::Name(n)])))
        }
        _ => None,
    }
}

/// Install cleaned pattern replacements that surviving content still paints with, and drop
/// doomed names even if `scn`/`SCN` still lingers in content that no longer paints anything.
///
/// `soft_unreplaced` names are soft candidate dooms: kept while still painted. Other
/// replacement-less names are hard dooms (`doom_pattern_entry`) and are always removed.
/// Returns soft names that were removed (for [`commit_candidate_pattern_dooms`]).
pub(crate) fn install_patterns(
    doc: &Document,
    pat: &mut Dict,
    patterns: &[(Vec<u8>, ObjRef)],
    replaced: &[Vec<u8>],
    resources: &Dict,
    content: &[Vec<u8>],
    soft_unreplaced: &[Vec<u8>],
) -> Result<Vec<Vec<u8>>, CosError> {
    let mut removed_soft = Vec::new();
    for n in replaced {
        let replacement = patterns.iter().find(|(name, _)| name == n).map(|(_, r)| *r);
        let soft = soft_unreplaced.iter().any(|s| s == n);
        // Full `/Resources` (not only `/XObject`): named ColorSpace and Form lookups need it.
        let used = content_uses_pattern(doc, content, resources, n, 0);
        match (replacement, used, soft) {
            // Soft candidate: keep while surviving content still paints the name.
            (None, Some(true), true) => {}
            (None, Some(false), true) => {
                pat.remove(n);
                if !removed_soft.iter().any(|r| r == n) {
                    removed_soft.push(n.clone());
                }
            }
            // Hard doom (Type 2 / undecodable / depth-capped / local strip): always unlink.
            (None, Some(_), false) => {
                pat.remove(n);
            }
            (Some(replacement), Some(true), _) => {
                pat.set(n.clone(), Object::Ref(replacement));
            }
            (Some(_), Some(false), _) => {
                pat.remove(n);
            }
            (_, None, _) => {
                return Err(CosError::Syntax { offset: 0, detail: "redaction could not fully inspect shared pattern resources".into() });
            }
        }
    }
    Ok(removed_soft)
}

/// Commit soft [`CandidatePatternDoom`] entries whose names were removed by [`install_patterns`].
pub(crate) fn commit_candidate_pattern_dooms(
    doc: &Document,
    candidates: &[CandidatePatternDoom],
    removed_soft: &[Vec<u8>],
    doomed: &mut Vec<ObjRef>,
) {
    for c in candidates {
        if removed_soft.iter().any(|n| n == &c.name) {
            doom_paint_value(doc, &c.entry, doomed);
        }
    }
}

/// Drop shading names removed under a mark.
pub(crate) fn install_shadings(sh: &mut Dict, replaced: &[Vec<u8>]) {
    for n in replaced {
        sh.remove(n);
    }
}

/// Doom an indirect paint resource and any nested `/Function` refs (sampled Type 0 data).
fn doom_paint_value(doc: &Document, value: &Object, doomed: &mut Vec<ObjRef>) {
    match value {
        Object::Ref(r) => {
            doomed.push(*r);
            match &*doc.get(*r) {
                Object::Dict(d) => doom_functions_in(doc, d, doomed),
                Object::Stream(s) => doom_functions_in(doc, &s.dict, doomed),
                _ => {}
            }
        }
        Object::Dict(d) => doom_functions_in(doc, d, doomed),
        Object::Stream(s) => doom_functions_in(doc, &s.dict, doomed),
        _ => {}
    }
}

/// Nested `/Shading` on a PatternType 2 may be an indirect dict; doom it and its Function too.
fn doom_functions_in(doc: &Document, dict: &Dict, doomed: &mut Vec<ObjRef>) {
    if let Some(shading) = dict.get(b"Shading") {
        match shading {
            Object::Ref(r) => {
                doomed.push(*r);
                match &*doc.get(*r) {
                    Object::Dict(d) => push_function_refs(d.get(b"Function"), doomed),
                    Object::Stream(s) => push_function_refs(s.dict.get(b"Function"), doomed),
                    _ => {}
                }
            }
            Object::Dict(d) => push_function_refs(d.get(b"Function"), doomed),
            Object::Stream(s) => push_function_refs(s.dict.get(b"Function"), doomed),
            _ => {}
        }
    }
    push_function_refs(dict.get(b"Function"), doomed);
}

fn push_function_refs(function: Option<&Object>, doomed: &mut Vec<ObjRef>) {
    match function {
        Some(Object::Ref(r)) => doomed.push(*r),
        Some(Object::Array(a)) => {
            for item in a {
                if let Some(r) = item.as_ref() {
                    doomed.push(r);
                }
            }
        }
        _ => {}
    }
}

/// Is this colour-space operator selecting `/Pattern` (directly or through a ColorSpace resource)?
fn is_pattern_color_space(doc: &Document, op: &Op, color_spaces: &Dict) -> bool {
    let Some(name) = op.name(0) else { return false };
    if name == b"Pattern" {
        return true;
    }
    match color_spaces.get(name).map(|o| doc.resolve(o)).as_deref() {
        Some(Object::Name(n)) => n.as_slice() == b"Pattern",
        Some(Object::Array(a)) => a.first().and_then(Object::as_name) == Some(b"Pattern".as_slice()),
        _ => false,
    }
}

/// Rewrite (or verify) a tiling pattern painted under a mark. Fail-closed: the whole pattern
/// cell is treated as under the mark so tiled secrets cannot survive in any cell that paints
/// into a redaction region. PatternType 2 (shading patterns), direct dictionaries, and
/// unreadable streams are doomed (or counted in verify).
///
/// `entry` is the Pattern resource already resolved against the correct local or per-channel
/// inherited map; `ownership` records which map the cleaned copy must install onto.
#[allow(clippy::too_many_arguments)]
fn rewrite_pattern(
    doc: &mut Document,
    scope: &mut Scope<'_>,
    name: &[u8],
    gs: &Gs,
    resources: &Dict,
    patterns: &mut Dict,
    entry: Object,
    ownership: PatternOwnership,
    out: &mut Output,
) {
    // Local and inherited paint of the same name are distinct resources — dedupe per ownership.
    if already_rewrote_pattern(out, name, ownership) {
        return;
    }

    // Direct PatternType 2 dict / non-stream: doom nested functions and drop the entry.
    let (original_ref, stream_dict, data) = match &entry {
        Object::Ref(r) => {
            let obj = doc.get(*r);
            match &*obj {
                Object::Stream(s) => {
                    let pattern_type = s.dict.int(b"PatternType").unwrap_or(0);
                    if pattern_type != 1 {
                        doom_pattern_entry(doc, scope, name, patterns, out, Some(*r), &entry, ownership);
                        return;
                    }
                    if scope.depth >= MAX_DEPTH {
                        doom_pattern_entry(doc, scope, name, patterns, out, Some(*r), &entry, ownership);
                        return;
                    }
                    match s.decoded() {
                        Ok(d) => (Some(*r), s.dict.clone(), d),
                        Err(_) => {
                            doom_pattern_entry(doc, scope, name, patterns, out, Some(*r), &entry, ownership);
                            return;
                        }
                    }
                }
                Object::Dict(_) => {
                    doom_pattern_entry(doc, scope, name, patterns, out, Some(*r), &entry, ownership);
                    return;
                }
                _ => return,
            }
        }
        Object::Stream(s) => {
            let pattern_type = s.dict.int(b"PatternType").unwrap_or(0);
            if pattern_type != 1 || scope.depth >= MAX_DEPTH {
                doom_pattern_entry(doc, scope, name, patterns, out, None, &entry, ownership);
                return;
            }
            match s.decoded() {
                Ok(d) => (None, s.dict.clone(), d),
                Err(_) => {
                    doom_pattern_entry(doc, scope, name, patterns, out, None, &entry, ownership);
                    return;
                }
            }
        }
        Object::Dict(_) => {
            doom_pattern_entry(doc, scope, name, patterns, out, None, &entry, ownership);
            return;
        }
        _ => return,
    };

    let m = stream_dict.get(b"Matrix").and_then(|m| Matrix::from_operands(doc.resolve(m).as_array()?)).unwrap_or_default();
    let pctm = m.then(&gs.ctm);
    let own = stream_dict.get(b"Resources").and_then(|r| doc.resolve(r).as_dict().cloned());
    let res = own.clone().unwrap_or_else(|| resources.clone());
    let saved_fonts = std::mem::take(&mut scope.fonts);
    let was_cover = scope.cover_all;
    // Fail-closed: every operator in the pattern cell is under a mark when any tile paints into one.
    scope.cover_all = true;
    scope.depth += 1;
    let inner = process(doc, scope, std::slice::from_ref(&data), &res, pctm);
    scope.depth -= 1;
    scope.cover_all = was_cover;
    scope.fonts = saved_fonts;
    out.residue += inner.residue;
    out.vertical |= inner.vertical;
    out.doomed.extend_from_slice(&inner.doomed);
    out.retired_properties.extend(inner.retired_properties);
    out.tag_changes.extend(inner.tag_changes);
    out.error = inner.error.or(out.error.take());
    if scope.mode == Mode::Verify {
        // Mirror image/form: private extras on a tiling cell under a mark are residue even when
        // the cell stream has no operator residue (Apply always rewrites through the strip helper).
        if xobject_has_private_extras(&stream_dict) {
            out.residue = out.residue.saturating_add(1);
        }
        return;
    }
    let new_data = inner.streams.into_iter().next().flatten().unwrap_or_default();
    let mut dict = stream_dict;
    strip_xobject_private_keys(&mut dict);
    let mut cleaned_res = res.clone();
    if !inner.xobjects.is_empty() || !inner.replaced.is_empty() {
        let mut xo = res_dict(doc, &cleaned_res, b"XObject");
        prune(&mut xo, &inner.replaced, std::slice::from_ref(&new_data));
        for (n, reference) in &inner.xobjects {
            xo.set(n.clone(), Object::Ref(*reference));
        }
        cleaned_res.set(b"XObject".to_vec(), Object::Dict(xo));
    }
    if !inner.patterns.is_empty() || !inner.replaced_patterns.is_empty() {
        let mut pat = res_dict(doc, &cleaned_res, b"Pattern");
        // Tiling patterns do not inherit colour; all nested rewrites are local to the cell.
        let nested: Vec<(Vec<u8>, ObjRef)> = inner.patterns.iter().map(|p| (p.name.clone(), p.obj)).collect();
        if let Err(error) =
            install_patterns(doc, &mut pat, &nested, &inner.replaced_patterns, &cleaned_res, std::slice::from_ref(&new_data), &[]).map(|_| ())
        {
            out.error = Some(error);
            return;
        }
        if pat.is_empty() {
            cleaned_res.remove(b"Pattern");
        } else {
            cleaned_res.set(b"Pattern".to_vec(), Object::Dict(pat));
        }
    }
    if !inner.replaced_shadings.is_empty() {
        let mut sh = res_dict(doc, &cleaned_res, b"Shading");
        install_shadings(&mut sh, &inner.replaced_shadings);
        if sh.is_empty() {
            cleaned_res.remove(b"Shading");
        } else {
            cleaned_res.set(b"Shading".to_vec(), Object::Dict(sh));
        }
    }
    // Same as form rewrite: drop unused /Properties (ActualText/Alt/E/T) after content cleanup.
    match prune_properties(doc, &mut cleaned_res, std::slice::from_ref(&new_data)) {
        Ok(retired) => out.retired_properties.extend(retired),
        Err(error) => {
            out.error = Some(error);
            return;
        }
    }
    if cleaned_res != res {
        dict.set(b"Resources".to_vec(), Object::Dict(cleaned_res));
    }
    let nr = doc.add(Object::Stream(Stream::flate(dict, &new_data)));
    if let Some(r) = original_ref {
        let (changed, empty) = tags::touched(doc, &res, &data, &new_data);
        out.tag_changes.push((r, nr, changed, empty));
        out.doomed.push(r);
    }
    out.patterns.push(PatternRewrite { name: name.to_vec(), obj: nr, ownership });
    out.replaced_patterns.push(name.to_vec());
    match ownership {
        PatternOwnership::Local => {
            patterns.set(name.to_vec(), Object::Ref(nr));
            out.local_replaced_patterns.push(name.to_vec());
        }
        PatternOwnership::InheritedFill => out.inherited_fill_rewrites.push(name.to_vec()),
        PatternOwnership::InheritedStroke => out.inherited_stroke_rewrites.push(name.to_vec()),
    }
    scope.report.forms_rewritten = scope.report.forms_rewritten.saturating_add(1);
}

#[allow(clippy::too_many_arguments)]
fn doom_pattern_entry(
    doc: &Document,
    scope: &mut Scope<'_>,
    name: &[u8],
    patterns: &mut Dict,
    out: &mut Output,
    original_ref: Option<ObjRef>,
    entry: &Object,
    ownership: PatternOwnership,
) {
    if scope.mode == Mode::Verify {
        out.residue += 1;
        return;
    }
    doom_paint_value(doc, entry, &mut out.doomed);
    if let Some(r) = original_ref
        && !out.doomed.contains(&r)
    {
        out.doomed.push(r);
    }
    record_pattern_doom(out, patterns, name, ownership);
}

/// Pattern colour snapshot for `q`/`Q` while stripping hidden layers.
#[derive(Clone, Default)]
struct HiddenLayerPatternGs {
    fill_pattern: bool,
    stroke_pattern: bool,
    fill_name: Option<Vec<u8>>,
    stroke_name: Option<Vec<u8>>,
    fill_from_caller: bool,
    stroke_from_caller: bool,
    render_mode: i64,
}

/// Result of [`strip_hidden_layers`]: kept ops, blocks removed, stripped shading names, Pattern
/// paints under hidden blocks (with ownership), and Pattern paints that survive in kept ops.
struct StrippedHidden {
    ops: Vec<Op>,
    blocks: usize,
    shadings: Vec<Vec<u8>>,
    patterns: Vec<(Vec<u8>, PatternOwnership)>,
    visible_patterns: Vec<(Vec<u8>, PatternOwnership)>,
}

/// Remove marked-content blocks of hidden layers (`/OC /name BDC … EMC`, nested blocks
/// included). Returns remaining operators, how many blocks went, shading names painted only
/// inside removed blocks, and Pattern resource names painted (path/text) only inside them —
/// seeded from inherited paint so a form with no local `scn` still attributes the caller colour.
fn strip_hidden_layers(
    doc: &Document,
    scope: &Scope<'_>,
    ops: Vec<Op>,
    props: &Dict,
    color_spaces: &Dict,
    seed: HiddenLayerPatternGs,
) -> StrippedHidden {
    let mut out = Vec::with_capacity(ops.len());
    // For each open marked-content block: does it hide its contents?
    let mut stack: Vec<bool> = Vec::new();
    let mut removed = 0;
    let mut stripped_shadings = Vec::new();
    let mut stripped_patterns: Vec<(Vec<u8>, PatternOwnership)> = Vec::new();
    let mut visible_patterns: Vec<(Vec<u8>, PatternOwnership)> = Vec::new();
    // Pattern colour state — seeded from ISO-inherited paint, then tracked through the stream.
    let mut gs = seed;
    let mut gs_stack: Vec<HiddenLayerPatternGs> = Vec::new();
    let push_pattern = |list: &mut Vec<(Vec<u8>, PatternOwnership)>, name: &[u8], ownership: PatternOwnership| {
        if !list.iter().any(|(n, o)| n == name && *o == ownership) {
            list.push((name.to_vec(), ownership));
        }
    };
    for op in ops {
        let hidden_now = stack.last().copied().unwrap_or(false);
        match op.op.as_slice() {
            b"BDC" | b"BMC" => {
                let this = op.is("BDC")
                    && op.name(0) == Some(b"OC")
                    && match op.operands.get(1) {
                        Some(Object::Name(n)) => props.get(n).is_some_and(|o| scope.layer_hidden(doc, o)),
                        Some(o) => scope.layer_hidden(doc, o),
                        None => false,
                    };
                if this && !hidden_now {
                    removed += 1;
                }
                stack.push(hidden_now || this);
                if !(hidden_now || this) {
                    out.push(op);
                }
            }
            b"EMC" => {
                let was = stack.pop().unwrap_or(false);
                if !was {
                    out.push(op);
                }
            }
            _ => {
                // Track Pattern colour even inside hidden blocks so stripped paints are attributed.
                match op.op.as_slice() {
                    b"q" => gs_stack.push(gs.clone()),
                    b"Q" => {
                        if let Some(prev) = gs_stack.pop() {
                            gs = prev;
                        }
                    }
                    b"CS" | b"cs" => {
                        let pattern = is_pattern_color_space(doc, &op, color_spaces);
                        if op.is("CS") {
                            gs.stroke_pattern = pattern;
                            if !pattern {
                                gs.stroke_name = None;
                                gs.stroke_from_caller = false;
                            }
                        } else {
                            gs.fill_pattern = pattern;
                            if !pattern {
                                gs.fill_name = None;
                                gs.fill_from_caller = false;
                            }
                        }
                    }
                    b"SCN" | b"scn" => {
                        let selected = op.operands.iter().rev().find_map(Object::as_name).map(|n| n.to_vec());
                        if op.is("SCN") {
                            gs.stroke_name = selected;
                            gs.stroke_from_caller = false;
                        } else {
                            gs.fill_name = selected;
                            gs.fill_from_caller = false;
                        }
                    }
                    b"G" | b"RG" | b"K" => {
                        gs.stroke_pattern = false;
                        gs.stroke_name = None;
                        gs.stroke_from_caller = false;
                    }
                    b"g" | b"rg" | b"k" => {
                        gs.fill_pattern = false;
                        gs.fill_name = None;
                        gs.fill_from_caller = false;
                    }
                    b"Tr" => {
                        gs.render_mode = op.num(0).unwrap_or(0.0) as i64;
                    }
                    _ => {}
                }
                let o = op.op.as_slice();
                let path_fill = matches!(o, b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*");
                let path_stroke = matches!(o, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*");
                let text = matches!(o, b"Tj" | b"TJ" | b"'" | b"\"");
                let text_fill = text && matches!(gs.render_mode, 0 | 2 | 4 | 6);
                let text_stroke = text && matches!(gs.render_mode, 1 | 2 | 5 | 6);
                let fill_own = PatternOwnership::fill(gs.fill_from_caller);
                let stroke_own = PatternOwnership::stroke(gs.stroke_from_caller);
                let fill_name = gs.fill_pattern.then_some(gs.fill_name.as_deref()).flatten();
                let stroke_name = gs.stroke_pattern.then_some(gs.stroke_name.as_deref()).flatten();
                if hidden_now {
                    if op.is("sh")
                        && let Some(name) = op.name(0)
                        && !stripped_shadings.iter().any(|n| n == name)
                    {
                        stripped_shadings.push(name.to_vec());
                    }
                    if (path_fill || text_fill)
                        && let Some(n) = fill_name
                    {
                        push_pattern(&mut stripped_patterns, n, fill_own);
                    }
                    if (path_stroke || text_stroke)
                        && let Some(n) = stroke_name
                    {
                        push_pattern(&mut stripped_patterns, n, stroke_own);
                    }
                } else {
                    if (path_fill || text_fill)
                        && let Some(n) = fill_name
                    {
                        push_pattern(&mut visible_patterns, n, fill_own);
                    }
                    if (path_stroke || text_stroke)
                        && let Some(n) = stroke_name
                    {
                        push_pattern(&mut visible_patterns, n, stroke_own);
                    }
                    out.push(op);
                }
            }
        }
    }
    StrippedHidden { ops: out, blocks: removed, shadings: stripped_shadings, patterns: stripped_patterns, visible_patterns }
}
