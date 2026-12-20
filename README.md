# Document Scanner
Wrote this as a fast and lean alternative to Mac native document scanner app, with better UX and missing features.

## Build the app

Install the Xcode Command Line Tools and a current stable Rust toolchain:

```sh
xcode-select --install
```

Install Rust and Cargo using the instructions at [rustup.rs](https://rustup.rs/).
Then, from the repository root, build and run the app:

```sh
cargo run --release
```

To build a macOS application bundle instead, run:

```sh
sh bundle.sh
open target/release/ScanDesk.app
```

The bundle is created at `target/release/ScanDesk.app`. The bundling script
replaces any existing bundle at that path. macOS may ask for local network
access so the app can discover network scanners.

## Text recognition (OCR)

Searchable PDFs need [Tesseract](https://github.com/tesseract-ocr/tesseract),
which is not bundled with the app. Install it with Homebrew, including the
language data (the app recognises German and English by default):

```sh
brew install tesseract tesseract-lang
```

Tesseract is an ordinary command-line program, not a service: ScanDesk runs it
only while saving a PDF with text recognition turned on, and it exits when done.
The app finds it on the `PATH` or in the usual Homebrew locations
(`/opt/homebrew/bin`, `/usr/local/bin`), so this also works when ScanDesk is
started from Finder. Without Tesseract, PDFs are saved without a text layer and
the Save step shows a note.
