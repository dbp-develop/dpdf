# Local text recognition

Scan & OCR → Recognize text offers **English** (`en`), **Latin (accented)** (`la`), and the
named languages French, German, Spanish, Portuguese, Italian, Dutch, Danish, Norwegian,
Swedish, Icelandic, Finnish, Czech and Polish. `la` and those named languages share the Latin
PP-OCRv5 recogniser. A named language prefers its own letters when two readings are close
(`å` rather than `à` for Danish) and still keeps a letter from another language when that
reading is clearly ahead. Choose the document language in the dialog (or `ocr_recognize`'s
`language`) before recognising. The interface language and OCR document language are
independent.

The output is a searchable image: original page images stay intact, with an invisible Helvetica
WinAnsi text layer for selection, copying, search and text export. Recognition is one undoable
step. By default, pages that already contain text are skipped.

## Install the models

From a source checkout:

```sh
cargo xtask models
```

This downloads the models and licence notices into `assets/models/`, verifies their pinned
SHA-256 hashes, and leaves them outside Git. English needs `text-detection.rten` and
`text-recognition.rten`. Accented Latin also needs `latin-recognition.onnx` and
`latin-keys.txt`. Sources, versions, hashes and licences are in
[ATTRIBUTION.toml](../ATTRIBUTION.toml).

For an installed desktop app, put those files in a directory and launch with
`PDFCRAFT_MODELS` pointing at it, or place `models/` beside the executable (and under
`Contents/Resources/` on macOS). `ocr_status` lists each language and its `available` flag.

Recognition runs on the CPU in Rust via RTen. English uses ocrs; accented Latin uses the
Apache-2.0 PP-OCRv5 Latin model (ONNX by RapidAI) with PaddleOCR's dictionary on the same ocrs
detector. Only model installation needs network access.

## Limits

Czech and Polish letters outside WinAnsi are still saved as `?` in the searchable layer until a
Unicode layer lands. Handwriting, vertical text, automatic deskew, CJK/Cyrillic/Arabic and OCR
in the browser remain unsupported.
