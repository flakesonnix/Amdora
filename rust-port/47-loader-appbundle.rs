// Slice 47: .app bundle resolution (C: `resolve_app_path`, called
// `app_executable_path` in the task brief) for an arm64 Mach-O.
//
// C sources ported:
//   - src/main.c:31-36   read_all_file(): slurp a whole file (the
//                        Info.plist), NUL-terminated; NULL on any failure.
//   - src/main.c:37      be_int(): big-endian integer of n bytes.
//   - src/main.c:38-45   bplist_read_string(): one ASCII (type 5) or
//                        UTF-16BE (type 6) string object out of a binary
//                        plist, honouring the caller's fixed buffer size.
//   - src/main.c:46-72   plist_exec_bplist(): minimal binary-plist reader
//                        sufficient for CFBundleExecutable — trailer ->
//                        offset table -> top object (must be a dict) ->
//                        key/value refs -> string objects.
//   - src/main.c:73-79   plist_exec_xml(): simple tag scan of an XML
//                        plist for CFBundleExecutable's <string> value.
//   - src/main.c:80-99   resolve_app_path(): non-directory (or stat
//                        failure) passes through unchanged; a directory
//                        is resolved via Contents/Info.plist (binary if
//                        it starts "bplist00", else XML) to
//                        Contents/MacOS/<CFBundleExecutable>, falling back
//                        to Contents/MacOS/<bundle basename minus .app>
//                        when that file exists, else NULL + a stderr line
//                        (main() then exits 126, src/main.c:208-209).
//
// Fallback behaviour is preserved exactly, including the asymmetries:
//   - a CFBundleExecutable found in the plist is trusted WITHOUT an
//     existence check (main.c:90), but the basename fallback candidate
//     is only returned if it exists (main.c:96);
//   - a missing/unreadable/unparseable Info.plist still reaches the
//     basename fallback (main.c:87-88);
//   - the ".app" suffix is stripped only when the basename is longer
//     than 4 chars (`nl > 4`, main.c:94), so a bundle literally named
//     ".app" keeps its name;
//   - trailing '/'s are stripped from the directory, but a lone "/"
//     is kept (main.c:84), base of "/" is "", root paths render with
//     the resulting double slash;
//   - in the binary reader, finding the key breaks the scan even if
//     reading its value fails (main.c:64-67), yielding no executable.
//
// TODOs / things deliberately preserved from C, not "fixed":
//   - Integration: C takes/returns `const char *`; this slice takes
//     `&Path` and returns `Option<PathBuf>` (None == C NULL, which the
//     caller maps to exit 126). Slice 48 expects resolve_app_path() to
//     stay with its caller (src/main.c:80-99,205-210); wire it there.
//     `app_executable_path` is provided as an alias for the C name.
//   - Deduplicate `read_all_file`/`be_int` if a shared loader slice
//     defines them; every slice currently carries its own copies.
//   - Fixed C buffers: the 128-byte key / 512-byte value caps of
//     bplist_read_string and the <512-length rule of plist_exec_xml
//     ARE preserved (as constants below). The 4096-byte snprintf
//     truncation of dir/plist/candidate paths and the 512-byte name
//     truncation (main.c:83-95) are NOT reproduced — Rust Strings
//     grow. Unreachable for a stat-able directory under PATH_MAX,
//     but revisit if the integrator wants byte-exact truncation.
//   - Bounds/overflow: C reads the dict's extended-count object and
//     its bytes unchecked (main.c:56) and wraps on overflow in
//     `offtab+numobj*offsz` (:51), `pos+count*2*refsz` (:57) and
//     `pos+len*2` (:43). Here those are checked and yield None
//     instead of UB/garbage/wrapped reads; well-formed plists are
//     unaffected. The extended-length marker's type nibble is
//     ignored exactly as in C (only the low nibble, the byte count
//     power, is used — main.c:41,56).
//   - Encoding: C copies string bytes verbatim; here an ASCII/XML
//     string that is not valid UTF-8 yields None. UTF-16BE units
//     >= 128 become '?' one per unit, surrogate pairs included,
//     exactly as C (main.c:43) — no combining. Embedded NULs
//     truncate the result, matching the C strcmp/strdup/snprintf
//     downstream semantics (the XML length check still applies to
//     the full pre-'<' span, before truncation, as in C).
//   - read_all_file() keeps C's seek-to-end sizing + exact-size read
//     (main.c:33-34) rather than fs::read; the +1 NUL terminator
//     exists only so C's strstr() can scan XML, and is unnecessary
//     for slice searches here. A directory: File::open succeeds on
//     Unix but the read fails, giving None as in C.
//   - resolve_app_path() stats the original &Path (symlinks
//     followed, as stat()), but builds the candidate strings from
//     to_string_lossy() — a non-UTF-8 directory path therefore
//     loses bytes (non-directory pass-through is exact). The
//     fallback existence test is metadata().is_ok() in place of
//     access(F_OK) (dangling-symlink/permission edges may differ).
//   - plist_exec_xml() is the C tag scan, bugs included: the first
//     "<string>" after the first "CFBundleExecutable" substring
//     anywhere (main.c:74-75), no XML parsing, no entity decoding,
//     no whitespace trimming; if the value is missing or not a
//     <string>, a later key's string is picked up, as in C.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// C key buffer size in `plist_exec_bplist` (`char key[128]`, main.c:63):
/// a key string of this length or more is rejected by
/// `bplist_read_string`.
pub const BPLIST_KEY_BUF_SZ: usize = 128;
/// C value buffer size in `plist_exec_bplist` (`char val[512]`,
/// main.c:65): a value string of this length or more is rejected.
pub const BPLIST_VAL_BUF_SZ: usize = 512;
/// C length limit in `plist_exec_xml` (`len >= 512` rejected,
/// main.c:77).
pub const XML_EXEC_MAX_LEN: usize = 512;

/// `read_all_file()` (main.c:31-36): read exactly the file's current
/// size (after seeking to the end), or `None` on any failure —
/// open, seek, or a short read (the file shrank mid-read).
pub fn read_all_file(path: &Path) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let sz = f.seek(SeekFrom::End(0)).ok()?;
    f.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = vec![0u8; sz as usize];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// `be_int()` (main.c:37): fold `bytes` into a big-endian `u64`;
/// bytes beyond the low 64 bits shift out, as in C's `uint64_t`.
pub fn be_int(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0u64, |v, &b| (v << 8) | u64::from(b))
}

/// `be_int` at a checked offset/length within `data`.
fn be_int_at(data: &[u8], off: usize, n: usize) -> Option<u64> {
    let end = off.checked_add(n)?;
    data.get(off..end).map(be_int)
}

/// Truncate at the first NUL, matching C's `strcmp`/`strdup`/`%s`
/// view of the fixed buffers `bplist_read_string`/`plist_exec_xml`
/// write into.
fn truncate_at_nul(mut s: String) -> String {
    if let Some(i) = s.find('\0') {
        s.truncate(i);
    }
    s
}

/// `bplist_read_string()` (main.c:38-45): read the string object at
/// `off` in binary plist `data`, rejecting lengths `>= bufsz` (the
/// C destination buffer sizes). Type 5 (ASCII) is copied verbatim
/// (UTF-8 validated here); type 6 (UTF-16BE) maps each unit `< 128`
/// to its char and every other unit to `'?'`. An extended length
/// (`info == 15`) is read from the following int object, whose type
/// nibble C ignores. Any other type, truncation, or overflow is
/// `None`.
pub fn bplist_read_string(data: &[u8], off: usize, bufsz: usize) -> Option<String> {
    if off >= data.len() {
        return None;
    }
    let marker = data[off];
    let typ = marker >> 4;
    let info = marker & 0x0f;
    let mut pos = off + 1;
    let mut len = u64::from(info);
    if info == 15 {
        if pos >= data.len() {
            return None;
        }
        let m2 = data[pos];
        pos += 1;
        let nb = 1usize << (m2 & 0x0f);
        len = be_int_at(data, pos, nb)?;
        pos = pos.checked_add(nb)?;
    }
    if len >= bufsz as u64 {
        return None;
    }
    let len = usize::try_from(len).ok()?;
    match typ {
        // ASCII string.
        5 => {
            let end = pos.checked_add(len)?;
            let bytes = data.get(pos..end)?;
            let s = String::from_utf8(bytes.to_vec()).ok()?;
            Some(truncate_at_nul(s))
        }
        // UTF-16BE string: one output char per unit, '?' above 127.
        6 => {
            let byte_len = len.checked_mul(2)?;
            let end = pos.checked_add(byte_len)?;
            data.get(pos..end)?;
            let mut s = String::with_capacity(len);
            for i in 0..len {
                let c = u16::from_be_bytes([data[pos + 2 * i], data[pos + 2 * i + 1]]);
                s.push(if c < 128 { c as u8 as char } else { '?' });
            }
            Some(truncate_at_nul(s))
        }
        _ => None,
    }
}

/// `plist_exec_bplist()` (main.c:46-72): extract `CFBundleExecutable`
/// from a binary plist. Only the top object is considered and it
/// must be a dict (type 0xD); its key/value refs are scanned in
/// order. Finding the key ends the scan even if its value cannot
/// be read as a string, exactly as the C `break` does.
pub fn plist_exec_bplist(data: &[u8]) -> Option<String> {
    if data.len() < 40 || !data.starts_with(b"bplist00") {
        return None;
    }
    let tr = &data[data.len() - 32..];
    let offsz = tr[6] as usize;
    let refsz = tr[7] as usize;
    let numobj = be_int(&tr[8..16]);
    let top = be_int(&tr[16..24]);
    let offtab = be_int(&tr[24..32]);
    if offsz == 0 || refsz == 0 {
        return None;
    }
    // C: offtab+numobj*(uint64_t)offsz>sz || top>=numobj (checked here).
    let off_end = offtab.checked_add(numobj.checked_mul(offsz as u64)?)?;
    if off_end > data.len() as u64 || top >= numobj {
        return None;
    }
    // BP_OFF(idx): file offset of object idx via the offset table.
    let offset_of = |idx: u64| -> Option<usize> {
        let start = offtab.checked_add(idx.checked_mul(offsz as u64)?)?;
        let start = usize::try_from(start).ok()?;
        let v = be_int_at(data, start, offsz)?;
        usize::try_from(v).ok()
    };

    let toff = offset_of(top)?;
    if toff >= data.len() {
        return None;
    }
    let marker = data[toff];
    if marker >> 4 != 0xD {
        return None;
    }
    let info = marker & 0x0f;
    let mut pos = toff + 1;
    let mut count = u64::from(info);
    if info == 15 {
        // Extended count. C dereferences d[pos++] and the int bytes
        // with no bounds check (main.c:56); checked here instead.
        if pos >= data.len() {
            return None;
        }
        let m2 = data[pos];
        pos += 1;
        let nb = 1usize << (m2 & 0x0f);
        count = be_int_at(data, pos, nb)?;
        pos = pos.checked_add(nb)?;
    }
    // The key/value ref pairs must lie inside the file (main.c:57).
    let refs_bytes = count.checked_mul(2)?.checked_mul(refsz as u64)?;
    if u64::try_from(pos).ok()?.checked_add(refs_bytes)? > data.len() as u64 {
        return None;
    }

    let mut result: Option<String> = None;
    for i in 0..count {
        let iu = i as usize;
        let kref = match be_int_at(data, pos + iu * refsz, refsz) {
            Some(v) => v,
            None => continue,
        };
        let vref = match be_int_at(data, pos + (count as usize + iu) * refsz, refsz) {
            Some(v) => v,
            None => continue,
        };
        if kref >= numobj || vref >= numobj {
            continue;
        }
        let koff = match offset_of(kref) {
            Some(v) => v,
            None => continue,
        };
        let is_key =
            bplist_read_string(data, koff, BPLIST_KEY_BUF_SZ).as_deref() == Some("CFBundleExecutable");
        if is_key {
            if let Some(voff) = offset_of(vref) {
                if let Some(val) = bplist_read_string(data, voff, BPLIST_VAL_BUF_SZ) {
                    result = Some(val);
                }
            }
            // C breaks whether or not the value read succeeded.
            break;
        }
    }
    result
}

/// First position of `needle` in `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `plist_exec_xml()` (main.c:73-79): find "CFBundleExecutable",
/// then the next "<string>", then take everything up to the next
/// '<'. Empty values and values of 512+ bytes are rejected. Works
/// on raw bytes (C scans the NUL-terminated file buffer with
/// strstr/strchr). No entity decoding or trimming, as in C.
pub fn plist_exec_xml(data: &[u8]) -> Option<String> {
    let k = find_subslice(data, b"CFBundleExecutable")?;
    let v = k + find_subslice(&data[k..], b"<string>")? + 8;
    let rest = &data[v..];
    let end = rest.iter().position(|&b| b == b'<')?;
    let value = &rest[..end];
    if value.is_empty() || value.len() >= XML_EXEC_MAX_LEN {
        return None;
    }
    let s = String::from_utf8(value.to_vec()).ok()?;
    Some(truncate_at_nul(s))
}

/// `resolve_app_path()` (main.c:80-99): if `path` is not a directory
/// (or cannot be stat'ed), return it unchanged. For a directory,
/// read `<dir>/Contents/Info.plist` — binary plist if it starts
/// with "bplist00", XML otherwise — and return
/// `<dir>/Contents/MacOS/<CFBundleExecutable>` unchecked. Failing
/// that, return `<dir>/Contents/MacOS/<basename>` (basename with a
/// trailing ".app" stripped when longer than 4 chars) if it exists.
/// Otherwise print C's diagnostic to stderr and return `None`.
/// Trailing slashes are stripped from `dir` first, keeping a lone
/// "/".
pub fn resolve_app_path(path: &Path) -> Option<PathBuf> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => {}
        _ => return Some(path.to_path_buf()),
    }

    let mut dir = path.to_string_lossy().into_owned();
    while dir.len() > 1 && dir.ends_with('/') {
        dir.pop();
    }

    let plist = format!("{dir}/Contents/Info.plist");
    let execname = read_all_file(Path::new(&plist)).and_then(|pd| {
        if pd.len() >= 8 && pd.starts_with(b"bplist00") {
            plist_exec_bplist(&pd)
        } else {
            plist_exec_xml(&pd)
        }
    });
    if let Some(execname) = execname {
        // No existence check, as in C (main.c:90).
        return Some(PathBuf::from(format!("{dir}/Contents/MacOS/{execname}")));
    }

    // Fallback: <BundleName>.app -> Contents/MacOS/<BundleName>.
    let base = match dir.rfind('/') {
        Some(i) => &dir[i + 1..],
        None => &dir[..],
    };
    let mut name = base.to_owned();
    if name.len() > 4 && name.ends_with(".app") {
        name.truncate(name.len() - 4);
    }
    let cand = format!("{dir}/Contents/MacOS/{name}");
    if std::fs::metadata(&cand).is_ok() {
        return Some(PathBuf::from(cand));
    }

    eprintln!(
        "tl-run: {} is a bundle but no CFBundleExecutable found in Contents/Info.plist",
        path.display()
    );
    None
}

/// Alias under the brief's name for C's `resolve_app_path`.
pub fn app_executable_path(path: &Path) -> Option<PathBuf> {
    resolve_app_path(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn be_int_folds_big_endian() {
        assert_eq!(be_int(&[]), 0);
        assert_eq!(be_int(&[0x01, 0x00]), 256);
        assert_eq!(be_int(&[0xff; 8]), u64::MAX);
        // Bytes past the low 64 bits shift out, as in C.
        assert_eq!(be_int(&[0xaa, 0x01, 0x00]), 0xaa0100);
    }

    #[test]
    fn xml_scan_finds_string_after_key() {
        let xml = b"<plist><dict><key>CFBundleExecutable</key>\
                    <string>MyApp</string></dict></plist>";
        assert_eq!(plist_exec_xml(xml).as_deref(), Some("MyApp"));
        // No key, missing <string>, empty value: all None, as in C.
        assert_eq!(plist_exec_xml(b"<string>MyApp</string>"), None);
        assert_eq!(plist_exec_xml(b"CFBundleExecutable</dict>"), None);
        assert_eq!(plist_exec_xml(b"CFBundleExecutable<string></string>"), None);
    }

    /// Minimal bplist: dict{ "CFBundleExecutable" -> "MyApp" }.
    fn minimal_bplist() -> Vec<u8> {
        let mut v = b"bplist00".to_vec(); // header, 8 bytes
        v.extend_from_slice(&[0xD1, 1, 2]); // @8: dict, 1 pair, refs 1,2
        v.extend_from_slice(&[0x5F, 0x10, 18]); // @11: str, ext len 18
        v.extend_from_slice(b"CFBundleExecutable"); // @14..32
        v.extend_from_slice(&[0x55]); // @32: str len 5
        v.extend_from_slice(b"MyApp"); // @33..38
        let offtab = v.len() as u64; // 38
        v.extend_from_slice(&[8, 11, 32]); // offset table, 1 byte each
        v.extend_from_slice(&[0u8; 6]); // trailer: padding
        v.push(1); // offsetIntSize
        v.push(1); // objectRefSize
        v.extend_from_slice(&3u64.to_be_bytes()); // numObjects
        v.extend_from_slice(&0u64.to_be_bytes()); // topObject
        v.extend_from_slice(&offtab.to_be_bytes());
        v
    }

    #[test]
    fn bplist_dict_lookup() {
        let data = minimal_bplist();
        assert_eq!(plist_exec_bplist(&data).as_deref(), Some("MyApp"));
        assert_eq!(plist_exec_bplist(&data[..8]), None);
        let mut bad = minimal_bplist();
        bad[3] = b'x';
        assert_eq!(plist_exec_bplist(&bad), None);
    }

    #[test]
    fn bplist_utf16_units_above_127_become_question_mark() {
        // Type 6, len 3: 'A' (0x0041), 'e-acute' (0x00E9), 'B' (0x0042).
        let data = [0x63u8, 0x00, b'A', 0x00, 0xE9, 0x00, b'B'];
        assert_eq!(bplist_read_string(&data, 0, 512).as_deref(), Some("A?B"));
        // len >= bufsz is rejected, as in C.
        assert_eq!(bplist_read_string(&data, 0, 3), None);
    }

    fn temp_bundle(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("tl-slice47-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn non_directory_passes_through() {
        let missing = Path::new("/nonexistent-tl-slice47/nope.app");
        assert_eq!(resolve_app_path(missing), Some(missing.to_path_buf()));
    }

    #[test]
    fn xml_plist_executable_returned_unchecked() {
        let bundle = temp_bundle("Xml.app");
        let macos = bundle.join("Contents").join("MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::write(
            bundle.join("Contents").join("Info.plist"),
            b"<plist><dict><key>CFBundleExecutable</key>\
              <string>XmlApp</string></dict></plist>",
        )
        .unwrap();
        // Trailing slash is stripped; no existence check on XmlApp.
        let with_slash = format!("{}/", bundle.display());
        let got = resolve_app_path(Path::new(&with_slash)).unwrap();
        assert_eq!(got, bundle.join("Contents/MacOS/XmlApp"));
        let _ = fs::remove_dir_all(&bundle);
    }

    #[test]
    fn binary_plist_executable_returned() {
        let bundle = temp_bundle("Bin.app");
        let contents = bundle.join("Contents");
        fs::create_dir_all(&contents).unwrap();
        fs::write(contents.join("Info.plist"), minimal_bplist()).unwrap();
        let got = resolve_app_path(&bundle).unwrap();
        assert_eq!(got, bundle.join("Contents/MacOS/MyApp"));
        let _ = fs::remove_dir_all(&bundle);
    }

    #[test]
    fn basename_fallback_requires_existing_file() {
        let bundle = temp_bundle("Fallback.app");
        let macos = bundle.join("Contents").join("MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::write(macos.join("Fallback"), b"").unwrap();
        // No Info.plist: ".app" stripped, candidate exists -> returned.
        assert_eq!(
            resolve_app_path(&bundle),
            Some(bundle.join("Contents/MacOS/Fallback"))
        );
        let _ = fs::remove_dir_all(&bundle);
        // A basename of exactly ".app" (len == 4) is not stripped,
        // per `nl > 4` in C: the ".app" file inside MacOS is the
        // candidate, not the (existing) MacOS directory itself.
        let mut parent = std::env::temp_dir();
        parent.push(format!("tl-slice47-test-{}-parent", std::process::id()));
        let _ = fs::remove_dir_all(&parent);
        let dotapp_bundle = parent.join(".app");
        let dot_macos = dotapp_bundle.join("Contents/MacOS");
        fs::create_dir_all(&dot_macos).unwrap();
        fs::write(dot_macos.join(".app"), b"").unwrap();
        assert_eq!(
            resolve_app_path(&dotapp_bundle),
            Some(dotapp_bundle.join("Contents/MacOS/.app"))
        );
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn bundle_without_any_executable_is_none() {
        let bundle = temp_bundle("Empty.app");
        fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        assert_eq!(resolve_app_path(&bundle), None);
        let _ = fs::remove_dir_all(&bundle);
    }
}
