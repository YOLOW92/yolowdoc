# Changelog

## 0.2.1 - 2026-12-01

- **SQLite, XLSX, XML, Text & ZIP correctness fixes (`src/sqlite/mod.rs`, `src/xlsx/sheet.rs`, `src/xml.rs`, `src/text.rs`, `src/zip.rs`)**:
  - Restore Markdown escaping (`\<blob N bytes\>`) for streaming rowid SQLite BLOB cells (matching `0.1.1` and `WITHOUT ROWID`), replace unchecked `u64 as usize` casts with `usize::try_from`, and add `HashSet<u32>` overflow backing to `PageSet` for databases exceeding `2^20` pages.
  - Eliminate XLSX integer overflow/underflow panics and truncation on hostile inputs: bound `cell_ref` row parsing against `u64` overflow/wraparound, saturate implicit `row + 1` / `col + 1` increments at `u32::MAX`, reject inverted `<col min > max>` hidden-column ranges and saturate hidden-span sums, clamp `max_columns > u32::MAX` instead of truncating to `0`, check `owned_text` / `SharedStrings` `u32` offsets with `Error::TooLarge`, and guard sheet column-span width/cursor arithmetic.
  - Fix `xml::Reader::try_fast_xlsx` divergence against `Reader::next()` on duplicate `<row hidden="...">` attributes (first-wins) and non-ASCII / vertical-tab / form-feed attribute whitespace (fall back to general parser).
  - Restore original (pre-clip) line count in `Converted::parts` for budget-truncated `Format::Fenced` documents (matching `0.1.1` and `Format::Text`).
  - Guard `Zip` open-addressed slot indices against `EMPTY_SLOT` (`u32::MAX`) and preserve first-entry-wins lookup precedence when an earlier non-ASCII entry case-folds to an ASCII key.
- **Memory-safety & RFC 1951 / SIMD hardening (`src/md.rs`, `src/hw/inflate.rs`, `src/hw/sha256.rs`, `src/hw/utf8.rs`)**:
  - Replace unchecked `as u32` casts in `md::Grid` with checked `u32::try_from` guards, checked rendering byte-size arithmetic, and row/cell-derived `used_text` bounds so raw-pointer rendering remains sound even under custom `> 4 GiB` limits.
  - Reject incomplete RFC 1951 dynamic-block precode Huffman trees (`left > 0`) in `hw::inflate::build_precode_table` to match RFC 1951 / `zlib` / `miniz_oxide`.
  - Use disjoint `scratch.iter_mut()` slices in 8-way AVX2 / 4-way SSE2 / 4-way NEON SHA-256 tail padding for clean aliasing, fix the broken `rustdoc` private intra-doc link to `hw` in `src/lib.rs`, and expand test coverage (Intel SDM SHA-NI software-emulation test, exhaustive 2-byte UTF-8 boundary probes, RFC 1951 Fibonacci 15-bit & 5,000-round differential mutation fuzz vs `miniz_oxide`, jagged `Grid::render_bounded` exhaustive boundary checks, and hostile XLSX/SQLite/ZIP/fenced-text regressions; 185 unit tests under default features).

## 0.2.0 - 2026-12-01

- **Hardware-Adaptive Acceleration (`src/hw/`)**: Lifted `#![cfg_attr(not(test), forbid(unsafe_code))]` to `#![deny(unsafe_op_in_unsafe_fn)]` with documented `// SAFETY:` invariants, lock-free `AtomicU8` runtime ISA dispatch (x86-64 AVX2/SSE4.1/SSSE3/SSE2/PCLMULQDQ/SHA-NI and AArch64 NEON/CRC32/SHA2), bit-exact portable scalar fallbacks, and Linux `PROT_NONE` MMU guard-page zero-overread tests (`src/hw/mod.rs`, `tests/safety.rs`).
- **Built-in RFC 1951 Inflate, CRC-32 & FIPS 180-4 SHA-256 (Removed Runtime `miniz_oxide` & `sha2`)**:
  - Self-written RFC 1951 Inflate decoder (`src/hw/inflate.rs`) using Fabian Giesen Variant-4 64-bit bit-buffering, adaptive-root canonical Huffman tables (up to 11-bit root under Mark Adler's `enough` bound, `MaybeUninit` dynamic scratch tables), direct uninitialized output writes, and peeled 16 B/8 B/4 B + `STEP16` overlapping match copies.
  - Self-written ISO-3309 CRC-32 (`src/hw/crc32.rs`) using Gopal et al. (Intel 2009) 4-way 64 B PCLMULQDQ + Barrett reduction over GF(2)[x], AArch64 `__crc32*`, and slice-by-8 fallback.
  - Self-written FIPS 180-4 SHA-256 (`src/hw/sha256.rs`) with Guilford et al. (Intel 2012) 8-round unrolled 8-way AVX2 multi-buffer hashing (zero-cross-lane 4×4 transpose + length-sorted grouping), 4-way SSE2/NEON, x86-64 SHA-NI, and AArch64 SHA2. `miniz_oxide` and `sha2` moved to `[dev-dependencies]` solely as test fixtures and differential oracles.
- **SIMD Text, UTF-8/UTF-16, CSV, XML & Markdown Pipelines**:
  - Keiser & Lemire (SPE 2021) AVX2/SSSE3/NEON UTF-8 validation with ASCII fast bypass and vectorized UTF-16 LE/BE ASCII packing (`src/hw/utf8.rs`).
  - Langdale & Lemire (VLDB 2019) 2-nibble `vpshufb`/`vqtbl1q_u8` zero-false-positive scanners (`src/hw/scan.rs`) for Markdown escaping, table-cell normalization, single-pass clean-prose / clean-squeeze verification, RTF delimiters, XML `<`/`&` & tag scanning, and 64-byte CSV structural/hard/space bitmasks.
  - Direct byte-level XML fast paths (`Reader::try_fast_xlsx`, `Reader::try_fast_plain_para`, `Reader::try_fast_plain_run`, `text_until_end_cow`) with 100% fallback to general `Reader::next()`.
  - Compact `u32` `md::Grid` indexing with `Grid::render_bounded`, raw-pointer pre-sized rendering, dual-window O(1) CSV Identity Cell classification, Matula (1968) zero-parse Excel `"General"` numeric fast path, zero-copy `Zip::read_cow`/`read_text_cow` + flat open-addressed ASCII entry index, streaming SQLite-to-`Grid` row decoding, lazy `pptx::Para::plain`, stack-buffered `opc::Rels::of`, and faster `bzip2` / `lzma` / `rtf` / Base64 MIME decoding.
- **Upgraded Optional Dependencies**:
  - Upgraded `yolowzstd` `0.1.2` → `0.3.1` with `DecompressOptions::new().with_threads(0)` enabling hardware SIMD and multi-frame parallel Zstandard decoding for `.zst` / `.tar.zst`.
  - Upgraded `yolowsyntax` `0.1.2` → `0.2.1` with hardware-accelerated lexing/parsing and zero-copy source borrowing within output budgets.
- **Measured Performance (`examples/bench.rs`, i7-10700, `taskset -c 4`, `--release`, identical `out=` byte counts across all 16 workloads)**: `docx_200p` 0.170 → 0.032 ms (5.3×), `docx_2500p` 1.910 → 0.300 ms (6.4×), `docx_20000p` 15.825 → 2.635 ms (6.0×), `xlsx_200x6` 0.603 → 0.132 ms (4.6×), `xlsx_4000x8` 15.212 → 2.890 ms (5.3×), `xlsx_5k_rep_512B` 4.240 → 0.457 ms (9.3×), `xlsx_25000x4` 46.726 → 9.799 ms (4.8×), `pptx_60s` 0.507 → 0.239 ms (2.1×), `pptx_300s` 2.465 → 1.144 ms (2.2×), `media_40img` 2.720 → 0.425 ms (6.4×), `csv_10000r` 2.094 → 0.695 ms (3.0×), `csv_1M_rows` 97.313 → 37.287 ms (2.6×), `sqlite_4800r` 1.782 → 0.421 ms (4.2×), `zip_200f` 0.075 → 0.021 ms (3.6×), `tar_200f` 0.064 → 0.027 ms (2.4×), `nested_archive_400f` 0.270 → 0.066 ms (4.1×).

## 0.1.1 - 2026-11-14

- Verify ISO-3309 CRC-32 checksums on ZIP entry reads and normalize leading-slash/case lookup keys consistently in `Zip::open`.
- Reduce XLSX worksheet parsing allocations and memory overhead (`CellVal` compact indexing into contiguous shared/inline string storage, zero-alloc `General` numeric fast path, buffer reuse in `xml::Reader::text_until_end_into`, and streamed `md::Grid` rendering).
- Add UTF-8 and UTF-16 LE/BE BOM decoding for plain text, Markdown, subtitles, notebooks, source code, and CSV/TSV inputs.
- Tighten bounds and state cleanup on untrusted inputs: cap repeating OLE DIFAT chain expansion, bound TNEF/LZFU preallocation, enforce `Limits` inside 7z `EncodedHeader`, check `Limits::max_columns` / `checked_add` in SQLite records, check `Options::deadline` in `media_bytes`, and clear DBF memo TLS via a `Drop` guard on panic.
- Add `.gitattributes` to enforce LF line endings across platforms and expand `examples/bench.rs`, integration tests, and ignored fuzz targets.

## 0.1.0 - 2026-11-13

- Initial standalone MIT-licensed release extracted from PageSift (`pagesift-office`).
- Pure-Rust (`#![cfg_attr(not(test), forbid(unsafe_code))]`, `edition = "2024"`, MSRV `1.89`) document-to-Markdown conversion with self-written ZIP, XML, OLE/CFB, BIFF8, tar, LZMA/LZMA2, xz, bzip2, 7z, and SQLite readers.
- Supports modern Office (`docx`, `xlsx`, `xlsb`, `pptx`), legacy Office (`doc`, `xls`, `ppt`), OpenDocument (`odt`, `ods`, `odp`, `fodt`/`fods`/`fodp`/`fodg`), Korean office (`hwp`, `hwpx`), e-books (`epub`, `mobi`/`azw`/`azw3`, `fb2`), XML/text formats (`csv`/`tsv`, `rtf`, `wpd`, `docbook`, `jats`, `opml`, `svg`, `ipynb`, `srt`/`vtt`, `txt`, `md`, source code), email (`eml`, `mbox`, `msg`), tabular/database (`dbf`, `sqlite`), and archives (`zip`, `tar`, `gz`, `bz2`, `xz`, `zst`/`tzst`, `7z`).
- Content-first `Format::detect` with fallback to filename and MIME type, bounded `Limits` (ZIP bomb, cell/column, nesting depth, and `max_output_bytes`), cooperative `deadline`, embedded `media` / `media_bytes` inspection, and callback hooks (`Options::html`, `Options::member`).
- Optional default features: `syntax` ([`yolowsyntax`](https://crates.io/crates/yolowsyntax) `0.1.2` for structural code-outline splitting and symbol/import metadata extraction) and `zstd` ([`yolowzstd`](https://crates.io/crates/yolowzstd) `0.1.2` for Zstandard single-file and `.tar.zst` archive decompression).
