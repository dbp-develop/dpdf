use std::sync::Arc;

use pdfcraft_annot::{Meta, NewAnnotation, Shape, Style, add_annotation, rect_quad};
use pdfcraft_cos::{Document, SaveOptions, write_full, write_incremental};
use pdfcraft_testkit::{Pdf, stream_obj as stream};

use super::*;

fn pdf(objs: Vec<Vec<u8>>) -> Document {
    Document::open(Arc::new(Pdf::new().objs(objs).build())).unwrap()
}

/// A font where every glyph is 500 units wide (so a 10 pt glyph advances 5 pt).
const FONT: &str = "<< /Type /Font /Subtype /TrueType /BaseFont /Arial /FirstChar 32 /LastChar 126 /Widths 95 0 R /FontDescriptor << /Ascent 800 /Descent -200 >> >>";

fn widths() -> Vec<u8> {
    format!("[{}]", vec!["500"; 95].join(" ")).into_bytes()
}

/// One 300×300 page with `content`, font /F1, and extra resources/objects.
fn one_page(content: &[u8], extra_res: &str, extra: Vec<Vec<u8>>) -> Document {
    let mut objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> {extra_res} >> >>")
            .into_bytes(),
        stream("", content),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
    ];
    objs.extend(extra);
    pdf(objs)
}

fn mark(doc: &mut Document, page: usize, rects: &[[f64; 4]], overlay: &str) {
    let shape = Shape::Redact { quads: rects.iter().map(|r| rect_quad(*r)).collect(), overlay: overlay.into(), look: Default::default() };
    let style = Style::default_for(&shape);
    add_annotation(doc, &NewAnnotation { page, shape, style, contents: String::new(), author: "Tester".into() }, &Meta::default()).unwrap();
}

/// The decoded content streams of a page, joined.
fn content(doc: &Document, page: usize) -> String {
    let p = &pdfcraft_model::pages(doc)[page];
    let (_, data) = page_streams(doc, &p.dict, page).unwrap();
    data.iter().map(|d| String::from_utf8_lossy(d).into_owned()).collect::<Vec<_>>().join("\n")
}

/// Glyphs (and inline images) of page `page` under `rects` (the verifier's count).
fn under(doc: &mut Document, page: usize, rects: &[[f64; 4]]) -> usize {
    let p = pdfcraft_model::pages(doc).swap_remove(page);
    let (_, data) = page_streams(doc, &p.dict, page).unwrap();
    let res = p.dict.get(b"Resources").and_then(|r| doc.resolve(r).as_dict().cloned()).unwrap_or_default();
    let mut rep = Report::default();
    let mut scope = Scope::new(rects, Mode::Verify, &mut rep);
    process(doc, &mut scope, &data, &res, pdfcraft_content::Matrix::IDENTITY).residue
}

fn reopen(doc: &Document) -> Document {
    Document::open(Arc::new(write_incremental(doc, &SaveOptions::default()).unwrap())).unwrap()
}

#[test]
fn glyphs_under_a_mark_go_and_the_rest_stays_put() {
    // "AB1234CD" from x = 10 at 10 pt: each glyph 5 pt wide; 1234 spans x 20–40.
    let mut doc = one_page(b"BT /F1 10 Tf 10 100 Td (AB1234CD) Tj ET", "", vec![]);
    assert_eq!(under(&mut doc, 0, &[[40.0, 95.0, 50.0, 110.0]]), 2, "C and D before");
    mark(&mut doc, 0, &[[20.0, 95.0, 40.0, 110.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!((r.marks, r.glyphs), (1, 4));
    let c = content(&doc, 0);
    assert!(c.contains("[(AB) -2000 (CD)] TJ"), "{c}");
    assert!(!c.contains("1234"));
    assert_eq!(under(&mut doc, 0, &[[40.0, 95.0, 50.0, 110.0]]), 2, "C and D are where they were");
    assert_eq!(under(&mut doc, 0, &[[20.0, 95.0, 40.0, 110.0]]), 0);
    // The mark became a black box drawn into the page; the annotation is gone.
    assert!(marks(&doc).is_empty());
    assert!(c.contains("0 0 0 rg") && c.contains("20 95 20 15 re f"), "{c}");
    let doc = reopen(&doc);
    assert!(!content(&doc, 0).contains("1234"));
}

/// #2130: a font with no /Widths is drawn with its embedded program's advances. Measured with a
/// guess from its name instead (Courier's 600 units for "Mono"), the end of the line seemed to
/// lie past a mark that covers all of it on screen, and was kept.
#[test]
fn a_whole_line_under_a_mark_goes_even_without_widths() {
    let text = b"illicit little lilies";
    let font = "<< /Type /Font /Subtype /TrueType /BaseFont /HouseMono /Encoding /WinAnsiEncoding /FontDescriptor 6 0 R >>";
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
        stream("", [b"BT /F1 10 Tf 10 100 Td (".as_slice(), text, b") Tj ET"].concat()),
        font.as_bytes().to_vec(),
        b"<< /Type /FontDescriptor /FontName /HouseMono /Flags 32 /Ascent 900 /Descent -200 /FontFile2 7 0 R >>".to_vec(),
        stream(&format!("/Length1 {}", pdfcraft_fonts::INTER_REGULAR.len()), pdfcraft_fonts::INTER_REGULAR),
    ]);
    // Inter draws these 21 narrow glyphs in about 60 pt; Courier's guess would need 126.
    let line = [5.0, 95.0, 90.0, 112.0];
    mark(&mut doc, 0, &[line], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!(r.glyphs, text.len(), "every glyph of the line goes");
    assert_eq!(under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]), 0, "{}", content(&doc, 0));
}

#[test]
fn added_text_parameters_do_not_keep_redacted_text() {
    // An Edit ▸ Add content item: its stream dictionary keeps the source text under /PCAdded.
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents [4 0 R] /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
        stream("/PCMark /Added /PCAdded << /Kind /Text /Text (AB1234CD) >>", b"BT /F1 10 Tf 10 100 Td (AB1234CD) Tj ET"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
    ]);
    mark(&mut doc, 0, &[[20.0, 95.0, 40.0, 110.0]], "");
    apply(&mut doc, None).unwrap();
    assert!(!content(&doc, 0).contains("1234"));
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(4).any(|w| w == b"1234"), "redacted text left in the saved file");
}

#[test]
fn operators_split_across_content_streams_are_redacted_whole() {
    // One content stream in three pieces, split between tokens: a marked-content dictionary
    // ends in the second piece, and the TJ array that ends it shows its glyphs with the
    // operator in the third.
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents [4 0 R 7 0 R 8 0 R] /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
        stream("", b"/P << /MCID 0"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        stream("", b">> BDC BT /F1 10 Tf 10 100 Td [(AB1234CD)]"),
        stream("", b"TJ ET EMC BT /F1 10 Tf 10 200 Td (KEEP) Tj ET"),
    ]);
    assert_eq!(under(&mut doc, 0, &[[20.0, 95.0, 40.0, 110.0]]), 4, "the verifier sees the split TJ");
    mark(&mut doc, 0, &[[20.0, 95.0, 40.0, 110.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!(r.glyphs, 4, "{r:?}");
    let c = content(&doc, 0);
    assert!(!c.contains("1234"), "redacted glyphs left in the page: {c}");
    assert!(c.contains("KEEP"), "{c}");
    assert_eq!(under(&mut doc, 0, &[[40.0, 95.0, 50.0, 110.0]]), 2, "C and D are where they were");
    // Every operator still has its operands: none was cut off from them.
    for op in pdfcraft_content::parse(c.as_bytes()).ops {
        let want = match op.op.as_slice() {
            b"TJ" | b"Tj" => 1,
            b"BDC" | b"Tf" | b"Td" => 2,
            _ => continue,
        };
        assert_eq!(op.operands.len(), want, "{} lost its operands in {c}", String::from_utf8_lossy(&op.op));
    }
    let doc = reopen(&doc);
    assert!(!content(&doc, 0).contains("1234"));
}

#[test]
fn kerning_spacing_scaling_and_line_operators_are_honoured() {
    // TJ kerning, character and word spacing, 50% horizontal scaling, ' and ".
    let src = b"BT /F1 10 Tf 2 Tc 4 Tw 50 Tz 12 TL 0 200 Td [(AB) -1000 (C D)] TJ (EF) ' 1 0 (GH) \" ET";
    let mut doc = one_page(src, "", vec![]);
    // Line 1 (y 200): A at 0, B at 3.5 (advance (5+2)×0.5), kern +5 → C at 12, space at 15.5,
    // D at 21 (space advance (5+2+4)×0.5 = 5.5). Remove C only.
    mark(&mut doc, 0, &[[12.2, 195.0, 14.8, 210.0]], "");
    // Line 2 (y 188) "EF" and line 3 (y 176) "GH" (Tw 1, Tc 0): remove F and G.
    mark(&mut doc, 0, &[[3.8, 183.0, 6.0, 198.0 - 10.0], [0.2, 171.0, 2.3, 180.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!(r.glyphs, 3, "{r:?}");
    let c = content(&doc, 0);
    assert!(c.contains("[(AB) -1700 ( D)] TJ"), "{c}");
    assert!(c.contains("T*\n[(E) -700] TJ"), "{c}");
    assert!(c.contains("1 Tw\n0 Tc\nT*\n[-500 (H)] TJ"), "{c}");
    // Everything else stays readable where it was.
    assert_eq!(under(&mut doc, 0, &[[20.0, 195.0, 30.0, 210.0]]), 1, "D");
    assert_eq!(under(&mut doc, 0, &[[2.6, 171.0, 6.0, 180.0]]), 1, "H");
}

#[test]
fn rotated_text_and_composite_fonts() {
    // A Type0 Identity-H font (two-byte codes) with /W widths, and a 90° text matrix.
    let t0 = b"<< /Type /Font /Subtype /Type0 /BaseFont /X /Encoding /Identity-H /DescendantFonts [<< /Type /Font /Subtype /CIDFontType2 /BaseFont /X /DW 1000 /W [1 [500 500] 3 4 250] >>] >>".to_vec();
    let src = b"BT /F2 10 Tf 0 1 -1 0 100 50 Tm <0001000200030004> Tj ET";
    let mut doc = one_page(src, "", vec![]);
    let font_ref = doc.add(Object::Dict(Dict::new()));
    let parsed = {
        let mut lx = pdfcraft_cos::Lexer::new(&t0, 0);
        lx.object().unwrap()
    };
    doc.set(font_ref, parsed);
    let page = pdfcraft_model::pages(&doc)[0].obj;
    doc.update_dict(page, |d| {
        let mut res = d.get(b"Resources").and_then(Object::as_dict).cloned().unwrap();
        let mut fonts = res.get(b"Font").and_then(Object::as_dict).cloned().unwrap();
        fonts.set(b"F2".to_vec(), Object::Ref(font_ref));
        res.set(b"Font".to_vec(), Object::Dict(fonts));
        d.set(b"Resources".to_vec(), Object::Dict(res));
    })
    .unwrap();
    // Glyphs run upwards from y 50: CID1 50–55, CID2 55–60, CID3 60–62.5, CID4 62.5–65.
    mark(&mut doc, 0, &[[85.0, 55.5, 105.0, 61.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!(r.glyphs, 2, "CIDs 2 and 3");
    let c = content(&doc, 0);
    assert!(c.contains("[<0001> -750 <0004>] TJ") || c.contains("[(\\000\\001) -750 (\\000\\004)] TJ"), "{c}");
}

#[test]
fn vertical_writing_text_under_a_mark_fails_closed() {
    // A Type0 font laid out vertically (Identity-V / CMap WMode 1) cannot have its glyphs placed
    // under a mark by the horizontal interpreter, so Apply Redactions must fail rather than ship
    // the text under the box. The horizontal control (Identity-H) is redacted normally.
    let make = |encoding: &str| -> Document {
        let t0 = format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont /X /Encoding /{encoding} /DescendantFonts [<< /Type /Font /Subtype /CIDFontType2 /BaseFont /X /DW 1000 /W [1 [500 500] 3 4 250] >>] >>"
        )
        .into_bytes();
        let src = b"BT /F2 10 Tf 0 1 -1 0 100 50 Tm <0001000200030004> Tj ET";
        let mut doc = one_page(src, "", vec![]);
        let font_ref = doc.add(Object::Dict(Dict::new()));
        let parsed = {
            let mut lx = pdfcraft_cos::Lexer::new(&t0, 0);
            lx.object().unwrap()
        };
        doc.set(font_ref, parsed);
        let page = pdfcraft_model::pages(&doc)[0].obj;
        doc.update_dict(page, |d| {
            let mut res = d.get(b"Resources").and_then(Object::as_dict).cloned().unwrap();
            let mut fonts = res.get(b"Font").and_then(Object::as_dict).cloned().unwrap();
            fonts.set(b"F2".to_vec(), Object::Ref(font_ref));
            res.set(b"Font".to_vec(), Object::Dict(fonts));
            d.set(b"Resources".to_vec(), Object::Dict(res));
        })
        .unwrap();
        doc
    };

    // Identity-V: apply must refuse rather than report success with the text still in the file.
    let mut vdoc = make("Identity-V");
    mark(&mut vdoc, 0, &[[85.0, 55.5, 105.0, 61.0]], "");
    let err = apply(&mut vdoc, None).unwrap_err();
    assert_eq!(err, RedactError::VerticalText(1), "vertical text with a pending mark must not silently pass");
    let msg = err.to_string();
    assert!(msg.contains("cannot tell whether"), "{msg}");
    assert!(!msg.contains("text under a redaction mark"), "{msg}");

    // Identity-H control: the same glyphs and mark are redacted normally.
    let mut hdoc = make("Identity-H");
    mark(&mut hdoc, 0, &[[85.0, 55.5, 105.0, 61.0]], "");
    let r = apply(&mut hdoc, None).unwrap();
    assert_eq!(r.glyphs, 2, "the horizontal control is redacted: {r:?}");
}

#[test]
fn images_are_removed_or_have_their_pixels_cleared() {
    // Image 1 is fully covered; image 2 (4×1 gray, all white) is half covered.
    let img = stream("/Type /XObject /Subtype /Image /Width 4 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", [255, 255, 255, 255]);
    let src = b"q 10 0 0 10 10 10 cm /Im1 Do Q q 40 0 0 10 100 100 cm /Im2 Do Q";
    let mut doc = one_page(src, "/XObject << /Im1 7 0 R /Im2 7 0 R >>", vec![img]);
    mark(&mut doc, 0, &[[5.0, 5.0, 25.0, 25.0], [95.0, 95.0, 120.0, 115.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!((r.images_removed, r.images_cleared), (1, 1), "{r:?}");
    let c = content(&doc, 0);
    assert!(!c.contains("/Im1 Do") && !c.contains("/Im2 Do"), "{c}");
    let p = pdfcraft_model::pages(&doc).swap_remove(0);
    let res = doc.resolve(p.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let xo = doc.resolve(res.get(b"XObject").unwrap()).as_dict().cloned().unwrap();
    let new = xo.iter().find(|(k, _)| k.starts_with(b"PCRedacted")).map(|(_, v)| v.clone()).expect("a cleared copy");
    let Object::Stream(s) = &*doc.resolve(&new) else { panic!() };
    assert_eq!(s.decoded().unwrap(), [0, 0, 255, 255], "pixels 1–2 (x 100–120) cleared");
    let Object::Stream(orig) = &*doc.get(ObjRef::new(7, 0)) else { panic!() };
    assert_eq!(orig.decoded().unwrap(), [255; 4], "the shared original is untouched");
}

#[test]
fn vectors_are_removed_or_clipped_and_inline_images_go() {
    let src = b"0 g 10 10 20 20 re f 0 0 300 300 re f q 10 0 0 10 50 50 cm BI /W 1 /H 1 /CS /G /BPC 8 ID \x80 EI Q 1 0 0 RG 150 150 m 160 160 l S";
    let mut doc = one_page(src, "", vec![]);
    mark(&mut doc, 0, &[[5.0, 5.0, 35.0, 35.0], [45.0, 45.0, 65.0, 65.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!((r.paths_removed, r.paths_clipped, r.images_removed), (1, 1, 1), "{r:?}");
    let c = content(&doc, 0);
    assert!(!c.contains("10 10 20 20 re"), "{c}");
    assert!(c.contains("W*\nn\n0 0 300 300 re\nf\nQ"), "the page-size rect is clipped: {c}");
    assert!(!c.contains("BI"), "{c}");
    assert!(c.contains("150 150 m"), "the line elsewhere stays");
}

/// A tiling pattern whose cell draws secret text: apply must rewrite the pattern stream, and the
/// saved file must not keep the secret (verify also walks Pattern resources).
#[test]
fn tiling_pattern_text_under_a_mark_does_not_survive() {
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (REDPATTERNSECRET) Tj ET",
    );
    let mut doc = one_page(b"/Pattern cs /P1 scn 0 0 300 300 re f", "/Pattern << /P1 7 0 R >>", vec![pattern]);
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]) >= 1, "verify sees pattern glyphs before apply");
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"REDPATTERNSECRET".len()).any(|w| w == b"REDPATTERNSECRET"), "pattern text survived the save");
    let mut saved = Document::open(Arc::new(bytes)).unwrap();
    assert_eq!(under(&mut saved, 0, &[[0.0, 0.0, 300.0, 300.0]]), 0);
}

/// Pattern colour selected for text painting must also be rewritten/doomed when the shown text is
/// removed under a mark.
#[test]
fn pattern_coloured_text_under_a_mark_does_not_survive() {
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (REDPATTERNTEXTSECRET) Tj ET",
    );
    let mut doc = one_page(b"/Pattern cs /P1 scn BT /F1 10 Tf 10 100 Td (SECRET) Tj ET", "/Pattern << /P1 7 0 R >>", vec![pattern]);
    assert!(under(&mut doc, 0, &[[5.0, 95.0, 60.0, 112.0]]) >= 1, "verify sees the pattern-coloured text before apply");
    mark(&mut doc, 0, &[[5.0, 95.0, 60.0, 112.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"REDPATTERNTEXTSECRET".len()).any(|w| w == b"REDPATTERNTEXTSECRET"), "pattern text survived the save");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    assert!(
        res.get(b"Pattern").is_none_or(|p| saved.resolve(p).as_dict().is_none_or(|d| !d.contains(b"P1"))),
        "pattern resource stayed linked after redacting only text"
    );
}

/// Shadings under a mark are dropped (not only clipped) so samples cannot survive.
#[test]
fn shadings_under_a_mark_are_removed_not_only_clipped() {
    let mut doc = one_page(
        b"/Sh1 sh",
        "/Shading << /Sh1 7 0 R >>",
        vec![b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 300 300] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>".to_vec()],
    );
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]) >= 1, "verify counts a leftover shading");
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let c = content(&doc, 0);
    assert!(!c.contains(" sh"), "shading paint must go: {c}");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    assert!(res.get(b"Shading").is_none_or(|s| saved.resolve(s).as_dict().is_none_or(|d| d.is_empty())));
}

/// Direct (non-indirect) PatternType 2 dictionaries must be doomed; leaving them linked keeps
/// function samples after a full save even though verify used to miss them.
#[test]
fn direct_pattern_type_2_under_a_mark_does_not_survive() {
    let func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETDIRPAT!!");
    let mut doc = one_page(
        b"/Pattern cs /P1 scn 0 0 300 300 re f",
        "/Pattern << /P1 << /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 7 0 R >> >> >>",
        vec![func],
    );
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]) >= 1, "verify must count direct PatternType 2");
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETDIRPAT!!".len()).any(|w| w == b"SECRETDIRPAT!!"), "direct PatternType 2 samples survived");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let resources = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    assert!(resources.get(b"Pattern").is_none_or(|p| saved.resolve(p).as_dict().is_none_or(|d| d.is_empty())));
}

/// Direct `/Shading` dictionaries stay linked if only the `sh` operator is dropped.
#[test]
fn direct_shading_under_a_mark_does_not_survive() {
    let func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETDIRSH!!!");
    let mut doc =
        one_page(b"/Sh1 sh", "/Shading << /Sh1 << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 300 300] /Function 7 0 R >> >>", vec![func]);
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]) >= 1);
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETDIRSH!!!".len()).any(|w| w == b"SECRETDIRSH!!!"), "direct shading samples survived");
}

/// Doomed PatternType 2 must leave `/Pattern` even when `scn` remains in the stream.
#[test]
fn doomed_pattern_type_2_is_unlinked_despite_lingering_scn() {
    let func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETTYPE2PAT");
    let mut doc = one_page(
        b"/Pattern cs /P1 scn 0 0 300 300 re f",
        "/Pattern << /P1 7 0 R >>",
        vec![b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 8 0 R >> >>".to_vec(), func],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    // Content may still name /P1 via scn; the resource entry must still be gone.
    assert!(content(&doc, 0).contains("scn") || !content(&doc, 0).contains("/P1"), "fixture still selects the pattern or dropped it");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETTYPE2PAT".len()).any(|w| w == b"SECRETTYPE2PAT"), "doomed PatternType 2 stayed linked");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    assert!(res.get(b"Pattern").is_none_or(|p| saved.resolve(p).as_dict().is_none_or(|d| !d.contains(b"P1"))));
}

/// ISO 32000: a form inherits the caller's graphics state, including Pattern colour. Selecting a
/// pattern on the page and painting only inside the form must still rewrite/doom that pattern.
#[test]
fn form_inherits_page_pattern_colour_under_a_mark() {
    let func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETFORMPAT!!");
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300]", b"0 0 300 300 re f");
    let mut doc = one_page(
        b"/Pattern cs /P1 scn /Fm1 Do",
        "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>",
        vec![b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 9 0 R >> >>".to_vec(), form, func],
    );
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]) >= 1, "verify must count inherited pattern paint in the form");
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETFORMPAT!!".len()).any(|w| w == b"SECRETFORMPAT!!"), "inherited form pattern samples survived");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    assert!(res.get(b"Pattern").is_none_or(|p| saved.resolve(p).as_dict().is_none_or(|d| !d.contains(b"P1"))));
}

/// A form with its own `/Resources` (fonts, etc.) does not inherit the page `/Pattern` map, but
/// still inherits Pattern colour. Lookup must fall back to the caller's Pattern dictionary.
#[test]
fn form_with_own_resources_inherits_page_pattern_colour() {
    let func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETFORMRESPAT");
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Font << /F1 5 0 R >> >>", b"0 0 300 300 re f");
    let mut doc = one_page(
        b"/Pattern cs /P1 scn /Fm1 Do",
        "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>",
        vec![b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 9 0 R >> >>".to_vec(), form, func],
    );
    assert!(
        under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]) >= 1,
        "verify must count page Pattern colour painted inside a form that has its own Resources"
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(
        !bytes.windows(b"SECRETFORMRESPAT".len()).any(|w| w == b"SECRETFORMRESPAT"),
        "page Pattern samples survived through a form with own Resources"
    );
}

/// Inherited page Pattern colour must not be shadowed by a form-local `/Pattern` entry of the
/// same name when the form only paints with the inherited colour.
#[test]
fn inherited_pattern_colour_ignores_form_local_name_shadow() {
    let page_func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETPAGESHADOW");
    let form_func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SAFEFORMSHADOW!!");
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Pattern << /P1 10 0 R >> >>", b"0 0 300 300 re f");
    let mut doc = one_page(
        b"/Pattern cs /P1 scn /Fm1 Do",
        "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>",
        vec![
            b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 9 0 R >> >>".to_vec(),
            form,
            page_func,
            b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 11 0 R >> >>".to_vec(),
            form_func,
        ],
    );
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]) >= 1, "verify must count the page Pattern under inherited paint");
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(
        !bytes.windows(b"SECRETPAGESHADOW".len()).any(|w| w == b"SECRETPAGESHADOW"),
        "page Pattern samples survived behind a form-local /P1 shadow"
    );
}

/// A resource-less form under a form that has its own `/Resources` must keep Foreign name scope:
/// its `/P1 scn` selects the outer form's Pattern, not the caller's doomed `/P1`.
#[test]
fn resource_less_child_under_foreign_form_preserves_name_scope() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETFOREIGN!!) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SAFEFOREIGNCHILD) Tj ET",
    );
    // Inner has no /Resources; selects /P1 against the outer form's Pattern map.
    let inner = stream("/Type /XObject /Subtype /Form /BBox [0 0 100 100]", b"/Pattern cs /P1 scn 0 0 100 100 re f");
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /Pattern << /P1 10 0 R >> /XObject << /FmInner 9 0 R >> >>",
        b"/FmInner Do",
    );
    let mut doc = one_page(
        // Form is drawn outside the mark so only the page Pattern is under redaction; the child's
        // `/P1 scn` must not keep the caller's cleaned `/P1` linked via a Holder scope reset.
        b"/Pattern cs /P1 scn 0 0 50 50 re f q 1 0 0 1 200 200 cm /FmOuter Do Q",
        "/Pattern << /P1 7 0 R >> /XObject << /FmOuter 8 0 R >>",
        // 7 page Pattern, 8 outer, 9 inner, 10 form Pattern
        vec![page_pat, outer, inner, form_pat],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 50.0, 50.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETFOREIGN!!".len()).any(|w| w == b"SECRETFOREIGN!!"), "caller Pattern cell text survived");
    assert!(bytes.windows(b"SAFEFOREIGNCHILD".len()).any(|w| w == b"SAFEFOREIGNCHILD"), "outer form Pattern was wrongly unlinked");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_none_or(|d| !d.contains(b"P1")), "caller /P1 kept by resource-less child under Foreign parent: {pat:?}");
}

/// Nested form DAGs that `Do` the same child many times under one Pattern state must not explode
/// the usage scan; memoize by `(ObjRef, pattern-state)` and still unlink a doomed unused pattern.
#[test]
fn nested_form_dag_pattern_scan_stays_bounded() {
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETDAGBOUND) Tj ET",
    );
    // F0..F8: each invokes the next twice (binary fan-out). Leaf is empty. Without memo this is
    // 2^8 leaf visits; with `(ObjRef, state)` memo it is O(depth). Forms never paint the pattern.
    let leaf = stream("/Type /XObject /Subtype /Form /BBox [0 0 10 10]", b"q Q");
    let mut extras: Vec<Vec<u8>> = vec![pattern];
    // Obj nums: 7=pattern, 8=F0, 9=F1, … 16=F8(leaf)
    for i in 0..8 {
        let next = 9 + i;
        extras
            .push(stream(&format!("/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /N {next} 0 R >> >>"), b"/N Do /N Do"));
    }
    extras.push(leaf);
    let xo = (0..9).map(|i| format!("/F{i} {} 0 R", 8 + i)).collect::<Vec<_>>().join(" ");
    let mut doc = one_page(b"/Pattern cs /P1 scn 0 0 40 40 re f /F0 Do", &format!("/Pattern << /P1 7 0 R >> /XObject << {xo} >>"), extras);
    mark(&mut doc, 0, &[[0.0, 0.0, 40.0, 40.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETDAGBOUND".len()).any(|w| w == b"SECRETDAGBOUND"), "pattern survived; DAG scan fail-closed or leaked");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_none_or(|d| !d.contains(b"P1")), "unused pattern kept after bounded DAG scan: {pat:?}");
}

/// ActualText on a tiling pattern's `/Properties` must not survive when the marked content is
/// stripped under a mark (same prune_properties path as form rewrite).
#[test]
fn tiling_pattern_properties_lose_replacement_text_under_a_mark() {
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> /Properties << /P0 8 0 R >> >>",
        b"/Span /P0 BDC BT /F1 10 Tf 10 10 Td (SECRET) Tj ET EMC",
    );
    let mut doc = one_page(
        b"/Pattern cs /P1 scn 0 0 300 300 re f",
        "/Pattern << /P1 7 0 R >>",
        vec![pattern, b"<< /ActualText (LEAK_PATTERN_PROP) /Alt (LEAK_ALT) /E (LEAK_E) /T (LEAK_T) >>".to_vec()],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"LEAK_PATTERN_PROP".len()).any(|w| w == b"LEAK_PATTERN_PROP"), "pattern ActualText survived");
    assert!(!bytes.windows(b"LEAK_ALT".len()).any(|w| w == b"LEAK_ALT"), "pattern Alt survived");
    assert!(!bytes.windows(b"SECRET".len()).any(|w| w == b"SECRET"), "pattern text survived");
}

/// Form paints local `/P1` then restores inherited page `/P1` via `q`/`Q`. Both must be rewritten;
/// name-only dedupe must not skip the restored inherited fill.
#[test]
fn q_restore_rewrites_inherited_and_local_pattern_separately() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETPAGEQBOTH) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETFORMQBOTH) Tj ET",
    );
    // Local paint first (clears from_caller), then Q restores inherited page colour for the second fill.
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Pattern << /P1 10 0 R >> >>",
        b"q /Pattern cs /P1 scn 0 0 100 100 re f Q 150 150 100 100 re f",
    );
    let mut doc = one_page(b"/Pattern cs /P1 scn /Fm1 Do", "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>", vec![page_pat, form, form_pat]);
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETPAGEQBOTH".len()).any(|w| w == b"SECRETPAGEQBOTH"), "inherited page Pattern survived q/Q dedupe skip");
    assert!(!bytes.windows(b"SECRETFORMQBOTH".len()).any(|w| w == b"SECRETFORMQBOTH"), "form-local Pattern survived");
}

/// Inherited caller `/P1` rewrite must not delete/overwrite a form-local `/P1` on cleaned_res.
#[test]
fn inherited_pattern_rewrite_does_not_clobber_form_local_pattern() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETPAGECLOB!!) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SAFEFORMLOCAL!!) Tj ET",
    );
    // Inherited fill under the mark dooms the page Pattern; a later local `/P1` paint outside the
    // mark must keep the form-local entry (inherited install must not delete/overwrite it).
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Pattern << /P1 9 0 R >> >>",
        b"0 0 100 100 re f q 1 0 0 1 200 200 cm /Pattern cs /P1 scn 0 0 50 50 re f Q",
    );
    let mut doc = one_page(b"/Pattern cs /P1 scn /Fm1 Do", "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>", vec![page_pat, form, form_pat]);
    mark(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETPAGECLOB!!".len()).any(|w| w == b"SECRETPAGECLOB!!"), "page Pattern cell survived");
    assert!(bytes.windows(b"SAFEFORMLOCAL!!".len()).any(|w| w == b"SAFEFORMLOCAL!!"), "form-local /P1 was clobbered by inherited rewrite install");
}

/// Nested form must resolve inherited page `/P1` via caller_patterns, not the outer form's local map.
#[test]
fn nested_form_keeps_page_pattern_map_through_outer_local_shadow() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETPAGENEST!!) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SAFEFORMNEST!!!!) Tj ET",
    );
    let inner = stream("/Type /XObject /Subtype /Form /BBox [0 0 100 100]", b"0 0 100 100 re f");
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /Pattern << /P1 10 0 R >> /XObject << /FmInner 9 0 R >> >>",
        b"/FmInner Do",
    );
    let mut doc = one_page(
        b"/Pattern cs /P1 scn /FmOuter Do",
        "/Pattern << /P1 7 0 R >> /XObject << /FmOuter 8 0 R >>",
        vec![page_pat, outer, inner, form_pat],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETPAGENEST!!".len()).any(|w| w == b"SECRETPAGENEST!!"), "page Pattern survived nested Do shadow");
    assert!(bytes.windows(b"SAFEFORMNEST!!!!".len()).any(|w| w == b"SAFEFORMNEST!!!!"), "outer form-local Pattern was wrongly rewritten");
}

/// Form-local Pattern inherited by a child must not bubble as an inherited rewrite onto the page.
#[test]
fn form_local_inherited_rewrite_does_not_bubble_to_page() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (CALLERKEEPBUBBLE) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETFORMBUBBLE) Tj ET",
    );
    let inner = stream("/Type /XObject /Subtype /Form /BBox [0 0 80 80]", b"0 0 80 80 re f");
    // Outer selects its local /P1 then Do's a resource-less child (inherits form-local colour).
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 80 80] /Resources << /Pattern << /P1 10 0 R >> /XObject << /FmInner 9 0 R >> >>",
        b"/Pattern cs /P1 scn /FmInner Do",
    );
    let mut doc = one_page(
        b"q 1 0 0 1 0 0 cm /FmOuter Do Q /Pattern cs /P1 scn 200 200 80 80 re f",
        "/Pattern << /P1 7 0 R >> /XObject << /FmOuter 8 0 R >>",
        vec![page_pat, outer, inner, form_pat],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 80.0, 80.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETFORMBUBBLE".len()).any(|w| w == b"SECRETFORMBUBBLE"), "form Pattern cell survived");
    assert!(bytes.windows(b"CALLERKEEPBUBBLE".len()).any(|w| w == b"CALLERKEEPBUBBLE"), "page /P1 was bubbled-over by form-local inherited rewrite");
}

/// Mixed fill/stroke ownership: outer inherits page fill `/P1` and selects a local stroke `/P1`
/// before `Do`ing a child. The child must redact the form-local stroke against the outer map, not
/// resolve it against `caller_patterns` and skip it (Bugbot r4848903251).
#[test]
fn mixed_fill_stroke_inherit_maps_redact_local_stroke() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETMIXFILL!!) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETMIXSTROKE) Tj ET",
    );
    // Child paints inherited fill and stroke (no local scn).
    let inner = stream("/Type /XObject /Subtype /Form /BBox [0 0 100 100]", b"0 0 100 100 re B");
    // Outer keeps inherited fill, selects local stroke /P1, then Dos the child.
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /Pattern << /P1 10 0 R >> /XObject << /FmInner 9 0 R >> >>",
        b"/Pattern CS /P1 SCN /FmInner Do",
    );
    let mut doc = one_page(
        b"/Pattern cs /P1 scn /FmOuter Do",
        "/Pattern << /P1 7 0 R >> /XObject << /FmOuter 8 0 R >>",
        vec![page_pat, outer, inner, form_pat],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETMIXFILL!!".len()).any(|w| w == b"SECRETMIXFILL!!"), "inherited fill Pattern survived mixed-map skip");
    assert!(!bytes.windows(b"SECRETMIXSTROKE".len()).any(|w| w == b"SECRETMIXSTROKE"), "local stroke Pattern skipped via single inherit_map");
}

/// Page Pattern colour active, outer form selects its own local `/P1`, child inherits that local
/// colour. Child rewrite must stay on the outer form — not be misclassified as page-inherited
/// because "any Pattern colour is selected" (Bugbot r4848903242).
#[test]
fn form_local_child_rewrite_not_misclassified_as_page_inherited() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SAFEPAINTCALLER!) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETLOCALCHILD) Tj ET",
    );
    let inner = stream("/Type /XObject /Subtype /Form /BBox [0 0 80 80]", b"0 0 80 80 re f");
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 80 80] /Resources << /Pattern << /P1 10 0 R >> /XObject << /FmInner 9 0 R >> >>",
        b"/Pattern cs /P1 scn /FmInner Do",
    );
    let mut doc = one_page(
        // Page Pattern colour is selected (scn clears from_caller) then outer Do; surviving page
        // paint outside the mark must keep the page /P1 cell.
        b"/Pattern cs /P1 scn /FmOuter Do q 1 0 0 1 200 200 cm /Pattern cs /P1 scn 0 0 80 80 re f Q",
        "/Pattern << /P1 7 0 R >> /XObject << /FmOuter 8 0 R >>",
        vec![page_pat, outer, inner, form_pat],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 80.0, 80.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETLOCALCHILD".len()).any(|w| w == b"SECRETLOCALCHILD"), "form-local Pattern survived");
    assert!(bytes.windows(b"SAFEPAINTCALLER!".len()).any(|w| w == b"SAFEPAINTCALLER!"), "page /P1 clobbered by misclassified inherited rewrite");
}

/// Same-name local and inherited Pattern rewrites must not share a name-only Output.patterns slot
/// (Bugbot r4848903227): inherited doom must not resurrect onto the form-local map or vice versa.
#[test]
fn same_name_local_and_inherited_pattern_rewrites_keep_ownership() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETOWNPAGE!!!) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SAFEOWNFORMLOCAL) Tj ET",
    );
    // Inherited fill under the mark (dooms page /P1); local /P1 paint outside the mark must keep
    // the form entry — name-only install must not swap or drop the wrong ownership.
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Pattern << /P1 9 0 R >> >>",
        b"0 0 100 100 re f q 1 0 0 1 200 200 cm /Pattern cs /P1 scn 0 0 50 50 re f Q",
    );
    let mut doc = one_page(b"/Pattern cs /P1 scn /Fm1 Do", "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>", vec![page_pat, form, form_pat]);
    mark(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETOWNPAGE!!!".len()).any(|w| w == b"SECRETOWNPAGE!!!"), "page Pattern survived ownership collision");
    assert!(bytes.windows(b"SAFEOWNFORMLOCAL".len()).any(|w| w == b"SAFEOWNFORMLOCAL"), "form-local /P1 lost via name-only Output.patterns");
}

/// Hidden-layer sanitize must seed Pattern colour from ISO-inherited paint so a form that only
/// paints under an off OC (no local scn) still dooms the caller's pattern (Bugbot r4848903282).
#[test]
fn sanitizing_hidden_layers_dooms_inherited_form_pattern_paint() {
    use crate::sanitize::{Hidden, remove_hidden};
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETHIDINHERIT) Tj ET",
    );
    // Form paints inherited Pattern colour only inside a hidden OC (no scn in the form stream).
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300]", b"/OC /L1 BDC 0 0 300 300 re f EMC");
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [7 0 R] /D << /OFF [7 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /Properties << /L1 7 0 R >> /Pattern << /P1 8 0 R >> /XObject << /Fm1 9 0 R >> >> >>".to_vec(),
        stream("", b"/Pattern cs /P1 scn /Fm1 Do"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
        pattern,
        form,
    ]);
    remove_hidden(&mut doc, &[Hidden::HiddenLayers]).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETHIDINHERIT".len()).any(|w| w == b"SECRETHIDINHERIT"), "inherited hidden-layer Pattern cell survived sanitize");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_none_or(|d| !d.contains(b"P1")), "inherited hidden-layer Pattern entry survived: {pat:?}");
}

/// Form stripping inherited Pattern paint under a hidden OC must not doom/unlink the caller
/// pattern while the page (or another visible Do) still paints it (Bugbot r4849036862).
#[test]
fn hidden_form_inherited_strip_keeps_visibly_used_caller_pattern() {
    use crate::sanitize::{Hidden, remove_hidden};
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SAFEVISIBLECALLER) Tj ET",
    );
    // Form: inherited colour only inside hidden OC. Page also paints the same Pattern visibly.
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 100 100]", b"/OC /L1 BDC 0 0 100 100 re f EMC");
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [7 0 R] /D << /OFF [7 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /Properties << /L1 7 0 R >> /Pattern << /P1 8 0 R >> /XObject << /Fm1 9 0 R >> >> >>".to_vec(),
        stream("", b"/Pattern cs /P1 scn /Fm1 Do 200 200 80 80 re f"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
        pattern,
        form,
    ]);
    remove_hidden(&mut doc, &[Hidden::HiddenLayers]).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(
        bytes.windows(b"SAFEVISIBLECALLER".len()).any(|w| w == b"SAFEVISIBLECALLER"),
        "caller Pattern unlinked while page still paints it after form hidden-strip"
    );
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_some_and(|d| d.contains(b"P1")), "caller /P1 dropped despite visible page paint: {pat:?}");
}

/// Form-local `/P1` paint must not make `still_named` skip dooming a distinct inherited caller
/// `/P1` that only painted under a hidden OC (Bugbot r4849036853).
#[test]
fn form_local_same_name_does_not_hide_inherited_hidden_pattern_doom() {
    use crate::sanitize::{Hidden, remove_hidden};
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETHIDCALLERP) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SAFEFORMLOCALHID) Tj ET",
    );
    // Inherited paint only under hidden OC; visible local /P1 must not block caller doom.
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Pattern << /P1 10 0 R >> /Properties << /L1 7 0 R >> >>",
        b"/OC /L1 BDC 0 0 100 100 re f EMC /Pattern cs /P1 scn 200 200 50 50 re f",
    );
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [7 0 R] /D << /OFF [7 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /Pattern << /P1 8 0 R >> /XObject << /Fm1 9 0 R >> >> >>".to_vec(),
        stream("", b"/Pattern cs /P1 scn /Fm1 Do"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
        page_pat,
        form,
        form_pat,
    ]);
    remove_hidden(&mut doc, &[Hidden::HiddenLayers]).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(
        !bytes.windows(b"SECRETHIDCALLERP".len()).any(|w| w == b"SECRETHIDCALLERP"),
        "caller Pattern survived behind form-local same-name still_named"
    );
    assert!(bytes.windows(b"SAFEFORMLOCALHID".len()).any(|w| w == b"SAFEFORMLOCALHID"), "form-local Pattern was wrongly unlinked");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_none_or(|d| !d.contains(b"P1")), "caller /P1 kept via form-local name shadow: {pat:?}");
}

/// Hidden-layer sanitize must doom Pattern paint under an off OC, not only `sh` shadings.
#[test]
fn sanitizing_hidden_layers_dooms_pattern_paint() {
    use crate::sanitize::{Hidden, remove_hidden};
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETHIDPAT!!) Tj ET",
    );
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [7 0 R] /D << /OFF [7 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /Properties << /L1 7 0 R >> /Pattern << /P1 8 0 R >> >> >>".to_vec(),
        stream("", b"/OC /L1 BDC /Pattern cs /P1 scn 0 0 300 300 re f EMC"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
        pattern,
    ]);
    remove_hidden(&mut doc, &[Hidden::HiddenLayers]).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETHIDPAT!!".len()).any(|w| w == b"SECRETHIDPAT!!"), "hidden-layer Pattern cell survived sanitize");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_none_or(|d| !d.contains(b"P1")), "hidden-layer Pattern entry survived: {pat:?}");
}

/// Resource-less form under two Foreign parents with different ColorSpace bindings must not share a memo slot.
#[test]
fn pattern_scan_memo_distinguishes_foreign_parent_resources() {
    let secret = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETMERES!!) Tj ET",
    );
    // Shared resource-less leaf. Under FmA, `/CS1` is DeviceRGB (not Pattern) so the paint does not
    // keep page `/P1`. Under FmB, `/CS1` is Pattern and `/P1` is form-local — wait, Foreign scn
    // never counts as holder. So leaf must paint with *inherited* holder colour, and parents must
    // differ in a nested Do target that only B resolves to a painter…
    // Leaf paints inherited colour only (`re f`). Parents differ by whether they clear colour first.
    // That is gs-state, already in the key.
    //
    // Concrete: leaf does `/N Do`. FmA maps `/N` to an empty form; FmB maps `/N` to a form that
    // paints with inherited Pattern colour. Same leaf ObjRef, different parent XObject bindings.
    let nest_empty = stream("/Type /XObject /Subtype /Form /BBox [0 0 50 50]", b"q Q");
    let nest_paint = stream("/Type /XObject /Subtype /Form /BBox [0 0 50 50]", b"0 0 50 50 re f");
    let leaf = stream("/Type /XObject /Subtype /Form /BBox [0 0 50 50]", b"/N Do");
    let fa = stream("/Type /XObject /Subtype /Form /BBox [0 0 50 50] /Resources << /XObject << /L 11 0 R /N 9 0 R >> >>", b"/L Do");
    let fb = stream("/Type /XObject /Subtype /Form /BBox [0 0 50 50] /Resources << /XObject << /L 11 0 R /N 10 0 R >> >>", b"/L Do");
    let mut doc = one_page(
        // Doom page P1 under mark; surviving Dos still run under Pattern colour. still_used must
        // see FmB→leaf→nest_paint; a stale false memo from FmA (N=empty) would drop the cleaned cell.
        b"/Pattern cs /P1 scn 0 0 40 40 re f /FmA Do /FmB Do",
        "/Pattern << /P1 7 0 R >> /XObject << /FmA 8 0 R /FmB 12 0 R >>",
        // 7 secret, 8 FmA, 9 nest_empty, 10 nest_paint, 11 leaf, 12 FmB
        vec![secret, fa, nest_empty, nest_paint, leaf, fb],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 40.0, 40.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETMERES!!".len()).any(|w| w == b"SECRETMERES!!"), "pattern cell text survived");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_some_and(|d| d.contains(b"P1")), "cleaned pattern dropped via stale Foreign memo: {pat:?}");
}

/// A form's own `/Pattern /P1` must not keep the caller's doomed `/P1` linked after redaction.
#[test]
fn form_local_pattern_name_does_not_keep_caller_doomed_pattern() {
    let page_func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETPAGEPAT!!");
    let form_func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SAFEFORMPAT!!!!");
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /Pattern << /P1 10 0 R >> >>",
        b"/Pattern cs /P1 scn 0 0 100 100 re f",
    );
    let mut doc = one_page(
        b"/Pattern cs /P1 scn 0 0 50 50 re f q 1 0 0 1 200 200 cm /Fm1 Do Q",
        "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>",
        vec![
            b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 9 0 R >> >>".to_vec(),
            form,
            page_func,
            b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 11 0 R >> >>".to_vec(),
            form_func,
        ],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 50.0, 50.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETPAGEPAT!!".len()).any(|w| w == b"SECRETPAGEPAT!!"), "caller Pattern samples survived");
    assert!(bytes.windows(b"SAFEFORMPAT!!!!".len()).any(|w| w == b"SAFEFORMPAT!!!!"), "form-local Pattern was wrongly unlinked");
}

/// Redacting a form-local `/P1` must not overwrite/remove the caller's unrelated `/P1`.
#[test]
fn form_local_pattern_redaction_does_not_drop_caller_pattern() {
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (CALLERKEEP!!) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (FORMSECRET!!) Tj ET",
    );
    let form =
        stream("/Type /XObject /Subtype /Form /BBox [0 0 80 80] /Resources << /Pattern << /P1 9 0 R >> >>", b"/Pattern cs /P1 scn 0 0 80 80 re f");
    let mut doc = one_page(
        b"q 1 0 0 1 0 0 cm /Fm1 Do Q /Pattern cs /P1 scn 200 200 80 80 re f",
        "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>",
        vec![page_pat, form, form_pat],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 80.0, 80.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"FORMSECRET!!".len()).any(|w| w == b"FORMSECRET!!"), "form pattern cell survived");
    assert!(bytes.windows(b"CALLERKEEP!!".len()).any(|w| w == b"CALLERKEEP!!"), "caller pattern was dropped via name collision");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    assert!(
        res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned()).is_some_and(|d| d.contains(b"P1")),
        "caller /P1 missing after form-local /P1 rewrite"
    );
}

/// The same form drawn first without Pattern colour and later with it must still count as using the pattern.
#[test]
fn form_drawn_again_under_pattern_colour_is_detected() {
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETWICEFORM) Tj ET",
    );
    // Form paint sits outside the mark so both Dos keep the same form object; memo keys on
    // pattern-state so the second draw (under Pattern colour) is scanned after the first (without).
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300]", b"250 250 20 20 re f");
    let mut doc = one_page(
        b"/Fm1 Do /Pattern cs /P1 scn /Fm1 Do /Pattern cs /P1 scn 0 0 40 40 re f",
        "/Pattern << /P1 7 0 R >> /XObject << /Fm1 8 0 R >>",
        vec![pattern, form],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 40.0, 40.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETWICEFORM".len()).any(|w| w == b"SECRETWICEFORM"), "pattern cell text survived");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_some_and(|d| d.contains(b"P1")), "cleaned pattern used on second Do was dropped: {pat:?}");
}

/// A cleaned tiling pattern still painted after `Q` restores Pattern colour must stay linked.
#[test]
fn tiling_pattern_restored_by_q_stays_linked_after_rewrite() {
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETQRESTORE) Tj ET",
    );
    // Colour is selected, cleared inside `q…Q`, then restored so the page-size fill still paints
    // with the pattern. A partial mark rewrites the cell; the clipped fill must keep `/P1`.
    let mut doc = one_page(b"/Pattern cs /P1 scn q 0 g Q 0 0 300 300 re f", "/Pattern << /P1 7 0 R >>", vec![pattern]);
    mark(&mut doc, 0, &[[0.0, 0.0, 40.0, 40.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETQRESTORE".len()).any(|w| w == b"SECRETQRESTORE"), "pattern cell text survived");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_some_and(|d| d.contains(b"P1")), "cleaned pattern restored by Q was dropped: {pat:?}");
}

/// Named `/ColorSpace` resources must be visible to `install_patterns` usage checks.
#[test]
fn cleaned_tiling_pattern_via_named_colorspace_stays_linked() {
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETNCSKEEP!!) Tj ET",
    );
    let mut doc = one_page(b"/CS1 cs /P1 scn 0 0 300 300 re f", "/ColorSpace << /CS1 /Pattern >> /Pattern << /P1 7 0 R >>", vec![pattern]);
    mark(&mut doc, 0, &[[0.0, 0.0, 40.0, 40.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETNCSKEEP!!".len()).any(|w| w == b"SECRETNCSKEEP!!"), "pattern cell text survived");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let pat = res.get(b"Pattern").and_then(|p| saved.resolve(p).as_dict().cloned());
    assert!(pat.as_ref().is_some_and(|d| d.contains(b"P1")), "cleaned pattern via named ColorSpace was dropped: {pat:?}");
}

/// A shading painted only inside a form XObject must be unlinked from that form's `/Resources`.
#[test]
fn form_shading_under_a_mark_does_not_survive_in_form_resources() {
    let func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETFORMSHAD");
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Shading << /Sh1 8 0 R >> >>", b"/Sh1 sh");
    let mut doc = one_page(
        b"/Fm1 Do",
        "/XObject << /Fm1 7 0 R >>",
        vec![form, b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 300 300] /Function 9 0 R >>".to_vec(), func],
    );
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]]) >= 1);
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETFORMSHAD".len()).any(|w| w == b"SECRETFORMSHAD"), "form shading samples survived");
}

/// Verify must count image XObjects inside a tiling pattern even when the cell CTM misses the mark.
#[test]
fn verify_counts_image_xobjects_inside_tiling_patterns() {
    let img = stream("/Type /XObject /Subtype /Image /Width 4 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", [9, 9, 9, 9]);
    let pattern = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 50 50] /XStep 50 /YStep 50 /Resources << /XObject << /Im1 8 0 R >> >>",
        b"q 50 0 0 50 0 0 cm /Im1 Do Q",
    );
    let mut doc = one_page(b"/Pattern cs /P1 scn 0 0 300 300 re f", "/Pattern << /P1 7 0 R >>", vec![pattern, img]);
    // Mark only the opposite corner: the fill still hits, but the cell-local image bbox does not.
    assert!(under(&mut doc, 0, &[[200.0, 200.0, 300.0, 300.0]]) >= 1, "verify must see the pattern-cell image");
}

/// Dropping `sh` must prune `/Shading`, not an `/XObject` that happens to share the name.
#[test]
fn shading_drop_does_not_prune_xobject_with_same_name() {
    let img = stream("/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", [1, 2]);
    let mut doc = one_page(
        b"/Sh1 sh q 10 0 0 10 250 250 cm /Sh1 Do Q",
        "/Shading << /Sh1 7 0 R >> /XObject << /Sh1 8 0 R >>",
        vec![
            b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 100 100] /Function << /FunctionType 2 /Domain [0 1] /C0 [0 0 0] /C1 [1 1 1] /N 1 >> >>".to_vec(),
            img,
        ],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 150.0, 150.0]], "");
    apply(&mut doc, None).unwrap();
    let page = pdfcraft_model::pages(&doc).swap_remove(0);
    let res = doc.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let xo = doc.resolve(res.get(b"XObject").expect("XObject dict kept")).as_dict().cloned().unwrap();
    assert!(xo.contains(b"Sh1"), "shared-name XObject must not be pruned as a shading");
    assert!(res.get(b"Shading").is_none_or(|s| doc.resolve(s).as_dict().is_none_or(|d| !d.contains(b"Sh1"))));
}

/// Verify mode counts image XObjects under a mark (not only inline images).
#[test]
fn verify_counts_image_xobjects_under_a_mark() {
    let img = stream("/Type /XObject /Subtype /Image /Width 4 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", [1, 2, 3, 4]);
    let mut doc = one_page(b"q 50 0 0 50 20 230 cm /Im1 Do Q", "/XObject << /Im1 7 0 R >>", vec![img]);
    assert!(under(&mut doc, 0, &[[0.0, 200.0, 300.0, 300.0]]) >= 1);
}

/// Apply also clears metadata / bookmarks / attachments / private data that can hold redacted words.
#[test]
fn apply_scrubs_metadata_bookmarks_attachments_and_private_data() {
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /Outlines 7 0 R /PieceInfo << /App << /Private (REDACTMEPRIVATE) >> >> /Names << /EmbeddedFiles << /Names [(secret.txt) 8 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
        stream("", b"BT /F1 10 Tf 20 200 Td (REDACTMEPAGE) Tj ET"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /Outlines /First 9 0 R /Last 9 0 R /Count 1 >>".to_vec(),
        b"<< /Type /Filespec /F (secret.txt) /EF << /F 10 0 R >> >>".to_vec(),
        b"<< /Title (REDACTMEBOOKMARK) /Parent 7 0 R >>".to_vec(),
        stream("", b"REDACTMEATTACH"),
        b"<< /Title (REDACTMEINFO) >>".to_vec(),
    ]);
    let info = ObjRef::new(11, 0);
    doc.trailer_mut().set(b"Info".to_vec(), Object::Ref(info));
    mark(&mut doc, 0, &[[0.0, 180.0, 300.0, 220.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    for secret in [b"REDACTMEPAGE".as_slice(), b"REDACTMEINFO", b"REDACTMEBOOKMARK", b"REDACTMEATTACH", b"REDACTMEPRIVATE"] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret), "{} survived", String::from_utf8_lossy(secret));
    }
}

#[test]
fn shared_form_xobjects_are_copied_not_changed() {
    let form =
        stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Font << /F1 5 0 R >> >>", b"BT /F1 10 Tf 10 100 Td (SECRET) Tj ET");
    let mut objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 8 0 R] /Count 2 /MediaBox [0 0 300 300] /Resources << /XObject << /Fm 7 0 R >> >> >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec(),
        stream("", b"/Fm Do"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        form,
    ];
    objs.push(b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec());
    let mut doc = pdf(objs);
    mark(&mut doc, 0, &[[0.0, 90.0, 300.0, 120.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!((r.glyphs, r.forms_rewritten), (6, 1), "{r:?}");
    assert!(content(&doc, 0).contains("/PCRedacted1 Do"));
    assert_eq!(content(&doc, 1), "/Fm Do", "page 2 shares the stream and the form: untouched");
    assert_eq!(under(&mut doc, 1, &[[0.0, 90.0, 300.0, 120.0]]), 6);
    assert_eq!(under(&mut doc, 0, &[[0.0, 90.0, 300.0, 120.0]]), 0);
}

#[test]
fn redacted_images_and_forms_do_not_survive_a_full_rewrite_save() {
    // Page 1 draws a fully covered image, a partly covered image and a form XObject whose text
    // is under the mark. After Apply Redactions and the forced full rewrite, none of their secret
    // bytes may stay in the saved file, while an unrelated image drawn only on page 2 survives.
    let im1 = b"REDIMGONECOVERED"; // 16 bytes, one gray row
    let impart = b"REDIMGPARTSECRETPUBPARTBOTTOMROW"; // 16-byte secret top row + 16-byte bottom row
    let imkeep = b"PUBIMGKEEPSURVIVE"; // 17 bytes, used only on page 2
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 10 0 R] /Count 2 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /XObject << /Im1 7 0 R /ImPart 8 0 R /FmSecret 9 0 R >> >> >>".to_vec(),
        stream("", b"q 50 0 0 50 20 230 cm /Im1 Do Q q 50 0 0 100 100 180 cm /ImPart Do Q /FmSecret Do"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        stream("/Type /XObject /Subtype /Image /Width 16 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", im1),
        stream("/Type /XObject /Subtype /Image /Width 16 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8", impart),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Font << /F1 5 0 R >> >>",
            b"BT /F1 10 Tf 20 230 Td (REDFORMSECRETTEXT) Tj ET",
        ),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 11 0 R /Resources << /XObject << /ImKeep 12 0 R >> >> >>".to_vec(),
        stream("", b"q 50 0 0 50 20 20 cm /ImKeep Do Q"),
        stream("/Type /XObject /Subtype /Image /Width 17 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", imkeep),
    ];
    let mut doc = pdf(objs);
    mark(&mut doc, 0, &[[0.0, 200.0, 300.0, 300.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert!(r.images_removed >= 1 && r.forms_rewritten >= 1, "{r:?}");

    // The full rewrite that redaction forces must not carry the removed content forward.
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    assert!(!has(b"REDIMGONECOVERED"), "covered image samples survived the save");
    assert!(!has(b"REDIMGPARTSECRET"), "partly covered image's secret row survived the save");
    assert!(!has(b"REDFORMSECRETTEXT"), "the form's redacted text survived the save");

    // The unrelated image drawn only on page 2 stays referenced and intact.
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let keep = pdfcraft_model::pages(&saved).swap_remove(1);
    let res = saved.resolve(keep.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let xo = saved.resolve(res.get(b"XObject").unwrap()).as_dict().cloned().unwrap();
    let kref = xo.get(b"ImKeep").and_then(Object::as_ref).expect("ImKeep still referenced");
    let Object::Stream(s) = &*saved.get(kref) else { panic!("ImKeep is a stream") };
    assert_eq!(s.decoded().unwrap(), imkeep, "the unrelated image survives intact");
}

/// Two pages that draw through one resource dictionary: inherited from the /Pages node, or one
/// dictionary object both pages refer to. Page 1 draws a covered image, a partly covered image
/// and a form whose text is under the mark; page 2 draws /ImKeep, and /Im1 too when `again`.
fn two_pages_one_resource_dictionary(inherited: bool, again: bool) -> Document {
    let res = "<< /Font << /F1 5 0 R >> /XObject << /Im1 7 0 R /ImPart 8 0 R /FmSecret 9 0 R /ImKeep 12 0 R >> >>";
    let (pages_res, page_res) = if inherited { (format!("/Resources {res}"), "") } else { (String::new(), "/Resources 13 0 R") };
    let page2: &[u8] =
        if again { b"q 50 0 0 50 20 20 cm /ImKeep Do Q q 50 0 0 50 120 20 cm /Im1 Do Q" } else { b"q 50 0 0 50 20 20 cm /ImKeep Do Q" };
    pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [3 0 R 10 0 R] /Count 2 {pages_res} >>").into_bytes(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R {page_res} >>").into_bytes(),
        stream("", b"q 50 0 0 50 20 230 cm /Im1 Do Q q 50 0 0 100 100 180 cm /ImPart Do Q /FmSecret Do"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        stream("/Type /XObject /Subtype /Image /Width 16 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", b"REDIMGONECOVERED"),
        stream("/Type /XObject /Subtype /Image /Width 16 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8", b"REDIMGPARTSECRETPUBPARTBOTTOMROW"),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 300 300] /Resources << /Font << /F1 5 0 R >> >>",
            b"BT /F1 10 Tf 20 230 Td (REDFORMSECRETTEXT) Tj ET",
        ),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 11 0 R {page_res} >>").into_bytes(),
        stream("", page2),
        stream("/Type /XObject /Subtype /Image /Width 17 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", b"PUBIMGKEEPSURVIVE"),
        // 13: the dictionary both pages refer to (unused when the resources are inherited).
        if inherited { b"<< >>".to_vec() } else { res.as_bytes().to_vec() },
    ])
}

/// The samples of the image a page's (possibly inherited) resources name `name`.
fn named_image(doc: &Document, page: usize, name: &[u8]) -> Option<Vec<u8>> {
    let p = pdfcraft_model::pages(doc).swap_remove(page);
    let res = doc.resolve(p.dict.get(b"Resources")?).as_dict().cloned()?;
    let xo = doc.resolve(res.get(b"XObject")?).as_dict().cloned()?;
    match &*doc.get(xo.get(name)?.as_ref()?) {
        Object::Stream(s) => s.decoded().ok(),
        _ => None,
    }
}

#[test]
fn redaction_clears_pixels_intersected_without_covering_their_centres() {
    for (content, rect) in
        [(&b"q 200 0 0 100 0 0 cm /Im Do Q"[..], [10.0, 10.0, 20.0, 90.0]), (&b"q 0 100 -200 0 200 0 cm /Im Do Q"[..], [10.0, 5.0, 190.0, 10.0])]
    {
        let mut doc = one_page(
            content,
            "/XObject << /Im 7 0 R >>",
            vec![stream("/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", [123, 234])],
        );
        mark(&mut doc, 0, &[rect], "");
        let report = apply(&mut doc, None).unwrap();
        assert_eq!(report.images_cleared, 1);
        let saved = Document::open(Arc::new(write_full(&doc, &SaveOptions::default()).unwrap())).unwrap();
        assert_eq!(named_image(&saved, 0, b"Im"), None);
        assert_eq!(named_image(&saved, 0, b"PCRedacted1"), Some(vec![0, 234]));
    }
}

/// Apply Redactions gives the page its own pruned /Resources, but the dictionary it drew through
/// before (inherited from the /Pages node, or shared with another page) still named the removed
/// image and form, so a full-rewrite save kept them.
#[test]
fn redacted_xobjects_do_not_survive_through_inherited_or_shared_resources() {
    for inherited in [true, false] {
        let mut doc = two_pages_one_resource_dictionary(inherited, false);
        mark(&mut doc, 0, &[[0.0, 200.0, 300.0, 300.0]], "");
        let r = apply(&mut doc, None).unwrap();
        assert!(r.images_removed >= 1 && r.forms_rewritten >= 1, "{r:?}");

        let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        for secret in [&b"REDIMGONECOVERED"[..], b"REDIMGPARTSECRET", b"REDFORMSECRETTEXT"] {
            assert!(!has(secret), "{} survived the save (inherited: {inherited})", String::from_utf8_lossy(secret));
        }
        // Page 2 still draws its own image through the same dictionary.
        let saved = Document::open(Arc::new(bytes)).unwrap();
        assert_eq!(named_image(&saved, 1, b"ImKeep").as_deref(), Some(&b"PUBIMGKEEPSURVIVE"[..]), "inherited: {inherited}");
    }
}

/// The same image shown on another page is not under a mark there: that page keeps it.
#[test]
fn an_image_another_page_still_draws_through_the_same_resources_is_kept() {
    for inherited in [true, false] {
        let mut doc = two_pages_one_resource_dictionary(inherited, true);
        mark(&mut doc, 0, &[[0.0, 200.0, 300.0, 300.0]], "");
        apply(&mut doc, None).unwrap();
        let saved = Document::open(Arc::new(write_full(&doc, &SaveOptions::default()).unwrap())).unwrap();
        assert_eq!(named_image(&saved, 1, b"Im1").as_deref(), Some(&b"REDIMGONECOVERED"[..]), "inherited: {inherited}");
        assert_eq!(named_image(&saved, 0, b"Im1"), None, "the redacted page no longer names it (inherited: {inherited})");
        assert!(content(&saved, 1).contains("/Im1 Do"), "page 2 is untouched");
    }
}

/// A form without /Resources draws through its caller's: the image it drew under the mark is
/// named by the page's own dictionary, which no `Do` of the page itself ever used.
#[test]
fn an_image_a_form_drew_through_the_pages_resources_does_not_survive() {
    let mut doc = one_page(
        b"/FmBare Do",
        "/XObject << /FmBare 7 0 R /Im1 8 0 R >>",
        vec![
            stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300]", b"q 50 0 0 50 20 230 cm /Im1 Do Q"),
            stream("/Type /XObject /Subtype /Image /Width 16 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", b"REDIMGONECOVERED"),
        ],
    );
    mark(&mut doc, 0, &[[0.0, 200.0, 300.0, 300.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!(r.images_removed, 1, "{r:?}");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(16).any(|w| w == b"REDIMGONECOVERED"), "the image the form drew survived the save");
}

/// Remove Hidden Information has the same rewrite: an off layer's image named by an inherited
/// /Resources must leave the saved file too.
#[test]
fn a_hidden_layers_image_does_not_survive_through_inherited_resources() {
    use crate::sanitize::{Hidden, remove_hidden};
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R] /D << /OFF [6 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /Resources << /XObject << /ImOC 5 0 R >> >> >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R >>".to_vec(),
        stream("", b"q 50 0 0 50 20 20 cm /ImOC Do Q"),
        stream("/Type /XObject /Subtype /Image /Width 16 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /OC 6 0 R", b"HIDDENLAYERIMAGE"),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
    ]);
    let done = remove_hidden(&mut doc, &[Hidden::HiddenLayers]).unwrap();
    assert!(done.iter().any(|(h, n)| *h == Hidden::HiddenLayers && *n > 0), "{done:?}");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(16).any(|w| w == b"HIDDENLAYERIMAGE"), "the off layer's image survived the save");
}

/// Hidden-text/layer sanitizing must not treat every visible shading as hidden just because no
/// rects are in scope.
#[test]
fn sanitizing_hidden_information_keeps_visible_shadings() {
    use crate::sanitize::{Hidden, remove_hidden};
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [7 0 R] /D << /OFF [7 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /Properties << /L1 7 0 R >> /Shading << /Vis 8 0 R /Hidden 9 0 R >> >> >>".to_vec(),
        stream("", b"BT /F1 10 Tf 10 100 Td (Visible) Tj 3 Tr (Hidden) Tj 0 Tr ET /Vis sh /OC /L1 BDC /Hidden sh EMC"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
        b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 300 300] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>".to_vec(),
        b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 300 300] /Function << /FunctionType 2 /Domain [0 1] /C0 [0 1 0] /C1 [1 1 0] /N 1 >> /OC 7 0 R >>".to_vec(),
    ]);
    let done = remove_hidden(&mut doc, &[Hidden::HiddenText, Hidden::HiddenLayers]).unwrap();
    assert!(done.iter().any(|(h, n)| *h == Hidden::HiddenText && *n > 0), "{done:?}");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(bytes.windows(4).any(|w| w == b"/Vis"), "visible shading resource was removed");
    assert!(!bytes.windows(7).any(|w| w == b"/Hidden"), "hidden-layer shading resource survived");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let shading = res.get(b"Shading").and_then(|s| saved.resolve(s).as_dict().cloned()).unwrap_or_default();
    assert!(shading.contains(b"Vis"), "visible shading entry missing: {shading:?}");
    assert!(!shading.contains(b"Hidden"), "hidden-layer shading entry survived in /Resources: {shading:?}");
}

/// A shading painted only inside a hidden layer must not be pruned when a resource-less form still
/// paints the same name through the page `/Shading` dictionary.
#[test]
fn sanitizing_hidden_layers_keeps_shading_used_by_resourceless_form() {
    use crate::sanitize::{Hidden, remove_hidden};
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300]", b"/Shared sh");
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [7 0 R] /D << /OFF [7 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Properties << /L1 7 0 R >> /Shading << /Shared 8 0 R >> /XObject << /Fm1 9 0 R >> >> >>".to_vec(),
        stream("", b"/OC /L1 BDC /Shared sh EMC /Fm1 Do"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
        b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 300 300] /Function << /FunctionType 2 /Domain [0 1] /C0 [0 1 0] /C1 [1 1 0] /N 1 >> >>".to_vec(),
        form,
    ]);
    remove_hidden(&mut doc, &[Hidden::HiddenLayers]).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let shading = res.get(b"Shading").and_then(|s| saved.resolve(s).as_dict().cloned()).unwrap_or_default();
    assert!(shading.contains(b"Shared"), "shading still painted by resource-less form was pruned: {shading:?}");
}

#[test]
fn redacting_an_xfa_field_drops_the_xfa_packet_so_its_value_cannot_survive() {
    // A static AcroForm+XFA form whose field value lives both in the widget /V and in the XFA
    // datasets packet (Designer-style /XFA array). Redacting the widget must delete the field and
    // stop the form being XFA, so neither the saved file nor a later relayout keeps the value.
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /NeedsRendering true /AcroForm 7 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> /Annots [8 0 R] >>".to_vec(),
        stream("", b"BT ET"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Fields [8 0 R] /XFA 9 0 R /PCXfaLayout << /Pages 1 /Fields 1 >> >>".to_vec(),
        b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (ssn) /V (SSN-987-65-4321) /Rect [72 200 272 220] /P 3 0 R >>".to_vec(),
        b"[(datasets) 10 0 R (template) 11 0 R]".to_vec(),
        stream(
            "",
            b"<xfa:datasets xmlns:xfa=\"http://www.xfa.org/schema/xfa-data/1.0/\"><xfa:data><ssn>SSN-987-65-4321</ssn></xfa:data></xfa:datasets>",
        ),
        stream(
            "",
            b"<template xmlns=\"http://www.xfa.org/schema/xfa-template/3.3/\"><subform name=\"form1\"><field name=\"ssn\"/></subform></template>",
        ),
    ];
    let mut doc = pdf(objs);
    assert_eq!(pdfcraft_forms::fields(&doc).len(), 1, "the XFA-bound field is present before");
    mark(&mut doc, 0, &[[72.0, 200.0, 272.0, 220.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert!(r.fields >= 1 && r.xfa_removed, "{r:?}");

    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(15).any(|w| w == b"SSN-987-65-4321"), "the redacted value survived in the datasets packet");

    let saved = Document::open(Arc::new(bytes)).unwrap();
    let cat = saved.get(saved.root().unwrap()).as_dict().cloned().unwrap();
    let acro = saved.resolve(cat.get(b"AcroForm").unwrap()).as_dict().cloned().unwrap();
    assert!(acro.get(b"XFA").is_none(), "/XFA is gone from the saved AcroForm");
    assert!(acro.get(b"PCXfaLayout").is_none(), "the cached layout mark is cleared");
    assert!(cat.get(b"NeedsRendering").is_none(), "/NeedsRendering is cleared");
}

#[test]
fn replies_to_a_redacted_comment_go_with_it() {
    // #2659: a highlight under the mark has a reply placed elsewhere, and that reply a reply of
    // its own. The replies' /IRT would keep the highlight (its comment and QuadPoints) in the file.
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Annots [5 0 R 6 0 R 7 0 R 8 0 R] >>".to_vec(),
        stream("", b"BT ET"),
        b"<< /Type /Annot /Subtype /Highlight /Rect [20 20 60 30] /QuadPoints [20 30 60 30 20 20 60 20] /Contents (HIGHLIGHT-NOTE) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [250 250 270 270] /IRT 5 0 R /Contents (FIRST-REPLY) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [250 200 270 220] /IRT 6 0 R /Contents (SECOND-REPLY) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [250 100 270 120] /Contents (UNRELATED) >>".to_vec(),
    ];
    let mut doc = pdf(objs);
    mark(&mut doc, 0, &[[10.0, 10.0, 70.0, 40.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!(r.annotations, 3, "the highlight and both replies: {r:?}");
    let p = pdfcraft_model::pages(&doc).swap_remove(0);
    assert_eq!(annots_of(&doc, &p.dict).len(), 1, "only the unrelated note stays");
    // A classic table, so the objects' strings are plain in the file.
    let bytes = write_full(&doc, &SaveOptions { object_streams: false, ..SaveOptions::default() }).unwrap();
    for gone in [&b"HIGHLIGHT-NOTE"[..], b"FIRST-REPLY", b"SECOND-REPLY"] {
        assert!(!bytes.windows(gone.len()).any(|w| w == gone), "{} survived the save", String::from_utf8_lossy(gone));
    }
    assert!(bytes.windows(9).any(|w| w == b"UNRELATED"));
}

/// The replies listed before the annotations they answer, deepest first, and a pop-up on a
/// reply: one pass in `/Annots` order would keep them, the repeated passes don't (review of
/// #2697).
#[test]
fn replies_listed_before_their_parent_and_their_pop_ups_go_too() {
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Annots [7 0 R 9 0 R 6 0 R 5 0 R 8 0 R] >>".to_vec(),
        stream("", b"BT ET"),
        b"<< /Type /Annot /Subtype /Highlight /Rect [20 20 60 30] /QuadPoints [20 30 60 30 20 20 60 20] /Contents (HIGHLIGHT-NOTE) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [250 250 270 270] /IRT 5 0 R /Contents (FIRST-REPLY) /Popup 9 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [250 200 270 220] /IRT 6 0 R /Contents (SECOND-REPLY) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [250 100 270 120] /Contents (UNRELATED) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Popup /Rect [200 150 290 190] /Parent 6 0 R >>".to_vec(),
    ];
    let mut doc = pdf(objs);
    mark(&mut doc, 0, &[[10.0, 10.0, 70.0, 40.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!(r.annotations, 3, "the highlight and both replies: {r:?}");
    let p = pdfcraft_model::pages(&doc).swap_remove(0);
    let left = annots_of(&doc, &p.dict);
    assert_eq!(left, vec![Object::Ref(ObjRef::new(8, 0))], "only the unrelated note stays, the reply's pop-up goes too");
}

#[test]
fn comments_links_and_fields_under_a_mark_go() {
    let mut doc = one_page(b"", "", vec![]);
    // A comment under the mark, a link elsewhere, and a text field under the mark.
    let square = Shape::Rectangle { rect: [20.0, 20.0, 40.0, 40.0] };
    add_annotation(
        &mut doc,
        &NewAnnotation { page: 0, style: Style::default_for(&square), shape: square, contents: "x".into(), author: "a".into() },
        &Meta::default(),
    )
    .unwrap();
    let link = Shape::Rectangle { rect: [200.0, 200.0, 220.0, 220.0] };
    add_annotation(
        &mut doc,
        &NewAnnotation { page: 0, style: Style::default_for(&link), shape: link, contents: "keep".into(), author: "a".into() },
        &Meta::default(),
    )
    .unwrap();
    pdfcraft_forms::add_field(&mut doc, 0, [10.0, 50.0, 100.0, 70.0], &pdfcraft_forms::NewField::Text { multiline: false }, Some("ssn")).unwrap();
    mark(&mut doc, 0, &[[0.0, 0.0, 120.0, 80.0]], "REDACTED");
    let r = apply(&mut doc, None).unwrap();
    assert_eq!((r.annotations, r.fields), (1, 1), "{r:?}");
    assert!(pdfcraft_forms::fields(&doc).is_empty());
    let p = pdfcraft_model::pages(&doc).swap_remove(0);
    assert_eq!(annots_of(&doc, &p.dict).len(), 1, "only the far rectangle stays");
    let c = content(&doc, 0);
    assert!(c.contains("(REDACTED) Tj"), "overlay text: {c}");
}

#[test]
fn nothing_to_apply_and_clearing_marks() {
    let mut doc = one_page(b"BT /F1 10 Tf 10 100 Td (AB) Tj ET", "", vec![]);
    assert_eq!(apply(&mut doc, None), Err(RedactError::NothingToApply));
    mark(&mut doc, 0, &[[0.0, 0.0, 50.0, 50.0]], "");
    assert_eq!(marks(&doc).len(), 1);
    assert_eq!(clear_marks(&mut doc, None), Ok(1));
    assert!(marks(&doc).is_empty());
    assert!(content(&doc, 0).contains("(AB) Tj"));
}

#[test]
fn unreadable_content_fails_closed() {
    let mut doc = one_page(b"", "", vec![]);
    let page = pdfcraft_model::pages(&doc)[0].obj;
    let bad = doc.add(Object::Stream(Stream::from_raw(
        {
            let mut d = Dict::new();
            d.set(b"Filter".to_vec(), Object::name("DCTDecode"));
            d
        },
        b"garbage".to_vec(),
    )));
    doc.update_dict(page, |d| d.set(b"Contents".to_vec(), Object::Ref(bad))).unwrap();
    mark(&mut doc, 0, &[[0.0, 0.0, 50.0, 50.0]], "");
    assert_eq!(apply(&mut doc, None), Err(RedactError::Unreadable(1)));
}

/// A document with something in every hidden-information category.
fn hidden_fixture() -> Document {
    let content = b"BT /F1 10 Tf 10 100 Td (Visible) Tj 3 Tr (Hidden) Tj 0 Tr ET BT /F1 10 Tf 500 500 Td (Offpage) Tj ET /OC /L1 BDC BT /F1 10 Tf 10 50 Td (Layer) Tj ET EMC";
    let objs: Vec<Vec<u8>> = vec![
        // 1 catalog
        b"<< /Type /Catalog /Pages 2 0 R /Metadata 7 0 R /Names << /EmbeddedFiles << /Names [(a.txt) 8 0 R] >> /JavaScript << /Names [(init) 9 0 R] >> >> /OpenAction 9 0 R /Outlines 10 0 R /PageMode /UseOutlines /PieceInfo << /App << /Private 1 >> >> /OCProperties << /OCGs [13 0 R 14 0 R] /D << /OFF [13 0 R] /Order [13 0 R 14 0 R] >> >> /AcroForm << /Fields [17 0 R] >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        // 3 page
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /Properties << /L1 13 0 R >> >> /Annots [15 0 R 16 0 R 17 0 R 18 0 R 19 0 R] /PieceInfo << /App << /Private 2 >> >> /AA << /O 9 0 R >> >>".to_vec(),
        stream("", content),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        stream("/Type /Metadata /Subtype /XML", b"<x:xmpmeta/>"),
        b"<< /Type /Filespec /F (a.txt) /EF << /F 20 0 R >> >>".to_vec(),
        b"<< /S /JavaScript /JS (app.alert(1)) >>".to_vec(),
        b"<< /Type /Outlines /First 11 0 R /Last 12 0 R /Count 2 >>".to_vec(),
        b"<< /Title (One) /Parent 10 0 R /Next 12 0 R >>".to_vec(),
        b"<< /Title (Two) /Parent 10 0 R /Prev 11 0 R >>".to_vec(),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
        b"<< /Type /OCG /Name (Shown layer) >>".to_vec(),
        // 15 comment + 16 its pop-up, 17 widget, 18 link, 19 attachment
        b"<< /Type /Annot /Subtype /Square /Rect [10 10 50 50] /C [1 0 0] /Popup 16 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Popup /Rect [60 10 160 60] /Parent 15 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /V (Ada) /Rect [10 200 150 220] /A 9 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Link /Rect [10 230 50 240] /A << /S /URI /URI (https://example.org) >> >>".to_vec(),
        b"<< /Type /Annot /Subtype /FileAttachment /Rect [200 10 210 20] /FS 8 0 R >>".to_vec(),
        stream("", b"attached"),
    ];
    let mut doc = pdf(objs);
    let info = doc.add(Object::Dict({
        let mut d = Dict::new();
        d.set(b"Title".to_vec(), pdfcraft_cos::PdfString::text("Secret plan"));
        d.set(b"Author".to_vec(), pdfcraft_cos::PdfString::text("Ada"));
        d
    }));
    doc.trailer_mut().set(b"Info".to_vec(), Object::Ref(info));
    doc
}

#[test]
fn hidden_information_is_counted_and_removed() {
    use crate::sanitize::{Hidden, remove_hidden, sanitize, scan};
    let mut doc = hidden_fixture();
    let counts: std::collections::HashMap<Hidden, usize> = scan(&doc).into_iter().collect();
    assert_eq!(counts[&Hidden::Metadata], 3, "two Info entries and the XMP stream");
    assert_eq!(counts[&Hidden::Attachments], 2, "the embedded file and the attachment annotation");
    assert_eq!(counts[&Hidden::Comments], 1);
    assert_eq!(counts[&Hidden::FormFields], 1);
    assert_eq!(counts[&Hidden::HiddenText], 6 + 7, "Hidden (render mode 3) and Offpage (off the page)");
    assert_eq!(counts[&Hidden::HiddenLayers], 2, "one off layer and its block");
    assert_eq!(counts[&Hidden::Bookmarks], 2);
    assert_eq!(counts[&Hidden::LinksActionsScripts], 5, "link, open action, page actions, widget action, document script");
    assert_eq!(counts[&Hidden::PrivateData], 2);

    // Only hidden text first.
    let done = remove_hidden(&mut doc, &[Hidden::HiddenText]).unwrap();
    assert_eq!(done, [(Hidden::HiddenText, 13)]);
    let c = content(&doc, 0);
    assert!(c.contains("(Visible)") && !c.contains("Hidden") && !c.contains("Offpage") && c.contains("(Layer)"), "{c}");
    assert!(doc.full_save_required());

    // Then everything.
    let done = sanitize(&mut doc).unwrap();
    assert!(done.iter().all(|(h, _)| *h != Hidden::HiddenText));
    let c = content(&doc, 0);
    assert!(!c.contains("Layer") && c.contains("(Visible)"), "{c}");
    let doc = reopen(&doc);
    let after: Vec<(Hidden, usize)> = scan(&doc).into_iter().filter(|(_, n)| *n > 0).collect();
    // A full save writes a fresh /Info with the modification date only.
    assert!(after.iter().all(|(h, _)| *h == Hidden::Metadata), "{after:?}");
    let cat = doc.get(doc.root().unwrap()).as_dict().cloned().unwrap();
    for k in [&b"Outlines"[..], b"OpenAction", b"PieceInfo", b"AcroForm", b"Metadata"] {
        assert!(!cat.contains(k), "{}", String::from_utf8_lossy(k));
    }
    assert!(pdfcraft_forms::fields(&doc).is_empty());
    let p = pdfcraft_model::pages(&doc).swap_remove(0);
    assert!(annots_of(&doc, &p.dict).is_empty());
    let shown = doc.object_numbers().into_iter().any(|n| match &*doc.get(ObjRef::new(n, doc.generation(n))) {
        Object::Stream(s) => s.decoded().is_ok_and(|d| d.windows(5).any(|w| w == b"(Ada)")),
        _ => false,
    });
    assert!(shown, "the field's value stays visible as page content");
}

/// Issue #2447: in a tagged PDF the structure tree points at the link and the comment it tags
/// (`/OBJR`). Removing them must drop those references too, or the full rewrite keeps the
/// annotations, the URL and the comment text included, while the page no longer lists them.
#[test]
fn removed_links_and_comments_leave_the_structure_tree_and_the_saved_file() {
    use crate::sanitize::{Hidden, remove_hidden};
    let objs: Vec<Vec<u8>> = vec![
        // 1 catalog, with a structure tree
        b"<< /Type /Catalog /Pages 2 0 R /MarkInfo << /Marked true >> /StructTreeRoot 8 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        // 3 page: a tagged paragraph (MCID 0), a link and a comment, both tagged
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R 7 0 R] /StructParents 0 >>".to_vec(),
        stream("", b"/P << /MCID 0 >> BDC BT /F1 10 Tf 10 230 Td (See the site) Tj ET EMC"),
        FONT.replace("95 0 R", "13 0 R").into_bytes(),
        // 6 link, 7 comment
        b"<< /Type /Annot /Subtype /Link /Rect [10 228 80 240] /StructParent 1 /A << /S /URI /URI (https://secret.example/token=ZX81) >> >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [200 200 220 220] /StructParent 2 /Contents (COMMENTSECRETNOTE) >>".to_vec(),
        // 8 struct tree root, 9 document element, 10 paragraph, 11 link element (direct OBJR),
        // 12 annotation element (OBJR by reference, as K's only kid)
        b"<< /Type /StructTreeRoot /K 9 0 R /ParentTree << /Nums [0 [10 0 R] 1 11 0 R 2 12 0 R] >> /ParentTreeNextKey 3 >>".to_vec(),
        b"<< /Type /StructElem /S /Document /P 8 0 R /K [10 0 R 11 0 R 12 0 R] >>".to_vec(),
        b"<< /Type /StructElem /S /P /P 9 0 R /Pg 3 0 R /K 0 >>".to_vec(),
        // the link element's alternate text repeats the URL
        b"<< /Type /StructElem /S /Link /P 9 0 R /Pg 3 0 R /Alt (secret.example link) /K [<< /Type /OBJR /Obj 6 0 R /Pg 3 0 R >>] >>".to_vec(),
        b"<< /Type /StructElem /S /Annot /P 9 0 R /Pg 3 0 R /K 14 0 R >>".to_vec(),
        widths(),
        b"<< /Type /OBJR /Obj 7 0 R /Pg 3 0 R >>".to_vec(),
    ];
    let mut doc = pdf(objs);
    let done = remove_hidden(&mut doc, &[Hidden::LinksActionsScripts, Hidden::Comments]).unwrap();
    assert!(done.contains(&(Hidden::LinksActionsScripts, 1)) && done.contains(&(Hidden::Comments, 1)), "{done:?}");
    // Without object streams, whose compression would hide the strings from the search.
    let bytes = write_full(&doc, &SaveOptions { object_streams: false, ..SaveOptions::default() }).unwrap();
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    assert!(has(b"(See the site)"), "the search sees the saved objects");
    assert!(!has(b"secret.example"), "the removed link's URL survived the save");
    assert!(!has(b"COMMENTSECRETNOTE"), "the removed comment's text survived the save");
    // The tagged paragraph and its content stay; the elements lose only the references.
    let saved = Document::open(Arc::new(bytes)).unwrap();
    assert!(content(&saved, 0).contains("(See the site)"));
    let objrs = saved.object_numbers().into_iter().filter(|&n| {
        let o = saved.get(ObjRef::new(n, saved.generation(n)));
        let direct = o.as_dict().is_some_and(|d| d.name(b"Type") == Some(b"OBJR"));
        let nested = o.as_dict().and_then(|d| d.get(b"K")).is_some_and(|k| match &*saved.resolve(k) {
            Object::Array(a) => a.iter().any(|x| saved.resolve(x).as_dict().is_some_and(|d| d.name(b"Type") == Some(b"OBJR"))),
            _ => false,
        });
        direct || nested
    });
    assert_eq!(objrs.count(), 0, "no object reference to a removed annotation is left");
    let root = saved.get(saved.root().unwrap()).as_dict().cloned().unwrap();
    assert!(root.contains(b"StructTreeRoot"), "the structure tree itself stays");
}

/// #2532 review: a tagged form's widgets, flattened when form fields are removed, leave the
/// structure tree too (their field value with them), and a pop-up listed on another page than
/// its removed comment goes with it.
#[test]
fn flattened_widgets_and_far_pop_ups_leave_the_structure_tree() {
    use crate::sanitize::{Hidden, remove_hidden};
    let objs: Vec<Vec<u8>> = vec![
        // 1 catalog with a form and a structure tree
        b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] >> /StructTreeRoot 8 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 13 0 R] /Count 2 >>".to_vec(),
        // 3 page 1: a text field's widget and a comment
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R 7 0 R] /StructParents 0 >>".to_vec(),
        stream("", b"BT /F1 10 Tf 10 230 Td (Name:) Tj ET"),
        FONT.replace("95 0 R", "12 0 R").into_bytes(),
        // 6 the field and its widget, with an appearance
        b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /V (FIELDSECRETVALUE) /Rect [50 225 200 240] /StructParent 1 /AP << /N 11 0 R >> >>".to_vec(),
        // 7 comment, its pop-up (15) listed on page 2
        b"<< /Type /Annot /Subtype /Text /Rect [200 200 220 220] /Contents (note) /Popup 15 0 R >>".to_vec(),
        // 8 struct tree root, 9 document, 10 form element tagging the widget
        b"<< /Type /StructTreeRoot /K 9 0 R /ParentTree << /Nums [1 10 0 R] >> /ParentTreeNextKey 2 >>".to_vec(),
        b"<< /Type /StructElem /S /Document /P 8 0 R /K [10 0 R] >>".to_vec(),
        b"<< /Type /StructElem /S /Form /P 9 0 R /Pg 3 0 R /K [<< /Type /OBJR /Obj 6 0 R /Pg 3 0 R >>] >>".to_vec(),
        stream("/Type /XObject /Subtype /Form /BBox [0 0 150 15] /Resources << /Font << /F1 5 0 R >> >>", b"BT /F1 10 Tf 2 3 Td (FIELDSECRETVALUE) Tj ET"),
        widths(),
        // 13 page 2, listing the pop-up of page 1's comment
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Annots [15 0 R 16 0 R] >>".to_vec(),
        b"<< >>".to_vec(),
        b"<< /Type /Annot /Subtype /Popup /Rect [0 0 100 50] /Parent 7 0 R >>".to_vec(),
        // 16 an unrelated link on page 2 stays
        b"<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] >>".to_vec(),
    ];
    let mut doc = pdf(objs);
    remove_hidden(&mut doc, &[Hidden::FormFields, Hidden::Comments]).unwrap();
    let page2 = pdfcraft_model::pages(&doc)[1].dict.clone();
    let left: Vec<Object> = page2.get(b"Annots").map(|a| doc.resolve(a).as_array().map(|a| a.to_vec()).unwrap_or_default()).unwrap_or_default();
    assert_eq!(left, [Object::Ref(ObjRef::new(16, 0))], "the far pop-up went with its comment");
    let form = doc.get(ObjRef::new(10, 0)).as_dict().cloned().unwrap();
    let kids = form.get(b"K").map(|k| doc.resolve(k).as_array().map(Vec::len).unwrap_or(1));
    assert!(kids.unwrap_or(0) == 0, "the form element no longer references the flattened widget");
    let bytes = write_full(&doc, &SaveOptions { object_streams: false, ..SaveOptions::default() }).unwrap();
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let field_left = saved.object_numbers().into_iter().any(|n| {
        saved.get(ObjRef::new(n, saved.generation(n))).as_dict().is_some_and(|d| d.name(b"Subtype") == Some(b"Widget") || d.contains(b"FT"))
    });
    assert!(!field_left, "the flattened field didn't survive the save through the structure tree");
}

/// #2532 review: a structure tree larger than the walk's limit can't be searched in full, so a
/// reference the walk never reached could keep a removed annotation. Then it is an error, and
/// nothing is changed, rather than success with references left behind (removing only the tree
/// would leave an outline's `/SE` reaching them, review on #3285); under the limit only the
/// reference goes.
#[test]
fn a_structure_tree_too_large_to_walk_is_refused() {
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /MarkInfo << /Marked true >> /StructTreeRoot 5 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] >>".to_vec(),
        // 4: the removed link
        b"<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /A << /S /URI /URI (https://secret.example) >> >>".to_vec(),
        // 5 root, 6 document, 7 section, 8 link element with the OBJR
        b"<< /Type /StructTreeRoot /K 6 0 R >>".to_vec(),
        b"<< /Type /StructElem /S /Document /P 5 0 R /K [7 0 R] >>".to_vec(),
        b"<< /Type /StructElem /S /Sect /P 6 0 R /K [8 0 R] >>".to_vec(),
        b"<< /Type /StructElem /S /Link /P 7 0 R /K [<< /Type /OBJR /Obj 4 0 R >>] >>".to_vec(),
    ];
    let gone: std::collections::HashSet<ObjRef> = [ObjRef::new(4, 0)].into();
    let catalog = |doc: &Document| doc.get(doc.root().unwrap()).as_dict().cloned().unwrap();

    let mut doc = pdf(objs.clone());
    assert_eq!(crate::tags::drop_object_refs_within(&mut doc, &gone, 100).unwrap(), 1);
    assert!(catalog(&doc).contains(b"StructTreeRoot") && catalog(&doc).contains(b"MarkInfo"), "under the limit the tree stays");

    let mut doc = pdf(objs);
    assert!(matches!(crate::tags::drop_object_refs_within(&mut doc, &gone, 2), Err(RedactError::Tags)), "a tree the walk couldn't finish is refused");
    assert!(catalog(&doc).contains(b"StructTreeRoot"), "nothing changed");
}

/// #3302: an element listed only in the parent tree (not under the root's /K) still owns the
/// marked content redaction changed, so its /ActualText and /Alt, which repeat the redacted
/// words, go as they do for an element under /K.
#[test]
fn an_element_listed_only_in_the_parent_tree_loses_its_redacted_text() {
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R /MarkInfo << /Marked true >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /StructParents 0 /Resources << /Font << /F1 9 0 R >> >> >>".to_vec(),
        stream("", b"/P <</MCID 0>> BDC BT /F1 14 Tf 20 150 Td (Codename Bluefin) Tj ET EMC"),
        // The root's /K reaches only the empty document element 6; the paragraph 7 is in the
        // parent tree only.
        b"<< /Type /StructTreeRoot /K 6 0 R /ParentTree << /Nums [0 [7 0 R]] >> /ParentTreeNextKey 1 >>".to_vec(),
        b"<< /Type /StructElem /S /Document /P 5 0 R >>".to_vec(),
        b"<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K 0 /ActualText (Codename Bluefin) /Alt (Codename Bluefin) >>".to_vec(),
        b"<< /Type /StructElem /S /Note /P 6 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
    ];
    let mut doc = pdf(objs);
    mark(&mut doc, 0, &[[10.0, 140.0, 290.0, 170.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert!(r.glyphs > 0 && r.tags >= 1, "{r:?}");
    let element = doc.get(ObjRef::new(7, 0)).as_dict().cloned().unwrap();
    assert!(!element.contains(b"ActualText") && !element.contains(b"Alt"), "{element:?}");
}

/// #3302: a structure tree too large to walk in full fails closed: an error, so the redaction
/// isn't made, instead of the walk stopping and reporting success with elements never checked.
#[test]
fn a_tag_walk_cut_short_is_refused() {
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /StructParents 0 >>".to_vec(),
        b"<< >>".to_vec(),
        b"<< /Type /StructTreeRoot /K 6 0 R >>".to_vec(),
        b"<< /Type /StructElem /S /Document /P 5 0 R /K [7 0 R 8 0 R] >>".to_vec(),
        b"<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K 0 /ActualText (Codename Bluefin) >>".to_vec(),
        b"<< /Type /StructElem /S /Figure /P 6 0 R /Alt (A chart) /E (chart) >>".to_vec(),
    ];
    let page = ObjRef::new(3, 0);
    let changed: std::collections::HashSet<i64> = [0].into();
    let mut doc = pdf(objs.clone());
    assert_eq!(crate::tags::clean_within(&mut doc, page, None, &changed, &Default::default(), 100).unwrap(), 1);
    let figure = doc.get(ObjRef::new(8, 0)).as_dict().cloned().unwrap();
    assert!(figure.contains(b"Alt"), "a walk that finishes keeps an unrelated element's text");

    let mut doc = pdf(objs);
    assert!(matches!(crate::tags::clean_within(&mut doc, page, None, &changed, &Default::default(), 1), Err(RedactError::Tags)));
}

/// #2532 follow-up: an element reached only through the parent tree or the ID tree, not from
/// the root's /K, still points at a removed annotation, and the root keeps it reachable in a full
/// rewrite. Both trees are walked too, written in place or as their own objects.
#[test]
fn elements_listed_only_in_the_parent_tree_or_the_id_tree_lose_their_references() {
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /MarkInfo << /Marked true >> /StructTreeRoot 5 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] >>".to_vec(),
        // 4: the removed link; 8: the removed comment
        b"<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /A << /S /URI /URI (https://secret.example) >> >>".to_vec(),
        // 5: the root; its /K reaches only the empty document element 6. The parent tree is
        // written in place, the ID tree's kid (9) as its own object.
        b"<< /Type /StructTreeRoot /K 6 0 R /ParentTree << /Nums [0 7 0 R] >> /IDTree << /Kids [9 0 R] >> >>".to_vec(),
        b"<< /Type /StructElem /S /Document /P 5 0 R >>".to_vec(),
        // 7: a link element only the parent tree lists
        b"<< /Type /StructElem /S /Link /P 6 0 R /K << /Type /OBJR /Obj 4 0 R >> /Alt (secret.example link) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] /Contents (hushhush note) >>".to_vec(),
        b"<< /Names [(note1) 10 0 R] >>".to_vec(),
        // 10: an annotation element only the ID tree lists
        b"<< /Type /StructElem /S /Annot /P 6 0 R /ID (note1) /K [<< /Type /OBJR /Obj 8 0 R >>] >>".to_vec(),
    ];
    let gone: std::collections::HashSet<ObjRef> = [ObjRef::new(4, 0), ObjRef::new(8, 0)].into();
    let mut doc = pdf(objs);
    assert_eq!(crate::tags::drop_object_refs(&mut doc, &gone).unwrap(), 2, "both references go");
    let bytes = write_full(&doc, &SaveOptions { object_streams: false, ..SaveOptions::default() }).unwrap();
    for secret in [&b"secret.example"[..], b"hushhush"] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret), "{} survived the rewrite", String::from_utf8_lossy(secret));
    }
}

/// #3285 review: an element without its own /Pg takes its ancestor's page, also when the parent
/// tree lists it. One under /K must not be reached first through the parent tree without that
/// page, and one only the parent tree lists finds it through /P.
#[test]
fn an_element_inheriting_its_page_loses_its_redacted_text_when_the_parent_tree_lists_it() {
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R /MarkInfo << /Marked true >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /StructParents 0 /Resources << /Font << /F1 9 0 R >> >> >>".to_vec(),
        stream("", b"/P <</MCID 0>> BDC BT /F1 14 Tf 20 150 Td (Codename Bluefin) Tj ET EMC /P <</MCID 1>> BDC BT /F1 14 Tf 20 100 Td (Codename Bluefin) Tj ET EMC"),
        // The document element 6 carries the page; 7 sits under it, 8 only points at it.
        b"<< /Type /StructTreeRoot /K 6 0 R /ParentTree << /Nums [0 [7 0 R 8 0 R]] >> /ParentTreeNextKey 1 >>".to_vec(),
        b"<< /Type /StructElem /S /Document /P 5 0 R /Pg 3 0 R /K [7 0 R] >>".to_vec(),
        b"<< /Type /StructElem /S /P /P 6 0 R /K 0 /ActualText (Codename Bluefin) >>".to_vec(),
        b"<< /Type /StructElem /S /P /P 6 0 R /K 1 /Alt (Codename Bluefin) >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
    ];
    let mut doc = pdf(objs);
    mark(&mut doc, 0, &[[10.0, 90.0, 290.0, 170.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert!(r.glyphs > 0, "{r:?}");
    for n in [7, 8] {
        let element = doc.get(ObjRef::new(n, 0)).as_dict().cloned().unwrap();
        assert!(!element.contains(b"ActualText") && !element.contains(b"Alt"), "{n}: {element:?}");
    }
}

/// #3285 review: a structure element written in place, here as an ID tree value, can't be
/// edited without rewriting what holds it; when it tags a removed annotation, removing hidden
/// information is refused instead of keeping the annotation reachable in a full rewrite.
/// Direct callers discard the failed working copy to preserve the original document.
#[test]
fn an_element_written_in_place_that_tags_a_removed_annotation_is_refused() {
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /MarkInfo << /Marked true >> /StructTreeRoot 5 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Annots [4 0 R] >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] /Contents (hushhush note) >>".to_vec(),
        b"<< /Type /StructTreeRoot /K 6 0 R /IDTree << /Names [(note1) << /Type /StructElem /S /Annot /P 6 0 R /K [<< /Type /OBJR /Obj 4 0 R >>] >>] >> >>".to_vec(),
        b"<< /Type /StructElem /S /Document /P 5 0 R >>".to_vec(),
    ];
    let original = pdf(objs);
    let before = write_full(&original, &SaveOptions::default()).unwrap();
    let mut working = original.clone();
    assert!(matches!(sanitize::remove_hidden(&mut working, &[sanitize::Hidden::Comments]), Err(RedactError::Tags)));
    assert!(!working.get(ObjRef::new(3, 0)).as_dict().unwrap().contains(b"Annots"), "the failed working copy was partially changed");
    drop(working);
    assert_eq!(write_full(&original, &SaveOptions::default()).unwrap(), before, "discarding the working copy preserves the original");
}

/// Whether a full rewrite of `doc` still holds the redacted word.
fn bluefin_survives(doc: &Document) -> bool {
    let bytes = write_full(doc, &SaveOptions { object_streams: false, ..SaveOptions::default() }).unwrap();
    bytes.windows(7).any(|w| w == b"Bluefin")
}

/// #3285 review (the maintainer's probes): an element written in place in the parent tree that
/// owns the redacted text can't be changed, so applying is refused; the same element as an object
/// of its own is cleaned, and nothing of the word is left in a full rewrite.
/// Refusal does not promise rollback: direct callers discard the failed working copy.
#[test]
fn an_element_written_in_place_owning_redacted_text_is_refused() {
    let objs = |element: &str| -> Vec<Vec<u8>> {
        vec![
            b"<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R /MarkInfo << /Marked true >> >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /StructParents 0 /Resources << /Font << /F1 9 0 R >> >> >>"
                .to_vec(),
            stream("", b"/P <</MCID 0>> BDC BT /F1 14 Tf 20 150 Td (Codename Bluefin) Tj ET EMC"),
            format!("<< /Type /StructTreeRoot /K 6 0 R /ParentTree << /Nums [0 [{element}]] >> /ParentTreeNextKey 1 >>").into_bytes(),
            b"<< /Type /StructElem /S /Document /P 5 0 R >>".to_vec(),
            b"<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K 0 /ActualText (Codename Bluefin) >>".to_vec(),
            b"<< >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
        ]
    };
    let mut doc = pdf(objs("<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K 0 /ActualText (Codename Bluefin) >>"));
    mark(&mut doc, 0, &[[10.0, 140.0, 290.0, 170.0]], "");
    let before = write_full(&doc, &SaveOptions::default()).unwrap();
    let mut working = doc.clone();
    let error = apply(&mut working, None).unwrap_err();
    assert!(matches!(error, RedactError::Tags));
    assert_eq!(
        error.to_string(),
        "the document's tags can't be cleaned completely (an element written in place, or a structure tree too large or too deep to follow); the operation was refused"
    );
    assert!(!content(&working, 0).contains("Bluefin"), "the failed working copy was partially changed");
    assert!(bluefin_survives(&working), "the failed working copy still holds the word in its tags");
    drop(working);
    assert_eq!(write_full(&doc, &SaveOptions::default()).unwrap(), before, "discarding the working copy preserves the original");
    let mut doc = pdf(objs("7 0 R"));
    mark(&mut doc, 0, &[[10.0, 140.0, 290.0, 170.0]], "");
    let r = apply(&mut doc, None).unwrap();
    assert!(r.glyphs > 0 && !bluefin_survives(&doc), "{r:?}");
}

/// #3285 review: an element whose inherited page can't be found (more ancestors than the lookup
/// follows) isn't taken for one with no page: applying is refused. Within the limit the page is
/// found and the text goes.
#[test]
fn an_element_whose_inherited_page_is_out_of_reach_is_refused() {
    let objs = |depth: u32| -> Vec<Vec<u8>> {
        let mut objs: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R /MarkInfo << /Marked true >> >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /StructParents 0 /Resources << /Font << /F1 9 0 R >> >> >>"
                .to_vec(),
            stream("", b"/P <</MCID 0>> BDC BT /F1 14 Tf 20 150 Td (Codename Bluefin) Tj ET EMC"),
            b"<< /Type /StructTreeRoot /K 6 0 R /ParentTree << /Nums [0 [7 0 R]] >> /ParentTreeNextKey 1 >>".to_vec(),
            b"<< /Type /StructElem /S /Document /P 5 0 R /Pg 3 0 R >>".to_vec(),
            format!("<< /Type /StructElem /S /P /P {} 0 R /K 0 /ActualText (Codename Bluefin) >>", 10 + depth - 1).into_bytes(),
            b"<< >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
        ];
        for i in 0..depth {
            let parent = if i == 0 { 6 } else { 10 + i - 1 };
            objs.push(format!("<< /Type /StructElem /S /Div /P {parent} 0 R >>").into_bytes());
        }
        objs
    };
    let mut doc = pdf(objs(300));
    mark(&mut doc, 0, &[[10.0, 140.0, 290.0, 170.0]], "");
    assert!(matches!(apply(&mut doc, None), Err(RedactError::Tags)));
    let mut doc = pdf(objs(100));
    mark(&mut doc, 0, &[[10.0, 140.0, 290.0, 170.0]], "");
    apply(&mut doc, None).unwrap();
    assert!(!bluefin_survives(&doc));
}

/// Issue #1325: removing comments keeps the annotations that are not comments: the multimedia
/// and print-production ones (Watermark, PrinterMark, TrapNet, Screen, Movie, RichMedia, 3D).
#[test]
fn removing_comments_keeps_annotations_that_are_not_comments() {
    use crate::sanitize::{Hidden, remove_hidden, scan};
    let kept = ["Link", "Watermark", "PrinterMark", "TrapNet", "Screen", "Movie", "RichMedia", "3D"];
    let annots: Vec<String> = (0..=kept.len()).map(|i| format!("{} 0 R", i + 4)).collect();
    let mut objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << >> /Annots [{}] >>", annots.join(" ")).into_bytes(),
        b"<< /Type /Annot /Subtype /Square /Rect [10 10 50 50] >>".to_vec(),
    ];
    objs.extend(kept.iter().map(|s| format!("<< /Type /Annot /Subtype /{s} /Rect [60 60 90 90] >>").into_bytes()));
    let mut doc = pdf(objs);
    let counts: std::collections::HashMap<Hidden, usize> = scan(&doc).into_iter().collect();
    assert_eq!(counts[&Hidden::Comments], 1, "only the Square");
    assert_eq!(remove_hidden(&mut doc, &[Hidden::Comments]).unwrap(), [(Hidden::Comments, 1)]);
    let doc = reopen(&doc);
    let p = pdfcraft_model::pages(&doc).swap_remove(0);
    let left: Vec<String> = annots_of(&doc, &p.dict)
        .iter()
        .filter_map(|a| doc.resolve(a).as_dict().and_then(|d| d.name(b"Subtype")).map(|s| String::from_utf8_lossy(s).into_owned()))
        .collect();
    assert_eq!(left, kept);
}

#[test]
fn overlay_text_takes_its_font_size_colour_alignment_and_repeats() {
    let mut doc = one_page(b"BT /F1 12 Tf 20 250 Td (Secret salary figures) Tj ET", "", Vec::new());
    let look = pdfcraft_annot::OverlayLook { font: pdfcraft_annot::OverlayFont::Courier, size: 8.0, color: [0.0, 0.0, 1.0], align: 0, repeat: true };
    let shape = Shape::Redact { quads: vec![rect_quad([10.0, 200.0, 290.0, 270.0])], overlay: "REDACTED".into(), look };
    let style = Style::default_for(&shape);
    add_annotation(&mut doc, &NewAnnotation { page: 0, shape, style, contents: String::new(), author: "T".into() }, &Meta::default()).unwrap();
    // Written as Acrobat writes it.
    let m = &marks(&doc)[0];
    assert_eq!(m.look, look, "the look round-trips through /DA, /Q and /Repeat");
    apply(&mut doc, None).unwrap();
    let doc = reopen(&doc);
    let c = content(&doc, 0);
    assert!(c.contains("0 0 1 rg /PCCour 8 Tf"), "{c}");
    // 70 pt high at 8 pt × 1.2 leading: several lines, each the word repeated.
    assert!(c.matches(" Tm (REDACTED REDACTED").count() >= 5, "{c}");
    assert!(c.contains("1 0 0 1 11 "), "left aligned at the area's edge: {c}");
    let p = &pdfcraft_model::pages(&doc)[0];
    let fonts = p
        .dict
        .get(b"Resources")
        .and_then(|r| doc.resolve(r).as_dict().cloned())
        .and_then(|r| r.get(b"Font").and_then(|f| doc.resolve(f).as_dict().cloned()))
        .unwrap();
    assert!(fonts.contains(b"PCCour") && !fonts.contains(b"PCTimes"));
}

fn repeated_overlay_document(width: f64, height: f64, repeat: bool) -> Document {
    pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 800] /Contents 4 0 R /Annots [5 0 R] >>".to_vec(),
        stream("", b"0 0 20 20 re f"),
        format!("<< /Type /Annot /Subtype /Redact /Rect [0 0 {width} {height}] /IC [0 0 0] /OverlayText (X) /DA (/Helv 2 Tf) /Repeat {repeat} >>")
            .into_bytes(),
    ])
}

#[test]
fn oversized_repeated_overlay_is_refused_before_changing_the_document() {
    // About 11 MiB of generated content before the fix; a bounded reproduction, not an OOM test.
    let mut doc = repeated_overlay_document(16000.0, 1600.0, true);
    let before = write_full(&doc, &SaveOptions::default()).unwrap();
    assert_eq!(apply(&mut doc, None), Err(RedactError::OverlayLimit));
    assert_eq!(write_full(&doc, &SaveOptions::default()).unwrap(), before);
    assert_eq!(marks(&doc).len(), 1);
    let mut single = repeated_overlay_document(16000.0, 1600.0, false);
    apply(&mut single, None).unwrap();
    assert_eq!(content(&reopen(&single), 0).matches("(X) Tj").count(), 1);
}

#[test]
fn overlay_budget_is_shared_by_pages_and_respects_the_page_selection() {
    let mut doc = repeated_overlay_document(8000.0, 800.0, true);
    let page = (*doc.get(ObjRef::new(3, 0))).clone();
    let mut kids = vec![Object::Ref(ObjRef::new(3, 0))];
    for _ in 0..2 {
        let mut page = page.as_dict().unwrap().clone();
        let annotation = doc.add((*doc.get(ObjRef::new(5, 0))).clone());
        page.set(b"Annots".to_vec(), Object::Array(vec![Object::Ref(annotation)]));
        kids.push(Object::Ref(doc.add(Object::Dict(page))));
    }
    doc.update_dict(ObjRef::new(2, 0), |d| {
        d.set(b"Kids".to_vec(), Object::Array(kids));
        d.set(b"Count".to_vec(), Object::Int(3));
    })
    .unwrap();
    let before = write_full(&doc, &SaveOptions::default()).unwrap();
    // Each appearance fits on its own; their sum exceeds the operation's budget.
    assert_eq!(apply(&mut doc, None), Err(RedactError::OverlayLimit));
    assert_eq!(write_full(&doc, &SaveOptions::default()).unwrap(), before);
    assert_eq!(marks(&doc).len(), 3);
    apply(&mut doc, Some(&[1])).unwrap();
    assert_eq!(marks(&doc).iter().map(|m| m.page).collect::<Vec<_>>(), [0, 2]);
}

#[test]
fn grouped_marks_keep_overlay_order_and_ignore_duplicate_page_selections() {
    let mut doc = repeated_overlay_document(60.0, 30.0, false);
    let page = doc.get(ObjRef::new(3, 0)).as_dict().unwrap().clone();
    let original_mark = (*doc.get(ObjRef::new(5, 0))).clone();
    let mut kids = vec![Object::Ref(ObjRef::new(3, 0))];
    for _ in 0..2 {
        let mut copy = page.clone();
        let mark = doc.add(original_mark.clone());
        copy.set(b"Annots".to_vec(), Object::Array(vec![Object::Ref(mark)]));
        kids.push(Object::Ref(doc.add(Object::Dict(copy))));
    }
    doc.update_dict(ObjRef::new(2, 0), |d| {
        d.set(b"Kids".to_vec(), Object::Array(kids));
        d.set(b"Count".to_vec(), Object::Int(3));
    })
    .unwrap();
    let mut second = original_mark.as_dict().unwrap().clone();
    second.set(b"OverlayText".to_vec(), Object::String(pdfcraft_cos::PdfString::literal(b"Y".to_vec())));
    let second = doc.add(Object::Dict(second));
    doc.update_dict(ObjRef::new(3, 0), |d| {
        d.set(b"Annots".to_vec(), Object::Array(vec![Object::Ref(ObjRef::new(5, 0)), Object::Ref(second)]));
    })
    .unwrap();
    let untouched = content(&doc, 1);
    let report = apply(&mut doc, Some(&[2, 0, 2])).unwrap();
    assert_eq!((report.pages, report.marks), (2, 3));
    let saved = reopen(&doc);
    assert_eq!(marks(&saved).iter().map(|m| m.page).collect::<Vec<_>>(), [1]);
    assert_eq!(content(&saved, 1), untouched);
    let first = content(&saved, 0);
    assert!(first.find("(X) Tj").unwrap() < first.find("(Y) Tj").unwrap());
    assert_eq!(content(&saved, 2).matches("(X) Tj").count(), 1);
}

#[test]
fn overlay_extreme_counts_and_invalid_geometry_are_refused_without_large_allocations() {
    let doc = repeated_overlay_document(20.0, 10.0, true);
    let original = marks(&doc).remove(0);
    for rect in [[0.0, 0.0, 1e100, 10.0], [0.0, 0.0, 20.0, 1e100], [-f64::MAX, 0.0, f64::MAX, 10.0], [0.0, 0.0, f64::NAN, 10.0]] {
        let mut mark = original.clone();
        mark.rects = vec![rect];
        let mut remaining = overlay::MAX_BYTES;
        assert_eq!(overlay::content(&[&mark], &mut remaining), Err(RedactError::OverlayLimit));
    }
}

#[test]
fn repeated_overlay_keeps_its_exact_appearance_and_counts_escaped_bytes() {
    let doc = repeated_overlay_document(20.0, 10.0, true);
    let mut mark = marks(&doc).remove(0);
    let expected = b"q 0 0 0 rg\n0 0 20 10 re f\nQ\nq 0 0 20 10 re W n BT 1 0 0 rg /PCHelv 2 Tf 1 0 0 1 1.773 7.9 Tm (X X X X X X X X X) Tj 1 0 0 1 1.773 5.5 Tm (X X X X X X X X X) Tj 1 0 0 1 1.773 3.1 Tm (X X X X X X X X X) Tj 1 0 0 1 1.773 0.7 Tm (X X X X X X X X X) Tj ET Q\n";
    let mut remaining = expected.len();
    assert_eq!(overlay::content(&[&mark], &mut remaining).unwrap(), expected);
    assert_eq!(remaining, 0);
    mark.overlay = "é(\\)".into();
    let mut remaining = overlay::MAX_BYTES;
    let encoded = overlay::content(&[&mark], &mut remaining).unwrap();
    let escaped = b"\xe9\\(\\\\\\)";
    assert!(encoded.windows(escaped.len()).any(|w| w == escaped));
    assert_eq!(overlay::MAX_BYTES - remaining, encoded.len());
    let mut too_small = encoded.len() - 1;
    assert_eq!(overlay::content(&[&mark], &mut too_small), Err(RedactError::OverlayLimit));
}

#[test]
#[ignore = "manual overlay timing probe"]
fn repeated_overlay_timing_probe() {
    use std::hash::{Hash, Hasher};
    for (w, h) in [(20.0, 10.0), (2000.0, 200.0), (4000.0, 400.0), (8000.0, 800.0)] {
        let doc = repeated_overlay_document(w, h, true);
        let marks = marks(&doc);
        let refs: Vec<_> = marks.iter().collect();
        let start = std::time::Instant::now();
        let mut bytes = Vec::new();
        for _ in 0..20 {
            let mut remaining = overlay::MAX_BYTES;
            bytes = std::hint::black_box(overlay::content(std::hint::black_box(&refs), &mut remaining).unwrap());
        }
        let elapsed = start.elapsed().as_secs_f64() * 1000.0 / 20.0;
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hash);
        println!("{w}x{h}: bytes={} hash={} ms={elapsed:.3}", bytes.len(), hash.finish());
    }
}

/// Overlay text the standard fonts can't draw: refused when it is marked, and for a mark another
/// program made, refused when it is applied, before anything is redacted, rather than burnt into
/// the page as `?`.
#[test]
fn overlay_text_the_standard_fonts_cannot_draw_is_refused() {
    let mut doc = one_page(b"BT /F1 12 Tf 20 250 Td (Secret salary figures) Tj ET", "", Vec::new());
    let look = pdfcraft_annot::OverlayLook::default();
    let mark = |overlay: &str| Shape::Redact { quads: vec![rect_quad([10.0, 200.0, 290.0, 270.0])], overlay: overlay.into(), look };
    let add = |doc: &mut Document, shape: Shape| {
        let style = Style::default_for(&shape);
        add_annotation(doc, &NewAnnotation { page: 0, shape, style, contents: String::new(), author: "T".into() }, &Meta::default())
    };
    let err = add(&mut doc, mark("机密")).unwrap_err().to_string();
    assert!(err.contains("\"机\" (U+673A)") && err.contains("overlay text"), "{err}");
    assert!(marks(&doc).is_empty());
    // A mark whose overlay text was written by another program.
    add(&mut doc, mark("REDACTED")).unwrap();
    let obj = marks(&doc)[0].obj;
    doc.update_dict(obj, |d| d.set(b"OverlayText".to_vec(), pdfcraft_cos::PdfString::text("机密"))).unwrap();
    let before = content(&doc, 0);
    let err = apply(&mut doc, None).unwrap_err();
    assert!(
        matches!(&err, RedactError::Undrawable(m) if m.contains("page 1") && m.contains("U+673A") && m.contains("nothing was redacted")),
        "{err:?}"
    );
    assert_eq!(content(&doc, 0), before, "nothing was redacted");
    assert_eq!(marks(&doc).len(), 1, "the mark is still there");
    // Cleared, it applies.
    doc.update_dict(obj, |d| d.set(b"OverlayText".to_vec(), pdfcraft_cos::PdfString::text(""))).unwrap();
    apply(&mut doc, None).unwrap();
    assert!(!content(&reopen(&doc), 0).contains("Secret"));
}

#[test]
fn redaction_codes_join_in_set_order_and_reject_strangers() {
    use crate::codes::{CODE_SETS, CodeSet};
    let foia = CodeSet::from_id("foia").unwrap();
    assert_eq!(foia.overlay(&["(b)(6)", "(b)(1)(A)", "(b)(6)"]), Ok("(b)(1)(A), (b)(6)".into()));
    assert_eq!(foia.overlay(&[]), Ok(String::new()));
    assert_eq!(foia.overlay(&["(b)(6)", "(k)(1)"]), Err("(k)(1)"));
    let privacy = CodeSet::from_id("privacy-act").unwrap();
    assert_eq!(privacy.overlay(&["(k)(7)", "(d)(5)"]), Ok("(d)(5), (k)(7)".into()));
    assert_eq!(CodeSet::from_id("gdpr"), None);
    assert!(CODE_SETS.iter().all(|s| !s.codes.is_empty() && s.codes.iter().all(|c| !c.is_empty())));
}

#[test]
fn tags_lose_what_redaction_removed() {
    let content = b"/P <</MCID 0>> BDC BT /F1 10 Tf 10 200 Td (SECRET) Tj ET EMC /P <</MCID 1>> BDC BT /F1 10 Tf 10 100 Td (Public) Tj ET EMC";
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 7 0 R /MarkInfo << /Marked true >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /StructParents 0 /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
        stream("", content),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /StructTreeRoot /K 8 0 R >>".to_vec(),
        b"<< /S /Document /P 7 0 R /K [9 0 R 10 0 R] >>".to_vec(),
        b"<< /S /P /P 8 0 R /Pg 3 0 R /ActualText (SECRET) /Alt (the secret) /K 0 >>".to_vec(),
        b"<< /S /P /P 8 0 R /Pg 3 0 R /ActualText (Public) /K 1 >>".to_vec(),
    ]);
    mark(&mut doc, 0, &[[5.0, 195.0, 60.0, 212.0]], "");
    let report = apply(&mut doc, None).unwrap();
    assert_eq!(report.tags, 1);
    let secret = doc.get(pdfcraft_cos::ObjRef::new(9, 0)).as_dict().cloned().unwrap();
    assert!(secret.get(b"ActualText").is_none() && secret.get(b"Alt").is_none());
    assert!(secret.get(b"K").is_none(), "its marked content is empty now");
    let public = doc.get(pdfcraft_cos::ObjRef::new(10, 0)).as_dict().cloned().unwrap();
    assert_eq!(public.get(b"K").and_then(Object::as_int), Some(1));
    assert!(public.get(b"ActualText").is_some(), "untouched content keeps its tags");
}

fn assert_no_secret(doc: &Document, secret: &[u8]) {
    let saved = reopen(doc);
    for (r, object) in saved.scan_objects() {
        let mut bytes = Vec::new();
        pdfcraft_cos::serialize(&object, &mut bytes);
        assert!(!bytes.windows(secret.len()).any(|w| w == secret), "secret remains in object {r:?}");
        if let Object::Stream(s) = &*object {
            let data = s.decoded().unwrap();
            assert!(!data.windows(secret.len()).any(|w| w == secret), "secret remains in stream {r:?}");
        }
    }
}

#[test]
fn named_mcids_and_indirect_content_references_lose_descriptions() {
    let mut doc = one_page(
        b"/P /P0 BDC BT /F1 10 Tf 10 200 Td (SECRET) Tj ET EMC /P <</MCID 1>> BDC BT /F1 10 Tf 10 100 Td (Public) Tj ET EMC",
        "/Properties << /P0 7 0 R >>",
        vec![
            b"<< /MCID 0 >>".to_vec(),
            b"<< /Type /StructTreeRoot /K 9 0 R >>".to_vec(),
            b"<< /S /Document /P 8 0 R /K [10 0 R 11 0 R] >>".to_vec(),
            b"<< /S /P /P 9 0 R /Pg 3 0 R /ActualText (LEAK_TAG) /K 12 0 R >>".to_vec(),
            b"<< /S /P /P 9 0 R /Pg 3 0 R /ActualText (Public) /K 1 >>".to_vec(),
            b"<< /Type /MCR /Pg 3 0 R /MCID 0 >>".to_vec(),
        ],
    );
    doc.update_dict(doc.root().unwrap(), |d| d.set(b"StructTreeRoot".to_vec(), Object::Ref(ObjRef::new(8, 0)))).unwrap();
    mark(&mut doc, 0, &[[5.0, 195.0, 60.0, 212.0]], "");
    assert_eq!(apply(&mut doc, None).unwrap().tags, 1);
    assert_no_secret(&doc, b"LEAK_");
    assert!(!doc.get(ObjRef::new(10, 0)).as_dict().unwrap().contains(b"K"));
    assert_eq!(doc.get(ObjRef::new(11, 0)).as_dict().unwrap().get(b"ActualText").unwrap().as_string().unwrap().to_text(), "Public");
}

#[test]
fn form_tags_are_cleaned_and_surviving_references_point_at_the_copy() {
    let mut doc = one_page(
        b"/Fm Do",
        "/XObject << /Fm 7 0 R >>",
        vec![
            stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 300 300] /StructParents 0 /Resources << /Font << /F1 5 0 R >> /Properties << /P0 << /MCID 0 >> >> >>",
                b"/P /P0 BDC BT /F1 10 Tf 10 200 Td (SECRET) Tj ET EMC /P <</MCID 1>> BDC BT /F1 10 Tf 10 100 Td (Public) Tj ET EMC",
            ),
            b"<< /Type /StructTreeRoot /K 9 0 R /ParentTree 14 0 R >>".to_vec(),
            b"<< /S /Document /P 8 0 R /K [10 0 R 11 0 R] >>".to_vec(),
            b"<< /S /P /P 9 0 R /Pg 3 0 R /ActualText (LEAK_FORM_TAG) /K 12 0 R >>".to_vec(),
            b"<< /S /P /P 9 0 R /Pg 3 0 R /ActualText (Public) /K 13 0 R >>".to_vec(),
            b"<< /Type /MCR /Pg 3 0 R /Stm 7 0 R /MCID 0 >>".to_vec(),
            b"<< /Type /MCR /Pg 3 0 R /Stm 7 0 R /StmOwn 7 0 R /MCID 1 >>".to_vec(),
            b"<< /Nums [0 [10 0 R 11 0 R]] >>".to_vec(),
        ],
    );
    doc.update_dict(doc.root().unwrap(), |d| d.set(b"StructTreeRoot".to_vec(), Object::Ref(ObjRef::new(8, 0)))).unwrap();
    mark(&mut doc, 0, &[[5.0, 195.0, 60.0, 212.0]], "");
    apply(&mut doc, None).unwrap();
    assert_no_secret(&doc, b"LEAK_");
    assert_no_secret(&doc, b"SECRET");
    assert!(!doc.get(ObjRef::new(10, 0)).as_dict().unwrap().contains(b"K"));
    let reference = doc.get(ObjRef::new(13, 0)).as_dict().unwrap().get(b"Stm").unwrap().as_ref().unwrap();
    assert_ne!(reference, ObjRef::new(7, 0));
    assert_eq!(doc.get(ObjRef::new(13, 0)).as_dict().unwrap().get(b"StmOwn").unwrap().as_ref(), Some(reference));
    let Object::Stream(s) = &*doc.get(reference) else { panic!() };
    assert!(String::from_utf8(s.decoded().unwrap()).unwrap().contains("Public"));
    assert!(doc.get(ObjRef::new(11, 0)).as_dict().unwrap().contains(b"ActualText"));
}

#[test]
fn inherited_resources_do_not_keep_the_original_form() {
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300]", b"BT /F1 10 Tf 10 200 Td (LEAK_INHERITED) Tj ET");
    let mut doc = one_page(b"/Fm Do", "/XObject << /Fm 7 0 R >>", vec![form]);
    let resources = doc.get(ObjRef::new(3, 0)).as_dict().unwrap().get(b"Resources").unwrap().clone();
    doc.update_dict(ObjRef::new(2, 0), |d| d.set(b"Resources".to_vec(), resources)).unwrap();
    doc.update_dict(ObjRef::new(3, 0), |d| {
        d.remove(b"Resources");
    })
    .unwrap();
    mark(&mut doc, 0, &[[0.0, 190.0, 300.0, 220.0]], "");
    apply(&mut doc, None).unwrap();
    assert_no_secret(&doc, b"LEAK_");
    assert!(!doc.get(ObjRef::new(2, 0)).as_dict().unwrap().contains(b"Resources"));
}

#[test]
fn unselected_pages_keep_inherited_forms() {
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300]", b"BT /F1 10 Tf 10 200 Td (SECRET) Tj ET");
    let mut doc = one_page(b"/Fm Do", "/XObject << /Fm 7 0 R >>", vec![form]);
    let mut page = doc.get(ObjRef::new(3, 0)).as_dict().unwrap().clone();
    let resources = page.remove(b"Resources").unwrap();
    let second = doc.add(Object::Dict(page));
    doc.update_dict(ObjRef::new(2, 0), |d| {
        d.set(b"Resources".to_vec(), resources);
        d.set(b"Kids".to_vec(), Object::Array(vec![Object::Ref(ObjRef::new(3, 0)), Object::Ref(second)]));
        d.set(b"Count".to_vec(), Object::Int(2));
    })
    .unwrap();
    doc.update_dict(ObjRef::new(3, 0), |d| {
        d.remove(b"Resources");
    })
    .unwrap();
    mark(&mut doc, 0, &[[0.0, 190.0, 300.0, 220.0]], "");
    apply(&mut doc, Some(&[0])).unwrap();
    let mut saved = reopen(&doc);
    assert_eq!(under(&mut saved, 0, &[[0.0, 190.0, 300.0, 220.0]]), 0);
    assert_eq!(under(&mut saved, 1, &[[0.0, 190.0, 300.0, 220.0]]), 6);
}

#[test]
fn unredacted_pages_keep_shared_pattern_and_shading_resources() {
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /Resources << /Pattern << /P1 7 0 R >> /Shading << /Sh1 8 0 R >> >> >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 6 0 R >>".to_vec(),
        stream("", b"/Pattern cs /P1 scn 0 0 300 300 re f /Sh1 sh"),
        stream("", b"/Pattern cs /P1 scn 0 0 300 300 re f /Sh1 sh"),
        b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >> >>".to_vec(),
        b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 300 300] /Function << /FunctionType 2 /Domain [0 1] /C0 [0 1 0] /C1 [1 1 0] /N 1 >> >>".to_vec(),
    ]);
    mark(&mut doc, 0, &[[0.0, 0.0, 300.0, 300.0]], "");
    apply(&mut doc, Some(&[0])).unwrap();
    let saved = reopen(&doc);
    let page2 = &pdfcraft_model::pages(&saved)[1];
    let resources = saved.resolve(page2.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    assert!(saved.resolve(resources.get(b"Pattern").unwrap()).as_dict().unwrap().contains(b"P1"));
    assert!(saved.resolve(resources.get(b"Shading").unwrap()).as_dict().unwrap().contains(b"Sh1"));
    let content = content(&saved, 1);
    assert!(content.contains("/P1 scn"), "{content}");
    assert!(content.contains("/Sh1 sh"), "{content}");
}

/// A page tree of `n` pages that all draw form /Fm and inherit a direct `/Resources` from the root.
fn inheriting_pages(n: usize) -> (Document, Vec<ObjRef>) {
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 300 300]", b"BT /F1 10 Tf 10 200 Td (SECRET) Tj ET");
    let mut doc = one_page(b"/Fm Do", "/XObject << /Fm 7 0 R >>", vec![form]);
    let mut page = doc.get(ObjRef::new(3, 0)).as_dict().unwrap().clone();
    let resources = page.remove(b"Resources").unwrap();
    doc.set(ObjRef::new(3, 0), Object::Dict(page.clone()));
    let mut kids = vec![ObjRef::new(3, 0)];
    kids.extend((1..n).map(|_| doc.add(Object::Dict(page.clone()))));
    doc.update_dict(ObjRef::new(2, 0), |d| {
        d.set(b"Resources".to_vec(), resources);
        d.set(b"Kids".to_vec(), Object::Array(kids.iter().map(|r| Object::Ref(*r)).collect()));
        d.set(b"Count".to_vec(), Object::Int(n as i64));
    })
    .unwrap();
    let saved = reopen(&doc);
    (saved, kids)
}

#[test]
fn redacting_one_page_leaves_the_other_pages_untouched() {
    let (mut doc, kids) = inheriting_pages(50);
    mark(&mut doc, 0, &[[0.0, 190.0, 300.0, 220.0]], "");
    let before = doc.modified_objects();
    apply(&mut doc, Some(&[0])).unwrap();
    let changed: Vec<u32> = doc.modified_objects().into_iter().filter(|n| !before.contains(n)).collect();
    for kid in &kids[1..] {
        assert!(!changed.contains(&kid.num), "unredacted page {kid:?} was rewritten");
    }
    // The page, its new content and resources, the cleaned form, the parent and one shared
    // resources object: not one object per page.
    assert!(changed.len() < 10, "{changed:?}");
    // The parent keeps the resources the other pages draw with, through a single shared object.
    let parent = doc.get(ObjRef::new(2, 0)).as_dict().unwrap().clone();
    assert!(parent.get(b"Resources").and_then(Object::as_ref).is_some());
    let mut saved = reopen(&doc);
    assert_eq!(under(&mut saved, 0, &[[0.0, 190.0, 300.0, 220.0]]), 0);
    assert_eq!(under(&mut saved, 49, &[[0.0, 190.0, 300.0, 220.0]]), 6);
}

#[test]
fn redacting_every_inheriting_page_retires_the_parent_resources() {
    let (mut doc, kids) = inheriting_pages(20);
    for page in 0..kids.len() {
        mark(&mut doc, page, &[[0.0, 190.0, 300.0, 220.0]], "");
    }
    apply(&mut doc, None).unwrap();
    assert!(!doc.get(ObjRef::new(2, 0)).as_dict().unwrap().contains(b"Resources"));
    assert_no_secret(&doc, b"SECRET");
    let mut saved = reopen(&doc);
    for page in 0..kids.len() {
        assert!(pdfcraft_model::pages(&saved)[page].dict.contains(b"Resources"));
        assert_eq!(under(&mut saved, page, &[[0.0, 190.0, 300.0, 220.0]]), 0);
    }
}

#[test]
fn replacement_text_and_property_resources_do_not_survive_redaction() {
    let mut doc = one_page(
        b"/Span /P0 BDC /Span <</ActualText (LEAK_INLINE)>> BDC BT /F1 10 Tf 10 200 Td (SECRET)",
        "/Properties << /P0 7 0 R >>",
        vec![
            b"<< /MCID 0 /ActualText (LEAK_PROPERTY) /Alt (LEAK_ALT) /E (LEAK_EXPANSION) >>".to_vec(),
            stream("", b"Tj ET EMC EMC /Span <</ActualText (Public point)>> DP BT /F1 10 Tf 10 100 Td (Public) Tj ET"),
        ],
    );
    doc.update_dict(ObjRef::new(3, 0), |d| {
        d.set(b"Contents".to_vec(), Object::Array(vec![Object::Ref(ObjRef::new(4, 0)), Object::Ref(ObjRef::new(8, 0))]));
    })
    .unwrap();
    mark(&mut doc, 0, &[[5.0, 195.0, 60.0, 212.0]], "");
    apply(&mut doc, None).unwrap();
    assert_no_secret(&doc, b"LEAK_");
    let saved = reopen(&doc);
    assert!(content(&saved, 0).contains("Public"));
    let p = pdfcraft_model::pages(&saved).swap_remove(0);
    assert!(!saved.resolve(p.dict.get(b"Resources").unwrap()).as_dict().unwrap().contains(b"Properties"));
}

#[test]
fn inherited_form_properties_lose_replacement_text() {
    let mut doc = one_page(
        b"/Fm Do",
        "/XObject << /Fm 7 0 R >> /Properties << /P0 8 0 R >>",
        vec![
            stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 300 300]",
                b"/Span /P0 BDC BT /F1 10 Tf 10 200 Td (SECRET) Tj ET EMC BT /F1 10 Tf 10 100 Td (Public) Tj ET",
            ),
            b"<< /ActualText (LEAK_FORM_PROPERTY) >>".to_vec(),
        ],
    );
    mark(&mut doc, 0, &[[5.0, 195.0, 60.0, 212.0]], "");
    apply(&mut doc, None).unwrap();
    assert_no_secret(&doc, b"LEAK_");
    assert_no_secret(&doc, b"SECRET");
    let mut saved = reopen(&doc);
    assert_eq!(under(&mut saved, 0, &[[0.0, 90.0, 100.0, 110.0]]), 6);
}

#[test]
fn properties_used_by_unmodified_inheriting_forms_stay() {
    let mut doc = one_page(
        b"BT /F1 10 Tf 10 200 Td (SECRET) Tj ET /Fm Do",
        "/XObject << /Fm 7 0 R >> /Properties << /P0 8 0 R >>",
        vec![stream("/Type /XObject /Subtype /Form /BBox [0 0 10 10]", b"/Span /P0 BDC 0 0 10 10 re f EMC"), b"<< /ActualText (Public) >>".to_vec()],
    );
    mark(&mut doc, 0, &[[5.0, 195.0, 60.0, 212.0]], "");
    apply(&mut doc, None).unwrap();
    let saved = reopen(&doc);
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let resources = saved.resolve(page.dict.get(b"Resources").unwrap());
    let properties = saved.resolve(resources.as_dict().unwrap().get(b"Properties").unwrap());
    let property = saved.resolve(properties.as_dict().unwrap().get(b"P0").unwrap());
    assert_eq!(property.as_dict().unwrap().get(b"ActualText").unwrap().as_string().unwrap().to_text(), "Public");
}

#[test]
fn untouched_replacement_descriptions_survive_redaction_and_hidden_text_cleanup() {
    for hidden in [false, true] {
        let mode = if hidden { 3 } else { 0 };
        let data = format!(
            "/Span <</ActualText (LEAK_REMOVED)>> BDC BT /F1 10 Tf {mode} Tr 10 200 Td (SECRET) Tj ET EMC \
             /Span /Public BDC BT /F1 10 Tf 0 Tr 10 100 Td (Public) Tj ET EMC"
        );
        let mut doc = one_page(
            data.as_bytes(),
            "/Properties << /Public 7 0 R >>",
            vec![b"<< /ActualText (PUBLIC_ACTUAL) /Alt (PUBLIC_ALT) /E (PUBLIC_EXPANSION) /T (PUBLIC_TITLE) >>".to_vec()],
        );
        if hidden {
            sanitize::remove_hidden(&mut doc, &[sanitize::Hidden::HiddenText]).unwrap();
        } else {
            mark(&mut doc, 0, &[[5.0, 195.0, 60.0, 212.0]], "");
            apply(&mut doc, None).unwrap();
        }
        assert_no_secret(&doc, b"LEAK_");
        assert_no_secret(&doc, b"SECRET");
        let saved = reopen(&doc);
        let page = pdfcraft_model::pages(&saved).swap_remove(0);
        let resources = saved.resolve(page.dict.get(b"Resources").unwrap());
        let properties = saved.resolve(resources.as_dict().unwrap().get(b"Properties").unwrap());
        let property = saved.resolve(properties.as_dict().unwrap().get(b"Public").unwrap());
        let dict = property.as_dict().unwrap();
        for key in [&b"ActualText"[..], b"Alt", b"E", b"T"] {
            assert!(dict.contains(key), "surviving description removed: {key:?}, hidden={hidden}");
        }
    }
}

#[test]
fn a_hostile_icc_component_count_is_refused_not_multiplied_into_a_crash() {
    // /N comes from the file. 2^60 × 8 bpc × width 2 overflows the row size; a negative /N wrapped
    // to a huge usize. Either way the half-covered image can't be cleared, so it is removed whole.
    for n in ["1152921504606846976", "-1", "2"] {
        let img = stream("/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace [/ICCBased 8 0 R] /BitsPerComponent 8", [255, 255]);
        let icc = stream(&format!("/N {n}"), b"");
        let mut doc = one_page(b"q 20 0 0 10 100 100 cm /Im Do Q", "/XObject << /Im 7 0 R >>", vec![img, icc]);
        mark(&mut doc, 0, &[[95.0, 95.0, 110.0, 115.0]], "");
        let r = apply(&mut doc, None).unwrap();
        assert_eq!((r.images_removed, r.images_cleared), (1, 0), "/N {n}: {r:?}");
        assert!(!content(&doc, 0).contains("/Im Do"), "/N {n}");
    }
}

/// Already-clear samples under a mark must still rewrite when `/PieceInfo` or `/AF` would otherwise
/// survive (Security r4849128898); document-level `remove_hidden` does not strip XObject private data.
#[test]
fn already_clear_image_under_mark_still_drops_pieceinfo_and_af() {
    let samples = vec![0u8; 16];
    let mut doc = one_page(
        b"q 8 0 0 10 10 10 cm /Im Do Q",
        "/XObject << /Im 7 0 R >>",
        vec![
            stream(
                "/Type /XObject /Subtype /Image /Width 8 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /PieceInfo << /App << /Private (LEAK_IMG_PIECEINFO) >> >> /AF [8 0 R]",
                samples,
            ),
            // Associated file payload referenced from the image /AF array.
            stream("/Type /EmbeddedFile", b"LEAK_IMG_AF_BYTES!!"),
        ],
    );
    mark(&mut doc, 0, &[[10.0, 15.0, 18.0, 20.0]], "");
    assert!(under(&mut doc, 0, &[[10.0, 15.0, 18.0, 20.0]]) >= 1, "verify must count PieceInfo/AF as residue");
    let report = apply(&mut doc, None).unwrap();
    assert!(report.images_cleared >= 1, "expected rewrite despite zero sample changes: {report:?}");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"LEAK_IMG_PIECEINFO".len()).any(|w| w == b"LEAK_IMG_PIECEINFO"), "image PieceInfo survived zero-change skip");
    assert!(!bytes.windows(b"LEAK_IMG_AF_BYTES!!".len()).any(|w| w == b"LEAK_IMG_AF_BYTES!!"), "image AF payload survived zero-change skip");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let xo = res.get(b"XObject").and_then(|x| saved.resolve(x).as_dict().cloned()).unwrap_or_default();
    for (_, v) in xo.iter() {
        let Some(r) = v.as_ref() else { continue };
        let Object::Stream(s) = &*saved.get(r) else { continue };
        if s.dict.name(b"Subtype") == Some(b"Image") {
            assert!(!s.dict.contains(b"PieceInfo"), "rewritten image kept /PieceInfo");
            assert!(!s.dict.contains(b"AF"), "rewritten image kept /AF");
        }
    }
}

/// Form rewrite that only changes content must still drop leftover `/PieceInfo` / `/AF` on the
/// replacement stream dict (Security r4849128898).
#[test]
fn rewritten_form_drops_pieceinfo_and_af() {
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /PieceInfo << /App << /Private (LEAK_FORM_PIECE) >> >> /AF [8 0 R]",
        b"BT /F1 10 Tf 10 50 Td (SECRETFORMTEXT!) Tj ET",
    );
    let mut doc = one_page(b"/Fm1 Do", "/XObject << /Fm1 7 0 R >>", vec![form, stream("/Type /EmbeddedFile", b"LEAK_FORM_AF_FILE!")]);
    mark(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETFORMTEXT!".len()).any(|w| w == b"SECRETFORMTEXT!"), "form text survived");
    assert!(!bytes.windows(b"LEAK_FORM_PIECE".len()).any(|w| w == b"LEAK_FORM_PIECE"), "form PieceInfo survived rewrite");
    assert!(!bytes.windows(b"LEAK_FORM_AF_FILE!".len()).any(|w| w == b"LEAK_FORM_AF_FILE!"), "form AF payload survived rewrite");
}

/// Mark hits the form BBox but no operators change (empty stream): still force rewrite to drop
/// `/PieceInfo` / `/AF` (Security r4849252043). Content-change-only strip is not enough.
#[test]
fn form_pieceinfo_stripped_when_mark_hits_bbox_but_content_unchanged() {
    // Empty form: BBox under the mark, no operators to rewrite.
    let form =
        stream("/Type /XObject /Subtype /Form /BBox [0 0 100 100] /PieceInfo << /App << /Private (LEAK_FORM_SKIP_PIECE) >> >> /AF [8 0 R]", b"");
    let mut doc = one_page(b"/Fm1 Do", "/XObject << /Fm1 7 0 R >>", vec![form, stream("/Type /EmbeddedFile", b"LEAK_FORM_SKIP_AF!!")]);
    mark(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]], "");
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]]) >= 1, "verify must count form PieceInfo/AF as residue when BBox is under a mark");
    let report = apply(&mut doc, None).unwrap();
    assert!(report.forms_rewritten >= 1, "expected force-rewrite for private extras: {report:?}");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"LEAK_FORM_SKIP_PIECE".len()).any(|w| w == b"LEAK_FORM_SKIP_PIECE"), "form PieceInfo survived content-unchanged skip");
    assert!(!bytes.windows(b"LEAK_FORM_SKIP_AF!!".len()).any(|w| w == b"LEAK_FORM_SKIP_AF!!"), "form AF payload survived content-unchanged skip");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let xo = res.get(b"XObject").and_then(|x| saved.resolve(x).as_dict().cloned()).unwrap_or_default();
    for (_, v) in xo.iter() {
        let Some(r) = v.as_ref() else { continue };
        let Object::Stream(s) = &*saved.get(r) else { continue };
        if s.dict.name(b"Subtype") == Some(b"Form") {
            assert!(!s.dict.contains(b"PieceInfo"), "rewritten form kept /PieceInfo");
            assert!(!s.dict.contains(b"AF"), "rewritten form kept /AF");
        }
    }
}

/// Sanitize HiddenText/HiddenLayers must not treat form `/PieceInfo` as residue or strip it
/// (Bugbot r4849311926): `everywhere()` content passes use empty mark rects.
#[test]
fn sanitize_hidden_passes_do_not_strip_form_pieceinfo() {
    use crate::sanitize::{Hidden, remove_hidden, scan};
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /PieceInfo << /App << /Private (KEEP_FORM_SANITIZE_PIECE) >> >> /AF [8 0 R]",
        b"BT /F1 10 Tf 10 50 Td (VisibleFormText) Tj ET",
    );
    let mut doc = one_page(
        b"/Fm1 Do BT /F1 10 Tf 10 200 Td (Visible) Tj ET",
        "/XObject << /Fm1 7 0 R >>",
        vec![form, stream("/Type /EmbeddedFile", b"KEEP_FORM_SANITIZE_AF")],
    );
    let counts: std::collections::HashMap<Hidden, usize> = scan(&doc).into_iter().collect();
    assert_eq!(counts.get(&Hidden::HiddenText).copied().unwrap_or(0), 0, "PieceInfo must not inflate HiddenText scan: {counts:?}");
    assert_eq!(counts.get(&Hidden::HiddenLayers).copied().unwrap_or(0), 0, "PieceInfo must not inflate HiddenLayers scan: {counts:?}");
    // Nothing selected to remove is fine — the bug was false residue / silent strip.
    match remove_hidden(&mut doc, &[Hidden::HiddenText, Hidden::HiddenLayers]) {
        Ok(_) | Err(RedactError::NothingToApply) => {}
        Err(e) => panic!("unexpected sanitize error: {e:?}"),
    }
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(
        bytes.windows(b"KEEP_FORM_SANITIZE_PIECE".len()).any(|w| w == b"KEEP_FORM_SANITIZE_PIECE"),
        "sanitize HiddenText/Layers stripped form PieceInfo"
    );
    assert!(
        bytes.windows(b"KEEP_FORM_SANITIZE_AF".len()).any(|w| w == b"KEEP_FORM_SANITIZE_AF"),
        "sanitize HiddenText/Layers stripped form AF payload"
    );
}

/// Tiling pattern under a mark with private extras but no cell-operator residue must still
/// count verify residue (Bugbot r4849311933).
#[test]
fn tiling_pattern_private_extras_count_verify_residue() {
    // Empty tiling cell under the mark; PieceInfo would otherwise skip Verify residue.
    let pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /PieceInfo << /App << /Private (LEAK_TILE_PIECEINFO) >> >>",
        b"",
    );
    let mut doc = one_page(b"/Pattern cs /P1 scn 0 0 100 100 re f", "/Pattern << /P1 7 0 R >>", vec![pat]);
    mark(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]], "");
    assert!(under(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]]) >= 1, "verify must count tiling PieceInfo as residue under a mark");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"LEAK_TILE_PIECEINFO".len()).any(|w| w == b"LEAK_TILE_PIECEINFO"), "tiling PieceInfo survived under-mark rewrite");
}

/// Soft keep for replacement-less names must not spare hard `doom_pattern_entry` cases: a Type 2
/// shading pattern stays unlinked even when surviving content outside the mark still paints it
/// (Bugbot r4849129770). Soft-keep-all would leave the secret samples linked.
#[test]
fn hard_doomed_type2_pattern_unlinked_despite_soft_keep_path() {
    let func = stream("/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [1] /BitsPerSample 8", b"SECRETHARDTYPE2");
    // Under the mark (dooms Type 2) and outside it (still paints /P1 — soft keep would retain).
    let mut doc = one_page(
        b"/Pattern cs /P1 scn 0 0 100 100 re f q 1 0 0 1 200 200 cm /Pattern cs /P1 scn 0 0 80 80 re f Q",
        "/Pattern << /P1 7 0 R >>",
        vec![b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 1] /Function 8 0 R >> >>".to_vec(), func],
    );
    mark(&mut doc, 0, &[[0.0, 0.0, 100.0, 100.0]], "");
    apply(&mut doc, None).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"SECRETHARDTYPE2".len()).any(|w| w == b"SECRETHARDTYPE2"), "hard-doomed Type 2 stayed linked via soft keep");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    assert!(res.get(b"Pattern").is_none_or(|p| saved.resolve(p).as_dict().is_none_or(|d| !d.contains(b"P1"))));
}

/// Soft candidates must carry ownership: mixed fill/stroke same-name maps commit both objects, and
/// form-local candidates are committed on the form (not discarded via `.map(|_| ())`)
/// (Bugbot r4849129782).
#[test]
fn candidate_pattern_dooms_commit_form_local_and_keep_fill_stroke_ownership() {
    use crate::sanitize::{Hidden, remove_hidden};
    let page_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETCANDFILL!!) Tj ET",
    );
    let form_pat = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] /XStep 100 /YStep 50 /Resources << /Font << /F1 5 0 R >> >>",
        b"BT /F1 10 Tf 10 10 Td (SECRETCANDSTROKE) Tj ET",
    );
    // Child paints inherited fill + stroke only under a hidden OC (soft candidates, both channels).
    let inner = stream("/Type /XObject /Subtype /Form /BBox [0 0 100 100]", b"/OC /L1 BDC 0 0 100 100 re B EMC");
    // Outer keeps page fill /P1, selects local stroke /P1, then Dos the child.
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /Pattern << /P1 10 0 R >> /XObject << /FmInner 9 0 R >> /Properties << /L1 7 0 R >> >>",
        b"/Pattern CS /P1 SCN /FmInner Do",
    );
    let mut doc = pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [7 0 R] /D << /OFF [7 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /Pattern << /P1 8 0 R >> /XObject << /FmOuter 11 0 R >> >> >>".to_vec(),
        stream("", b"/Pattern cs /P1 scn /FmOuter Do"),
        FONT.replace("95 0 R", "6 0 R").into_bytes(),
        widths(),
        b"<< /Type /OCG /Name (Secret layer) >>".to_vec(),
        page_pat,
        inner,
        form_pat,
        outer,
    ]);
    remove_hidden(&mut doc, &[Hidden::HiddenLayers]).unwrap();
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(
        !bytes.windows(b"SECRETCANDFILL!!".len()).any(|w| w == b"SECRETCANDFILL!!"),
        "inherited fill soft candidate survived (name-only dedupe or missing page commit)"
    );
    assert!(
        !bytes.windows(b"SECRETCANDSTROKE".len()).any(|w| w == b"SECRETCANDSTROKE"),
        "form-local stroke soft candidate survived (form install discarded removed list)"
    );
}

/// Already-clear samples under a mark must still rewrite when `/Metadata` or `/OPI` would otherwise
/// survive (`changed == 0` is not "nothing to do"); the replacement must not copy those keys.
#[test]
fn already_clear_image_under_mark_still_drops_metadata_and_opi() {
    let samples = vec![0u8; 16];
    let mut doc = one_page(
        b"q 8 0 0 10 10 10 cm /Im Do Q",
        "/XObject << /Im 7 0 R >>",
        vec![
            stream(
                "/Type /XObject /Subtype /Image /Width 8 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Metadata 8 0 R /OPI << /2.0 << /F (LEAK_OPI_PATH.eps) >> >>",
                samples,
            ),
            stream("/Type /Metadata /Subtype /XML", b"<x:xmpmeta>LEAK_IMG_XMP_GPS</x:xmpmeta>"),
        ],
    );
    mark(&mut doc, 0, &[[10.0, 15.0, 18.0, 20.0]], "");
    assert!(under(&mut doc, 0, &[[10.0, 15.0, 18.0, 20.0]]) >= 1, "verify must count Metadata/OPI as residue");
    let report = apply(&mut doc, None).unwrap();
    assert!(report.images_cleared >= 1, "expected rewrite despite zero sample changes: {report:?}");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"LEAK_IMG_XMP_GPS".len()).any(|w| w == b"LEAK_IMG_XMP_GPS"), "image Metadata XMP survived zero-change skip");
    assert!(!bytes.windows(b"LEAK_OPI_PATH.eps".len()).any(|w| w == b"LEAK_OPI_PATH.eps"), "image OPI path survived zero-change skip");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let xo = res.get(b"XObject").and_then(|x| saved.resolve(x).as_dict().cloned()).unwrap_or_default();
    for (_, v) in xo.iter() {
        let Some(r) = v.as_ref() else { continue };
        let Object::Stream(s) = &*saved.get(r) else { continue };
        if s.dict.name(b"Subtype") == Some(b"Image") {
            assert!(!s.dict.contains(b"Metadata"), "rewritten image kept /Metadata");
            assert!(!s.dict.contains(b"OPI"), "rewritten image kept /OPI");
        }
    }
}

/// Samples under a mark that are already clear-bits must still rewrite when `/Alternates` or
/// trailing decoded payload would otherwise survive (`changed == 0` is not "nothing to do").
#[test]
fn already_clear_image_under_mark_still_drops_alternates_and_trailing() {
    // 8×2 DeviceGray: 16 sample bytes already zero under the mark, plus trailing secret payload.
    let mut samples = vec![0u8; 16];
    samples.extend(b"LEAK_TRAIL_PAYLOAD");
    let mut doc = one_page(
        b"q 8 0 0 10 10 10 cm /Im Do Q",
        "/XObject << /Im 7 0 R >>",
        vec![
            stream(
                "/Type /XObject /Subtype /Image /Width 8 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Alternates [<< /Image 8 0 R >>]",
                samples,
            ),
            stream("/Type /XObject /Subtype /Image /Width 8 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", b"LEAK_ALT_CLEAR"),
        ],
    );
    // Partial coverage of the image (top half in page space for this cm).
    mark(&mut doc, 0, &[[10.0, 15.0, 18.0, 20.0]], "");
    assert!(under(&mut doc, 0, &[[10.0, 15.0, 18.0, 20.0]]) >= 1, "verify must count Alternates/trailing as residue");
    let report = apply(&mut doc, None).unwrap();
    assert!(report.images_cleared >= 1, "expected rewrite despite zero sample changes: {report:?}");
    let bytes = write_full(&doc, &SaveOptions::default()).unwrap();
    assert!(!bytes.windows(b"LEAK_ALT_CLEAR".len()).any(|w| w == b"LEAK_ALT_CLEAR"), "Alternates image survived zero-change skip");
    assert!(!bytes.windows(b"LEAK_TRAIL_PAYLOAD".len()).any(|w| w == b"LEAK_TRAIL_PAYLOAD"), "trailing payload survived zero-change skip");
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let res = saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().cloned().unwrap();
    let xo = res.get(b"XObject").and_then(|x| saved.resolve(x).as_dict().cloned()).unwrap_or_default();
    // Rewritten image (fresh name) must not keep /Alternates.
    for (_, v) in xo.iter() {
        let Some(r) = v.as_ref() else { continue };
        let Object::Stream(s) = &*saved.get(r) else { continue };
        if s.dict.name(b"Subtype") == Some(b"Image") {
            assert!(!s.dict.contains(b"Alternates"), "rewritten image kept /Alternates");
            let decoded = s.decoded().unwrap_or_default();
            assert_eq!(decoded.len(), 16, "trailing payload not truncated: len={}", decoded.len());
        }
    }
}

#[test]
fn image_alternatives_and_masks_cannot_keep_redacted_pixels() {
    for extra in ["/Alternates [<< /Image 8 0 R >>]", "/SMask 8 0 R", "/Mask 8 0 R", "/Mask [0 0]"] {
        let mut doc = one_page(
            b"q 0 0 300 300 re W n 8 0 0 10 10 10 cm /Im Do Q",
            "/XObject << /Im 7 0 R >>",
            vec![
                stream(
                    &format!("/Type /XObject /Subtype /Image /Width 8 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 {extra}"),
                    b"LEAK_TOPPUBLIC__",
                ),
                stream("/Type /XObject /Subtype /Image /Width 8 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", b"LEAK_ALT"),
            ],
        );
        mark(&mut doc, 0, &[[10.0, 15.0, 18.0, 20.0]], "");
        let report = apply(&mut doc, None).unwrap();
        assert_no_secret(&doc, b"LEAK_");
        assert_eq!((report.images_cleared, report.images_removed), if extra.starts_with("/Alternates") { (1, 0) } else { (0, 1) });
    }
}

#[test]
fn masks_and_alternates_outside_redaction_stay() {
    let mut doc = one_page(
        b"q 8 0 0 10 10 10 cm /Im Do Q",
        "/XObject << /Im 7 0 R >>",
        vec![
            stream(
                "/Type /XObject /Subtype /Image /Width 8 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /SMask 8 0 R /Alternates [<< /Image 8 0 R >>]",
                b"PUBLIC_TOPBOTTOM",
            ),
            stream("/Type /XObject /Subtype /Image /Width 8 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", b"PUBLIC__"),
        ],
    );
    mark(&mut doc, 0, &[[100.0, 100.0, 120.0, 120.0]], "");
    let report = apply(&mut doc, None).unwrap();
    assert_eq!((report.images_removed, report.images_cleared), (0, 0));
    let saved = reopen(&doc);
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    let resources = saved.resolve(page.dict.get(b"Resources").unwrap());
    let xobjects = saved.resolve(resources.as_dict().unwrap().get(b"XObject").unwrap());
    let image = saved.resolve(xobjects.as_dict().unwrap().get(b"Im").unwrap());
    let Object::Stream(image) = &*image else { panic!() };
    assert!(image.dict.contains(b"SMask") && image.dict.contains(b"Alternates"));
    assert_eq!(image.decoded().unwrap(), b"PUBLIC_TOPBOTTOM");
}

#[test]
fn stream_boundary_comment_stays_inert_after_unrelated_redaction() {
    for tail in [b"BT /F1 10 Tf 10 200 Td (HIDDEN) Tj ET".as_slice(), b"BT /F1 10 Tf 10 200 Td (HIDDEN) Tj ET\nBT /F1 10 Tf 10 250 Td (LIVE) Tj ET"] {
        let mut doc = one_page(b"BT /F1 10 Tf 10 100 Td (REMOVE) Tj ET % note", "", vec![]);
        let hidden = doc.add(Object::Stream(Stream::from_raw(Dict::new(), tail.to_vec())));
        let page = pdfcraft_model::pages(&doc)[0].obj;
        doc.update_dict(page, |d| d.set(b"Contents".to_vec(), Object::Array(vec![Object::Ref(ObjRef::new(4, 0)), Object::Ref(hidden)]))).unwrap();
        mark(&mut doc, 0, &[[9.0, 95.0, 50.0, 110.0]], "");
        assert_eq!(apply(&mut doc, None).unwrap().glyphs, 6);
        let reopened = reopen(&doc);
        let page = &pdfcraft_model::pages(&reopened)[0];
        let (_, data) = page_streams(&reopened, &page.dict, 0).unwrap();
        // Independent of Pieces::join: the renderer concatenates streams with spaces.
        let ops = pdfcraft_content::parse(&data.join(&b' ')).ops;
        assert!(!ops.iter().any(|o| o.operands.iter().any(|v| v.as_string().is_some_and(|s| s.bytes == b"HIDDEN"))), "hidden text became executable");
        let live = ops.iter().any(|o| o.operands.iter().any(|v| v.as_string().is_some_and(|s| s.bytes == b"LIVE")));
        assert_eq!(live, tail.contains(&b'\n'));
    }
}

#[test]
fn rewriting_a_piece_keeps_its_leading_comment_terminator() {
    for eol in [b"\n".as_slice(), b"\r", b"\r\n"] {
        let mut doc = one_page(b"q Q % note", "", vec![]);
        let mut tail = eol.to_vec();
        tail.extend(b"BT /F1 10 Tf 10 100 Td (REMOVE) Tj ET BT /F1 10 Tf 10 200 Td (KEEP) Tj ET");
        let second = doc.add(Object::Stream(Stream::from_raw(Dict::new(), tail)));
        let page = pdfcraft_model::pages(&doc)[0].obj;
        doc.update_dict(page, |d| d.set(b"Contents".to_vec(), Object::Array(vec![Object::Ref(ObjRef::new(4, 0)), Object::Ref(second)]))).unwrap();
        mark(&mut doc, 0, &[[9.0, 95.0, 50.0, 110.0]], "");
        assert_eq!(apply(&mut doc, None).unwrap().glyphs, 6);
        let p = &pdfcraft_model::pages(&doc)[0];
        let (_, data) = page_streams(&doc, &p.dict, 0).unwrap();
        let ops = pdfcraft_content::parse(&data.join(&b' ')).ops;
        assert_eq!(ops.iter().filter(|o| o.is("BT")).count(), 2, "leading EOL lost; first live operator swallowed");
        assert!(ops.iter().any(|o| o.operands.iter().any(|v| v.as_string().is_some_and(|s| s.bytes == b"KEEP"))));
    }
}

#[test]
fn named_hidden_text_descriptions_are_removed_from_saved_bytes() {
    let mut doc = one_page(
        b"/Span /P0 BDC BT /F1 10 Tf 3 Tr 10 200 Td (SECRET) Tj ET EMC",
        "/Properties << /P0 7 0 R >>",
        vec![b"<< /ActualText (LEAK_ACTUAL) /Alt (LEAK_ALT) /E (LEAK_EXPANSION) /T (LEAK_TITLE) >>".to_vec()],
    );
    sanitize::remove_hidden(&mut doc, &[sanitize::Hidden::HiddenText]).unwrap();
    assert_no_secret(&doc, b"SECRET");
    assert_no_secret(&doc, b"LEAK_");
    let saved = reopen(&doc);
    let page = pdfcraft_model::pages(&saved).swap_remove(0);
    assert!(!saved.resolve(page.dict.get(b"Resources").unwrap()).as_dict().unwrap().contains(b"Properties"));
}

#[test]
fn unused_descriptions_in_shared_or_inherited_resources_are_retired() {
    for hidden in [false, true] {
        for inherited in [false, true] {
            let mode = if hidden { 3 } else { 0 };
            let data = format!("/Span /P0 BDC BT /F1 10 Tf {mode} Tr 10 200 Td (SECRET) Tj ET EMC /Fm Do");
            let mut doc = one_page(
                data.as_bytes(),
                "/Properties << /P0 7 0 R /Public 8 0 R >> /XObject << /Fm 9 0 R >>",
                vec![
                    b"<< /ActualText (LEAK_ACTUAL) /Alt (LEAK_ALT) /E (LEAK_EXPANSION) /T (LEAK_TITLE) >>".to_vec(),
                    b"<< /ActualText (PUBLIC_ACTUAL) /Alt (PUBLIC_ALT) /E (PUBLIC_EXPANSION) /T (PUBLIC_TITLE) >>".to_vec(),
                    stream("/Type /XObject /Subtype /Form /BBox [0 0 100 120]", b"/Span /Public BDC BT /F1 10 Tf 0 Tr 10 100 Td (Public) Tj ET EMC"),
                ],
            );
            let first = doc.get(ObjRef::new(3, 0)).as_dict().unwrap().clone();
            let resources = doc.add(first.get(b"Resources").unwrap().clone());
            let second_content = doc.add(Object::Stream(Stream::from_raw(Dict::new(), b"/Fm Do".to_vec())));
            let mut second = first;
            second.set(b"Contents".to_vec(), Object::Ref(second_content));
            if inherited {
                second.remove(b"Resources");
            } else {
                second.set(b"Resources".to_vec(), Object::Ref(resources));
            }
            let second = doc.add(Object::Dict(second));
            doc.update_dict(ObjRef::new(3, 0), |d| {
                if inherited {
                    d.remove(b"Resources");
                } else {
                    d.set(b"Resources".to_vec(), Object::Ref(resources));
                }
            })
            .unwrap();
            doc.update_dict(ObjRef::new(2, 0), |d| {
                d.set(b"Kids".to_vec(), Object::Array(vec![Object::Ref(ObjRef::new(3, 0)), Object::Ref(second)]));
                d.set(b"Count".to_vec(), Object::Int(2));
                if inherited {
                    d.set(b"Resources".to_vec(), Object::Ref(resources));
                }
            })
            .unwrap();
            if hidden {
                sanitize::remove_hidden(&mut doc, &[sanitize::Hidden::HiddenText]).unwrap();
            } else {
                mark(&mut doc, 0, &[[5.0, 195.0, 60.0, 212.0]], "");
                apply(&mut doc, Some(&[0])).unwrap();
            }
            assert_no_secret(&doc, b"LEAK_");
            assert_no_secret(&doc, b"SECRET");
            let mut saved = reopen(&doc);
            for page_index in 0..2 {
                assert_eq!(under(&mut saved, page_index, &[[0.0, 90.0, 100.0, 110.0]]), 6);
                let page = pdfcraft_model::pages(&saved).swap_remove(page_index);
                let resources = saved.resolve(page.dict.get(b"Resources").unwrap());
                let properties = saved.resolve(resources.as_dict().unwrap().get(b"Properties").unwrap());
                assert!(!properties.as_dict().unwrap().contains(b"P0"));
                let property = saved.resolve(properties.as_dict().unwrap().get(b"Public").unwrap());
                for key in [&b"ActualText"[..], b"Alt", b"E", b"T"] {
                    assert!(property.as_dict().unwrap().contains(key), "shared form lost {key:?}: hidden={hidden}, inherited={inherited}");
                }
            }
        }
    }
}

mod property_retirement;
