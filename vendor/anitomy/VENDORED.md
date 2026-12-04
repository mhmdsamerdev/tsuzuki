Vendored from https://github.com/Rapptz/anitomy-rs
Commit: c5271be1d9fe71a49e93e98ac3f982b38e6e27b6 (2024-09-18)
License: MPL-2.0 (see LICENSE in this directory — unmodified from upstream)

Changes made by Tsuzuki:
- `phf` uses the crates.io release instead of the edef1c fork.
- The four regexes in `parser.rs` are replaced by hand-written matchers in `src/matchers.rs`, and the `regex` dependency is removed. Checked against the original patterns on about 3M generated and corpus-derived strings with no differences; digits are ASCII-only where `\d` was Unicode.
