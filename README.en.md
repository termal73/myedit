<p align="center">
  <img src="docs/icon.png" width="112" height="112" alt="My Edit icon">
</p>

<h1 align="center">My Edit</h1>

<p align="center">Text editor for <b>huge files</b>, on Windows and Linux. Written in Rust.</p>

<p align="center">
  <a href="https://github.com/termal73/myedit/releases/latest"><img src="https://img.shields.io/github/v/release/termal73/myedit" alt="Release"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-blue" alt="Windows and Linux">
  <img src="https://img.shields.io/badge/license-AGPL--3.0-green" alt="AGPL-3.0">
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-stable-orange?logo=rust" alt="Rust"></a>
</p>

<p align="center"><a href="README.md">Español</a> · <b>English</b></p>

<p align="center">
  <img src="docs/screenshots/datos-json.png" alt="My Edit filtering a JSON Lines file with the Data panel" width="900">
</p>

It opens multi-gigabyte dumps, logs and exports without loading them into memory, and edits, searches, filters and saves them as if they were small.

## Benchmarks

Same PC and same files for all four: Notepad++ 8.8.5, EmEditor 25.3.1, VS Code 1.149.0 and My Edit 0.8.4. The best result in each row is in bold.

**Until the file appears**

| File | My Edit | EmEditor | Notepad++ | VS Code |
|---|---:|---:|---:|---:|
| 100 KB | **0.12 s** | 0.39 s | 0.29 s | 0.94 s |
| 10 MB | **0.12 s** | 0.37 s | 0.32 s | 0.95 s |
| 100 MB | **0.13 s** | 0.52 s | 0.40 s | 0.95 s |
| 1 GB | **0.14 s** | 0.39 s | 1.34 s | 0.94 s |
| 5 GB | **0.14 s** | 0.38 s | — | 0.96 s |

**Until it finishes loading**

| File | My Edit | EmEditor | Notepad++ | VS Code |
|---|---:|---:|---:|---:|
| 100 KB | **0.20 s** | 0.41 s | 0.52 s | 4.95 s |
| 10 MB | **0.20 s** | 0.42 s | 0.52 s | 9.61 s |
| 100 MB | **0.21 s** | 0.52 s | 0.61 s | 6.07 s |
| 1 GB | **0.21 s** | 1.02 s | 1.86 s | 10.27 s |
| 5 GB | **0.93 s** | 3.28 s | — | 4.33 s |

**Peak memory when opening it**

| File | My Edit | EmEditor | Notepad++ | VS Code |
|---|---:|---:|---:|---:|
| 100 KB | **15 MB** | 77 MB | 69 MB | 1,467 MB |
| 10 MB | **19 MB** | 130 MB | 94 MB | 1,618 MB |
| 100 MB | **19 MB** | 752 MB | 281 MB | 1,659 MB |
| 1 GB | **22 MB** | 522 MB | 1,168 MB | 2,846 MB |
| 5 GB | **163 MB** | 1,741 MB | — | 1,440 MB |

**Searching for text that is only on the last line**

| File | My Edit | EmEditor | Notepad++ | VS Code |
|---|---:|---:|---:|---:|
| 10 MB | **1 ms** | 2 ms | 24 ms | 14 ms |
| 100 MB | **3 ms** | 15 ms | 220 ms | 259 ms |
| 1 GB | **28 ms** | 162 ms | 2,218 ms | 370 ms |
| 5 GB | **0.71 s** | 0.86 s | — | — |

How it was measured:

- Ryzen 5 5600X, 16 GB of RAM, NVMe SSD and Windows 11 Pro. Text logs with lines of about 100 bytes.
- Median of 3 openings and 5 searches, with the file already read once and the rest of the PC idle.
- Memory is the private memory of all the editor's processes. It does not count the pages of the memory-mapped file itself, which the system can release at any time.
- VS Code's loading time includes starting its extensions and services.
- A dash (—) means there is no result: Notepad++ asks for confirmation before opening files that large, and VS Code did not return the search result within the time of the test.
- My Edit draws with the CPU, which is the default on Windows. With the graphics card enabled it uses more memory.

These are the results of a single computer. To repeat them on yours: [`tools/bench/editors.py`](tools/bench/editors.py) (opening) and [`tools/bench/search.py`](tools/bench/search.py) (searching).

## Features

- **Huge files**: the file is memory-mapped read-only and changes go to a piece tree. The line index is built in the background. If the file does not fit in RAM, it is read from disk bypassing the system cache.
- **Find and replace**: literal, case-insensitive, regular expressions and whole word; a live list of all matches; find and replace in folders.
- **Data panel**: structure, filters and queries with SQL syntax over JSON, JSON Lines, CSV/TSV and SQL dumps. Results can be exported.
- **CSV grid**: sorting, joins, pivot tables and validation.
- **Editing**: multiple and column selection, folding, bookmarks, minimap and more than 60 text transformations.
- **Compare** two documents side by side, also in hexadecimal.
- **Code**: highlighting, language servers (LSP), snippets, ctags and built-in Git.
- **Macros** in JavaScript and, on Windows, compatibility with EmEditor plug-ins (off until you enable it).
- **Optional AI**, off until you set up a provider (Claude, OpenAI-compatible, or local with Ollama or llama.cpp).
- **Safe saving**: it writes to a temporary file and replaces the original atomically, warns you if another program has changed the file, and recovers your changes after an unexpected exit.
- **Trusted folders**: Git and language servers do not run in a folder until you approve it.
- Command palette, configurable shortcuts, and an interface in Spanish and English.

The full help is in [docs/help.md](docs/help.md) and the shortcuts in [docs/keymap.md](docs/keymap.md), both in Spanish.

## Screenshots

| CSV grid | Compare |
|---|---|
| ![CSV grid](docs/screenshots/csv.png) | ![Comparing two files](docs/screenshots/comparar.png) |

Hexadecimal view at the end of a 2.44 GB file:

![Hexadecimal view](docs/screenshots/hexadecimal.png)

## Installation

Download the latest version from [Releases](https://github.com/termal73/myedit/releases/latest).

- **Windows** (x64): `MyEdit-<version>.exe`. No installer needed. The executable is not code-signed, so SmartScreen may warn you the first time.
- **Linux** (x86_64, glibc 2.30 or later): `MyEdit-<version>-x86_64.AppImage`. Make it executable with `chmod +x` and run it.

Use `SHA256SUMS` to check the download. The app looks for new versions in this repository and verifies their ed25519 signature before installing them; you can turn this off in the Help menu.

On Linux it has been tested in a container with a virtual display, not yet on a real desktop.

## Building

With stable Rust:

```sh
cargo build --release -p myedit-app
cargo test --workspace
```

Linux needs the X11, Wayland and xkbcommon headers. The AppImage is built in a container with `tools/linux/run.sh sh tools/build_appimage.sh`.

## Structure

| Crate | Contents |
|---|---|
| `myedit-core` | Text engine: memory mapping, piece tree, index, search and saving ([details](crates/myedit-core/README.en.md)) |
| `myedit-json`, `myedit-csv` | Filters, queries and operations on data |
| `myedit-grep`, `myedit-diff`, `myedit-filetools` | Folder search, comparison and file utilities |
| `myedit-lsp`, `myedit-git`, `myedit-ai` | Language servers, Git and AI |
| `myedit-plugins` | Plug-in host (Windows) |
| `app` | Interface with egui |

## License

Copyright (C) 2026 Cristian Basso Suñé. [AGPL-3.0](LICENSE) or later: you can use, modify and distribute it. If you distribute a modified version, or offer it to others over a network, you must give them its source code under the same license. The dictionaries in `crates/myedit-filetools/dict` and the code in `third_party` keep their own licenses, included in their folders.

My Edit is inspired by EmEditor, with its own code. It is not affiliated with Emurasoft, Inc.; "EmEditor" is their trademark and is used here only to describe compatibility.
