//! pdfcraft-ocr — Scan & OCR ▸ Recognize text (L4).
//!
//! Recognition runs the ocrs engine (MIT/Apache-2.0) with its pre-trained models (CC-BY-SA-4.0,
//! fetched by `cargo xtask models`; see ATTRIBUTION.toml). The caller renders a page to pixels;
//! [`Ocr::recognize`] / [`Ocr::recognize_in`] finds the words in them, and [`text_layer`] turns
//! words placed in user space into page content: invisible text (rendering mode 3) over each word,
//! so the page becomes a searchable image (Acrobat's "Searchable Image (Exact)": the image is left
//! untouched).
//!
//! English uses the ocrs recognition model (Latin alphabet without accents). Accented European
//! languages use the Apache-2.0 PP-OCRv5 Latin recogniser on the same ocrs detector when that
//! model is installed beside it. The searchable layer is Helvetica in WinAnsiEncoding, so letters
//! outside WinAnsi still become `?` until a Unicode layer lands.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod ppocr;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rten_imageproc::BoundingRect;

pub use pdfcraft_fonts::helvetica_width;

/// The model files, as named in ATTRIBUTION.toml.
pub const DETECTION_MODEL: &str = "text-detection.rten";
pub const RECOGNITION_MODEL: &str = "text-recognition.rten";
/// PP-OCRv5 Latin recognition model and its one-character-per-line dictionary.
pub const LATIN_MODEL: &str = "latin-recognition.onnx";
pub const LATIN_DICTIONARY: &str = "latin-keys.txt";
/// CTC blank + dictionary lines + appended space for [`LATIN_MODEL`].
pub const LATIN_CLASSES: usize = 504;

/// The recognition model's alphabet, as it was trained (ocrs-models' `DEFAULT_ALPHABET`): its
/// output classes follow this order. The ocrs crate's own copy has an `E` where the training had
/// `€`, which made a scanned "€250" read as "E250".
pub const ALPHABET: &str = " 0123456789!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~€ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// The languages recognition offers (ISO 639-1). English uses ocrs; the rest share the Latin
/// PP-OCR model when it is installed. Czech and Polish letters outside WinAnsi still become `?`
/// in the searchable Helvetica layer.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("la", "Latin (accented)"),
    ("fr", "French"),
    ("de", "German"),
    ("es", "Spanish"),
    ("pt", "Portuguese"),
    ("it", "Italian"),
    ("nl", "Dutch"),
    ("da", "Danish"),
    ("no", "Norwegian"),
    ("sv", "Swedish"),
    ("is", "Icelandic"),
    ("fi", "Finnish"),
    ("cs", "Czech"),
    ("pl", "Polish"),
];

/// Letters a document language prefers when two readings are close. Empty means no preference.
pub fn preferred_letters(language: &str) -> &'static str {
    match language {
        "fr" => "àâæçéèêëîïôœùûüÿÀÂÆÇÉÈÊËÎÏÔŒÙÛÜŸ",
        // Capital sharp S (U+1E9E) is outside WinAnsi; keep ß only.
        "de" => "äöüßÄÖÜ",
        "es" => "áéíñóúü¿¡ÁÉÍÑÓÚÜ",
        "pt" => "áàâãçéêíóôõúÁÀÂÃÇÉÊÍÓÔÕÚ",
        "it" => "àèéìíîòóùÀÈÉÌÍÎÒÓÙ",
        "nl" => "áéíóúëïöüÁÉÍÓÚËÏÖÜ",
        "da" | "no" => "åæøÅÆØ",
        "sv" | "fi" => "åäöÅÄÖ",
        "is" => "áðéíóúýþæöÁÐÉÍÓÚÝÞÆÖ",
        "cs" => "áčďéěíňóřšťúůýžÁČĎÉĚÍŇÓŘŠŤÚŮÝŽ",
        "pl" => "ąćęłńóśźżĄĆĘŁŃÓŚŹŻ",
        _ => "",
    }
}

/// Whether `language` is one of [`LANGUAGES`].
pub fn known_language(language: &str) -> bool {
    LANGUAGES.iter().any(|(code, _)| *code == language)
}

/// Whether `language` needs the Latin PP-OCR recogniser (everything except English).
pub fn uses_latin_recogniser(language: &str) -> bool {
    known_language(language) && language != "en"
}

/// Whether the model files needed for `language` are installed.
pub fn models_installed(language: &str) -> bool {
    if language == "en" {
        return Models::find().is_some();
    }
    if !uses_latin_recogniser(language) {
        return false;
    }
    Models::find().is_some() && Models::latin_files().is_some()
}

#[derive(Debug, thiserror::Error)]
pub enum OcrError {
    /// Shown to end users (release packages ship the models; a source build fetches them with
    /// `cargo xtask models`). The UI catalogs key this exact text.
    #[error("the text recognition models are not installed (reinstall PdfCraft, or set PDFCRAFT_MODELS to the folder that holds them)")]
    NoModels,
    #[error("loading {0}: {1}")]
    Load(String, String),
    #[error("text recognition failed: {0}")]
    Recognize(String),
    #[error("the image is empty")]
    EmptyImage,
    #[error("unsupported OCR language {0:?}")]
    UnsupportedLanguage(String),
}

/// Where the two model files are.
#[derive(Clone, Debug, PartialEq)]
pub struct Models {
    pub detection: PathBuf,
    pub recognition: PathBuf,
}

impl Models {
    /// The models in `dir`, if both files are there.
    pub fn in_dir(dir: &Path) -> Option<Models> {
        let m = Models { detection: dir.join(DETECTION_MODEL), recognition: dir.join(RECOGNITION_MODEL) };
        (m.detection.is_file() && m.recognition.is_file()).then_some(m)
    }

    /// Look for the models: `$PDFCRAFT_MODELS`, then where the release packages install them
    /// beside the executable ([`Models::dirs_beside_exe`]), then the source tree's `assets/models/`.
    pub fn find() -> Option<Models> {
        Self::search_dirs().iter().find_map(|d| Self::in_dir(d))
    }

    /// The Latin recognition model and its dictionary, if both sit beside an English pair.
    pub fn latin_files() -> Option<(PathBuf, PathBuf)> {
        Self::search_dirs().iter().find_map(|dir| {
            let model = dir.join(LATIN_MODEL);
            let dict = dir.join(LATIN_DICTIONARY);
            (model.is_file() && dict.is_file()).then_some((model, dict))
        })
    }

    /// The directories [`Models::find`] looks in, in order.
    pub fn search_dirs() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(d) = std::env::var_os("PDFCRAFT_MODELS") {
            dirs.push(PathBuf::from(d));
        }
        if let Some(exe) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
            dirs.extend(Self::dirs_beside_exe(&exe));
        }
        dirs.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/models"));
        dirs
    }

    /// Where the release packages put the models, relative to the directory holding the
    /// executable (packaging/*):
    /// - `models/` beside it: the Windows MSI and portable zip;
    /// - `../Resources/models`: the macOS app bundle (`Contents/MacOS` → `Contents/Resources`);
    /// - `../share/pdfcraft/models`: the FHS-style trees (`bin/` → `share/`) of the Linux
    ///   deb/rpm/tar.gz/AppImage/Flatpak and the FreeBSD tarball, wherever they are installed.
    pub fn dirs_beside_exe(exe_dir: &Path) -> Vec<PathBuf> {
        vec![exe_dir.join("models"), exe_dir.join("../Resources/models"), exe_dir.join("../share/pdfcraft/models")]
    }
}

/// A recognised word: its text and its box in image pixels `[left, top, right, bottom]`.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub rect: [f32; 4],
}

/// A recognised line of words, in reading order.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Line {
    pub words: Vec<Word>,
}

impl Line {
    pub fn text(&self) -> String {
        self.words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
    }
}

/// A loaded recogniser. Loading takes a moment; keep one and reuse it.
pub struct Ocr {
    engine: ocrs::OcrEngine,
    /// Latin PP-OCR recogniser, loaded on first accented-language request.
    latin: Mutex<Option<ppocr::PpOcr>>,
}

impl Ocr {
    pub fn load(models: &Models) -> Result<Ocr, OcrError> {
        let load = |p: &Path| rten::Model::load_file(p).map_err(|e| OcrError::Load(p.display().to_string(), e.to_string()));
        let params = ocrs::OcrEngineParams {
            detection_model: Some(load(&models.detection)?),
            recognition_model: Some(load(&models.recognition)?),
            alphabet: Some(ALPHABET.into()),
            ..Default::default()
        };
        let engine = ocrs::OcrEngine::new(params).map_err(|e| OcrError::Load("ocr engine".into(), e.to_string()))?;
        Ok(Ocr { engine, latin: Mutex::new(None) })
    }

    /// Load the models found by [`Models::find`].
    pub fn find() -> Result<Ocr, OcrError> {
        Self::load(&Models::find().ok_or(OcrError::NoModels)?)
    }

    /// Recognise the text in an RGBA (or RGB, or grey) image, `width` × `height` pixels (English).
    pub fn recognize(&self, pixels: &[u8], width: u32, height: u32) -> Result<Vec<Line>, OcrError> {
        self.recognize_in(pixels, width, height, "en")
    }

    /// Recognise with a document language from [`LANGUAGES`]. English uses ocrs recognition;
    /// the others use the Latin PP-OCR model on the same detector.
    pub fn recognize_in(&self, pixels: &[u8], width: u32, height: u32, language: &str) -> Result<Vec<Line>, OcrError> {
        if !known_language(language) {
            return Err(OcrError::UnsupportedLanguage(language.into()));
        }
        if width == 0 || height == 0 || pixels.is_empty() {
            return Err(OcrError::EmptyImage);
        }
        // Saturating: absurd dimensions from a hostile PDF must not wrap the length check.
        let rgba_len = (width as usize).saturating_mul(height as usize).saturating_mul(4);
        let rgb: std::borrow::Cow<[u8]> = if pixels.len() == rgba_len && width > 0 && height > 0 {
            pixels.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect::<Vec<u8>>().into()
        } else {
            pixels.into()
        };
        let err = |e: &dyn std::fmt::Display| OcrError::Recognize(e.to_string());
        let source = ocrs::ImageSource::from_bytes(&rgb, (width, height)).map_err(|e| err(&e))?;
        let input = self.engine.prepare_input(source).map_err(|e| err(&e))?;
        let found = self.engine.detect_words(&input).map_err(|e| err(&e))?;
        let lines = self.engine.find_text_lines(&input, &found);
        if uses_latin_recogniser(language) {
            let boxes: Vec<Vec<[f32; 4]>> = lines
                .iter()
                .map(|line| line.iter().map(|r| r.bounding_rect()).map(|r| [r.left(), r.top(), r.right(), r.bottom()]).collect())
                .collect();
            return self.recognize_latin(&rgb, width, height, &boxes, preferred_letters(language));
        }
        let read = self.engine.recognize_text(&input, &lines).map_err(|e| err(&e))?;
        use ocrs::TextItem;
        Ok(read
            .into_iter()
            .flatten()
            .map(|line| Line {
                words: line
                    .words()
                    .map(|w| {
                        let r = w.bounding_rect();
                        Word { text: w.to_string(), rect: [r.left() as f32, r.top() as f32, r.right() as f32, r.bottom() as f32] }
                    })
                    .filter(|w| !w.text.trim().is_empty())
                    .collect(),
            })
            .filter(|l| !l.words.is_empty())
            .collect())
    }

    fn latin_reader(&self) -> Result<(), OcrError> {
        let mut slot = self.latin.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return Ok(());
        }
        let (model, dict) = Models::latin_files().ok_or(OcrError::NoModels)?;
        *slot = Some(ppocr::PpOcr::load(&model, &dict, LATIN_CLASSES)?);
        Ok(())
    }

    fn recognize_latin(&self, rgb: &[u8], width: u32, height: u32, lines: &[Vec<[f32; 4]>], preferred: &str) -> Result<Vec<Line>, OcrError> {
        self.latin_reader()?;
        let slot = self.latin.lock().unwrap_or_else(|e| e.into_inner());
        let reader = slot.as_ref().ok_or(OcrError::NoModels)?;
        if lines.len() > 4096 {
            return Err(OcrError::Recognize("page has more than 4096 text lines".into()));
        }
        let mut result = Vec::new();
        for words in lines {
            let mut read = Vec::new();
            for piece in line_pieces(words) {
                let Some(crop) = piece_rect(&piece) else { continue };
                let text = reader.recognize(rgb, width, height, crop, preferred)?;
                // Keep each detector box: the "already on the page" filter is a 50% area test
                // per Word, and a unioned crop would keep or drop the whole string at once.
                read.extend(assign_words(&piece, &text));
            }
            if !read.is_empty() {
                result.push(Line { words: read });
            }
        }
        Ok(result)
    }
}

const PIECE_ASPECT: f32 = 40.0;

fn union_rect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn piece_rect(boxes: &[[f32; 4]]) -> Option<[f32; 4]> {
    boxes.iter().copied().reduce(union_rect)
}

/// Gather detector word boxes into pieces no wider than [`PIECE_ASPECT`] heights so a long line
/// is read in parts instead of failing the page. Each piece keeps its constituent boxes so the
/// recognised text can be assigned back for overlap filtering.
fn line_pieces(words: &[[f32; 4]]) -> Vec<Vec<[f32; 4]>> {
    let aspect = |r: [f32; 4]| (r[2] - r[0]) / (r[3] - r[1]).max(1.0);
    let mut pieces = Vec::new();
    let mut current: Vec<[f32; 4]> = Vec::new();
    for w in words.iter().copied().filter(|w| w.iter().all(|v| v.is_finite())) {
        if let Some(c) = piece_rect(&current)
            && aspect(union_rect(c, w)) > PIECE_ASPECT
        {
            pieces.push(std::mem::take(&mut current));
        }
        current.push(w);
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

/// Map a piece's recognised string onto the detector boxes that formed its crop.
fn assign_words(boxes: &[[f32; 4]], text: &str) -> Vec<Word> {
    let text = text.trim();
    if text.is_empty() || boxes.is_empty() {
        return Vec::new();
    }
    if boxes.len() == 1 {
        return match boxes.first() {
            Some(&rect) => vec![Word { text: text.to_string(), rect }],
            None => Vec::new(),
        };
    }
    let parts: Vec<&str> = text.split_whitespace().filter(|p| !p.is_empty()).collect();
    if parts.len() == boxes.len() {
        return parts.iter().zip(boxes.iter()).map(|(t, &rect)| Word { text: (*t).to_string(), rect }).collect();
    }
    assign_by_width(boxes, text)
}

/// Split `text` across `boxes` by relative width when whitespace tokenisation does not match.
fn assign_by_width(boxes: &[[f32; 4]], text: &str) -> Vec<Word> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let widths: Vec<f32> = boxes.iter().map(|r| (r[2] - r[0]).max(0.0)).collect();
    let total: f32 = widths.iter().sum();
    if total <= 0.0 || !total.is_finite() {
        return match boxes.first() {
            Some(&rect) => vec![Word { text: text.to_string(), rect }],
            None => Vec::new(),
        };
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &rect) in boxes.iter().enumerate() {
        let end = if i + 1 == boxes.len() {
            chars.len()
        } else {
            let share = ((chars.len() as f32) * (widths.get(i).copied().unwrap_or(0.0) / total)).round() as usize;
            start.saturating_add(share).min(chars.len())
        };
        if end > start {
            let s: String = chars.get(start..end).unwrap_or(&[]).iter().collect();
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(Word { text: trimmed.to_string(), rect });
            }
        }
        start = end;
    }
    out
}

/// A word placed on a page, in PDF user space: the bottom-left corner of its box, and the
/// vectors along its bottom edge (`across`, left → right as read) and its left edge (`up`).
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedWord {
    pub text: String,
    pub origin: [f64; 2],
    pub across: [f64; 2],
    pub up: [f64; 2],
}

impl PlacedWord {
    /// Place a pixel-space word with `to_user`, which maps an image pixel (x right, y down) to
    /// user space.
    pub fn place(word: &Word, to_user: impl Fn(f32, f32) -> [f64; 2]) -> PlacedWord {
        let [l, t, r, b] = word.rect;
        let o = to_user(l, b);
        let br = to_user(r, b);
        let tl = to_user(l, t);
        PlacedWord { text: word.text.clone(), origin: o, across: [br[0] - o[0], br[1] - o[1]], up: [tl[0] - o[0], tl[1] - o[1]] }
    }
}

/// Helvetica's ascender and descender (em fractions): a word box spans about this much.
const BOX_EM: f64 = 0.93;
const DESCENT: f64 = 0.21;
/// Helvetica's cap height and x-height (em fractions).
const CAP_HEIGHT: f64 = 0.718;
const X_HEIGHT: f64 = 0.523;

/// How far `text`'s ink reaches above and below the baseline, in em fractions: a word box is
/// tight around the ink, so "DT" spans the cap height only, "sun" the x-height, and "gap" reaches
/// down to the descender. Text without letters or digits keeps the full ascender-descender span.
fn ink_extent(text: &str) -> (f64, f64) {
    if !text.chars().any(char::is_alphanumeric) {
        return (BOX_EM - DESCENT, -DESCENT);
    }
    let tall = text
        .chars()
        .any(|c| c.is_uppercase() || c.is_ascii_digit() || "bdfhijklt!?/\\()[]{}|'\"#$%&@".contains(c) || (c.is_alphabetic() && !c.is_ascii()));
    let low = text.chars().any(|c| "gjpqy()[]{}|_".contains(c));
    (if tall { CAP_HEIGHT } else { X_HEIGHT }, if low { -DESCENT } else { 0.0 })
}

fn num(v: f64) -> String {
    let s = format!("{:.4}", if v.abs() < 1e-9 { 0.0 } else { v });
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

/// Page content that writes `words` as invisible text in `/PCHelv` (standard Helvetica,
/// WinAnsiEncoding), each word stretched to its box so selection and search highlight the
/// right place. Marked content `/OCR` so it can be told apart from the page's own text.
pub fn text_layer(words: &[PlacedWord]) -> Vec<u8> {
    // `3 Tr` and the font are graphics state, which `ET` doesn't reset: without `q … Q` they
    // would stay set for every later content stream on the page, so text added after OCR (a
    // header or footer) drew invisibly (#3029).
    let mut out = b"/OCR BMC\nq\nBT\n3 Tr\n/PCHelv 1 Tf\n".to_vec();
    for w in words {
        let width = helvetica_width(&w.text, 1.0);
        let height = w.up[0].hypot(w.up[1]);
        if width <= 0.0 || height <= 0.0 {
            continue;
        }
        // The em square: the word's own ink (cap height or x-height, descenders or not) spans the
        // box, so the text is as tall as the scanned word; its width is stretched to fit the word.
        let (top, bottom) = ink_extent(&w.text);
        let em = [w.up[0] / (top - bottom), w.up[1] / (top - bottom)];
        let ax = [w.across[0] / width, w.across[1] / width];
        let o = [w.origin[0] - em[0] * bottom, w.origin[1] - em[1] * bottom];
        let m = [ax[0], ax[1], em[0], em[1], o[0], o[1]];
        let nums: Vec<String> = m.iter().map(|v| num(*v)).collect();
        out.extend_from_slice(nums.join(" ").as_bytes());
        out.extend_from_slice(b" Tm ");
        out.extend(pdfcraft_fonts::literal(&pdfcraft_fonts::win_ansi(&w.text)));
        out.extend_from_slice(b" Tj\n");
    }
    out.extend_from_slice(b"ET\nQ\nEMC\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_words_through_the_mapping() {
        // 2 pixels per point, page 612 × 792, y flipped.
        let to_user = |x: f32, y: f32| [x as f64 / 2.0, 792.0 - y as f64 / 2.0];
        let w = PlacedWord::place(&Word { text: "Hello".into(), rect: [100.0, 200.0, 300.0, 240.0] }, to_user);
        assert_eq!(w.origin, [50.0, 672.0]);
        assert_eq!(w.across, [100.0, 0.0]);
        assert_eq!(w.up, [0.0, 20.0]);
    }

    /// The text layer is Helvetica in WinAnsiEncoding: every character the English model can
    /// recognise must be one it can hold, or recognised text would be saved as `?`. A model with
    /// a wider alphabet (Chinese, for example) needs a text layer in another font first.
    #[test]
    fn the_model_alphabet_fits_the_text_layer_font() {
        assert_eq!(pdfcraft_fonts::first_undrawable(ALPHABET), None);
    }

    /// Western European preferences fit WinAnsi; Czech/Polish name letters that do not, so the
    /// searchable layer still replaces those until a Unicode layer lands.
    #[test]
    fn western_european_preferences_fit_win_ansi() {
        for code in ["fr", "de", "es", "pt", "it", "nl", "da", "no", "sv", "fi", "is"] {
            assert_eq!(pdfcraft_fonts::first_undrawable(preferred_letters(code)), None, "{code}");
        }
        assert!(pdfcraft_fonts::first_undrawable(preferred_letters("pl")).is_some());
        assert!(pdfcraft_fonts::first_undrawable(preferred_letters("cs")).is_some());
        assert!(known_language("de") && uses_latin_recogniser("de") && !uses_latin_recogniser("en"));
        assert!(!known_language("zh"));
    }

    #[test]
    fn text_layer_is_invisible_text_fitted_to_each_box() {
        let w = PlacedWord { text: "Hi".into(), origin: [10.0, 20.0], across: [30.0, 0.0], up: [0.0, 9.3] };
        let s = String::from_utf8(text_layer(&[w])).unwrap();
        assert!(s.contains("3 Tr") && s.contains("/PCHelv 1 Tf"), "{s}");
        let width = helvetica_width("Hi", 1.0);
        // "Hi" has no descender: its box spans the cap height, from the baseline up.
        assert!(s.contains(&format!("{} 0 0 {} 10 20 Tm (Hi) Tj", num(30.0 / width), num(9.3 / CAP_HEIGHT))), "{s}");
        assert!(s.starts_with("/OCR BMC") && s.ends_with("EMC\n"));
    }

    /// #3029: the layer's invisible rendering mode and font end with the layer. Every operator
    /// that sets them sits inside a `q … Q` pair that the layer closes itself, so content drawn
    /// after it on the page starts from the graphics state it had before.
    #[test]
    fn the_layer_restores_the_graphics_state_it_changes() {
        let w = PlacedWord { text: "Hi".into(), origin: [10.0, 20.0], across: [30.0, 0.0], up: [0.0, 9.3] };
        let s = String::from_utf8(text_layer(&[w])).unwrap();
        let mut depth = 0_i32;
        for token in s.split_ascii_whitespace() {
            match token {
                "q" => depth += 1,
                "Q" => depth -= 1,
                "Tr" | "Tf" | "Tm" => assert!(depth > 0, "`{token}` outside q … Q in {s:?}"),
                _ => {}
            }
            assert!(depth >= 0, "unbalanced Q in {s:?}");
        }
        assert_eq!(depth, 0, "the layer leaves a q open: {s:?}");
    }

    /// A word box is tight around the ink, so the text's size and baseline come from the letters:
    /// capitals, lowercase without ascenders, descenders.
    #[test]
    fn the_text_is_as_tall_as_the_scanned_word() {
        assert_eq!(ink_extent("DT"), (CAP_HEIGHT, 0.0));
        assert_eq!(ink_extent("402337"), (CAP_HEIGHT, 0.0));
        assert_eq!(ink_extent("sun"), (X_HEIGHT, 0.0));
        assert_eq!(ink_extent("gap"), (X_HEIGHT, -DESCENT));
        assert_eq!(ink_extent("Gallus.Ze@camtel.cm"), (CAP_HEIGHT, 0.0));
        assert_eq!(ink_extent("Corporation"), (CAP_HEIGHT, -DESCENT));
        assert_eq!(ink_extent("--"), (BOX_EM - DESCENT, -DESCENT));
        let w = PlacedWord { text: "gap".into(), origin: [0.0, 100.0], across: [20.0, 0.0], up: [0.0, 7.3] };
        let s = String::from_utf8(text_layer(&[w])).unwrap();
        let em = 7.3 / (X_HEIGHT + DESCENT);
        assert!(s.contains(&format!(" 0 0 {} 0 {} Tm (gap) Tj", num(em), num(100.0 + em * DESCENT))), "{s}");
    }

    #[test]
    fn rotated_pages_keep_the_reading_direction() {
        // A page turned 90°: image x runs up the page.
        let to_user = |x: f32, y: f32| [y as f64, x as f64];
        let w = PlacedWord::place(&Word { text: "Up".into(), rect: [0.0, 0.0, 50.0, 10.0] }, to_user);
        assert_eq!(w.across, [0.0, 50.0]);
        assert_eq!(w.up, [-10.0, 0.0]);
    }

    /// #103: every release package's layout puts the models where the installed app looks.
    /// Mirrors packaging/{windows/package.ps1,macos/package.sh,linux/package.sh,freebsd/package.sh}.
    #[test]
    fn finds_the_models_in_every_release_package_layout() {
        let base = std::env::temp_dir().join(format!("pdfcraft-ocr-layouts-{}", std::process::id()));
        let layouts = [
            ("windows", "PdfCraft", "PdfCraft/models"),
            ("macos", "PdfCraft.app/Contents/MacOS", "PdfCraft.app/Contents/Resources/models"),
            ("linux-deb-rpm", "usr/bin", "usr/share/pdfcraft/models"),
            ("linux-tar", "pdfcraft-1.0.0-linux-x86_64/bin", "pdfcraft-1.0.0-linux-x86_64/share/pdfcraft/models"),
            ("appimage", "PdfCraft.AppDir/usr/bin", "PdfCraft.AppDir/usr/share/pdfcraft/models"),
            ("flatpak", "app/bin", "app/share/pdfcraft/models"),
            ("freebsd", "usr/local/bin", "usr/local/share/pdfcraft/models"),
        ];
        for (name, exe_dir, models_dir) in layouts {
            let root = base.join(name);
            let (exe_dir, models_dir) = (root.join(exe_dir), root.join(models_dir));
            std::fs::create_dir_all(&exe_dir).unwrap();
            std::fs::create_dir_all(&models_dir).unwrap();
            let found = || Models::dirs_beside_exe(&exe_dir).iter().find_map(|d| Models::in_dir(d));
            assert_eq!(found(), None, "{name}: no models yet");
            for file in [DETECTION_MODEL, RECOGNITION_MODEL] {
                std::fs::write(models_dir.join(file), b"model").unwrap();
            }
            let models = found().unwrap_or_else(|| panic!("{name}: models in {} not found", models_dir.display()));
            assert_eq!(models.detection.canonicalize().unwrap(), models_dir.join(DETECTION_MODEL).canonicalize().unwrap(), "{name}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The message tells end users what to do; release builds have no cargo.
    #[test]
    fn the_alphabet_is_the_trained_one() {
        let chars: Vec<char> = ALPHABET.chars().collect();
        assert_eq!(chars.len(), 96);
        // The euro sign follows the ASCII punctuation (class 44; 0 is the CTC blank), not a second E.
        assert_eq!(chars.iter().position(|&c| c == '€'), Some(43));
        assert_eq!(chars.iter().filter(|&&c| c == 'E').count(), 1);
    }

    #[test]
    fn missing_models_message_is_for_end_users() {
        let message = OcrError::NoModels.to_string();
        assert!(!message.contains("cargo") && message.contains("PDFCRAFT_MODELS"), "{message}");
    }

    /// Detector boxes that fit in one crop stay as separate Words after recognition, so the
    /// "already on the page" 50% area filter can keep or drop each word on its own box.
    #[test]
    fn latin_pieces_keep_detector_word_boxes() {
        let boxes = [[0.0, 0.0, 40.0, 10.0], [45.0, 0.0, 90.0, 10.0]];
        let pieces = line_pieces(&boxes);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0], boxes, "a short line must not collapse to a union rect");
        let crop = piece_rect(&pieces[0]).unwrap();
        assert_eq!(crop, [0.0, 0.0, 90.0, 10.0]);
        let words = assign_words(&pieces[0], "Hello World");
        assert_eq!(words.len(), 2);
        assert_eq!(words[0], Word { text: "Hello".into(), rect: boxes[0] });
        assert_eq!(words[1], Word { text: "World".into(), rect: boxes[1] });
    }

    #[test]
    fn a_single_piece_word_keeps_its_box() {
        let boxes = [[1.0, 2.0, 30.0, 12.0]];
        assert_eq!(assign_words(&boxes, "café"), vec![Word { text: "café".into(), rect: boxes[0] }]);
        assert!(assign_words(&boxes, "   ").is_empty());
        assert!(assign_words(&[], "x").is_empty());
    }

    /// A piece wider than [`PIECE_ASPECT`] heights is split so recognition does not see one huge crop.
    #[test]
    fn long_lines_split_before_the_aspect_limit() {
        // PIECE_ASPECT is 40; aspect > 40 splits. Union width 401 / height 10 = 40.1.
        let a = [0.0, 0.0, 200.0, 10.0];
        let b = [210.0, 0.0, 401.0, 10.0];
        let pieces = line_pieces(&[a, b]);
        assert_eq!(pieces.len(), 2, "{pieces:?}");
        assert_eq!(pieces[0], vec![a]);
        assert_eq!(pieces[1], vec![b]);
    }

    /// When tokenisation does not match the detector, text is still assigned per box (by width),
    /// never as one Word on the unioned crop.
    #[test]
    fn mismatched_tokens_still_emit_per_box_words() {
        let boxes = [[0.0, 0.0, 50.0, 10.0], [60.0, 0.0, 100.0, 10.0]];
        let words = assign_words(&boxes, "unbroken");
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].rect, boxes[0]);
        assert_eq!(words[1].rect, boxes[1]);
        assert!(!words[0].text.is_empty() && !words[1].text.is_empty(), "{words:?}");
        assert_eq!(format!("{}{}", words[0].text, words[1].text), "unbroken");
    }

    /// End to end on rendered text, when the models are installed (`cargo xtask models`).
    #[test]
    fn reads_rendered_text() {
        let Some(models) = Models::find() else {
            eprintln!("skipped: OCR models not installed");
            return;
        };
        let ocr = Ocr::load(&models).unwrap();
        let (w, h, px) = test_image::hello();
        let lines = ocr.recognize(&px, w, h).unwrap();
        let text: Vec<String> = lines.iter().map(Line::text).collect();
        assert!(text.iter().any(|t| t.contains("HELL") && t.contains("WOR")), "{text:?}");
        let word = lines.iter().flat_map(|l| &l.words).find(|w| w.text.contains("HELL")).unwrap();
        assert!(word.rect[0] >= 10.0 && word.rect[0] < 60.0, "{word:?}");
    }

    mod test_image {
        /// "HELLO WORLD" drawn with blocky 5×7 letters, 4 pixels per dot, black on white.
        pub fn hello() -> (u32, u32, Vec<u8>) {
            const GLYPHS: &[(char, [&str; 7])] = &[
                ('H', ["X...X", "X...X", "X...X", "XXXXX", "X...X", "X...X", "X...X"]),
                ('E', ["XXXXX", "X....", "X....", "XXXX.", "X....", "X....", "XXXXX"]),
                ('L', ["X....", "X....", "X....", "X....", "X....", "X....", "XXXXX"]),
                ('O', [".XXX.", "X...X", "X...X", "X...X", "X...X", "X...X", ".XXX."]),
                ('W', ["X...X", "X...X", "X...X", "X.X.X", "X.X.X", "XX.XX", "X...X"]),
                ('R', ["XXXX.", "X...X", "X...X", "XXXX.", "X.X..", "X..X.", "X...X"]),
                ('D', ["XXXX.", "X...X", "X...X", "X...X", "X...X", "X...X", "XXXX."]),
            ];
            let text = "HELLO WORLD";
            let (dot, x0, y0) = (4u32, 40u32, 40u32);
            let (w, h) = (x0 * 2 + text.len() as u32 * 6 * dot, y0 * 2 + 7 * dot);
            let mut px = vec![255u8; (w * h * 4) as usize];
            for (i, c) in text.chars().enumerate() {
                let Some((_, rows)) = GLYPHS.iter().find(|g| g.0 == c) else { continue };
                for (ry, row) in rows.iter().enumerate() {
                    for (rx, b) in row.bytes().enumerate() {
                        if b != b'X' {
                            continue;
                        }
                        for dy in 0..dot {
                            for dx in 0..dot {
                                let x = x0 + (i as u32 * 6 + rx as u32) * dot + dx;
                                let y = y0 + ry as u32 * dot + dy;
                                let o = ((y * w + x) * 4) as usize;
                                px[o..o + 3].copy_from_slice(&[0, 0, 0]);
                            }
                        }
                    }
                }
            }
            (w, h, px)
        }
    }
}
