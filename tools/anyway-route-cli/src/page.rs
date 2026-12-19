// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The routing page's files, for the web listener (`anyway-route run --web <port> --page <dir>`):
//! read once from a directory at start and served from memory until the program ends (the
//! listener serves a fixed table; there is no file system behind it). Without `--page`, the
//! page built into the program ([`EMBEDDED`]).

use std::path::Path;

use anyway_control_net::web::File;

/// A file of the page larger than this is refused.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// At most this many files are read.
pub const MAX_FILES: usize = 256;
/// At most this many bytes in all.
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Folders below the page's directory are read this deep at most.
const MAX_DEPTH: usize = 8;
/// At most this many names (files, folders and others) are looked at in all.
const MAX_ENTRIES: usize = 4096;

/// The routing page built into the program, served without `--page`: what `scripts/page.sh
/// --embed` wrote to `tools/anyway-route-cli/page` (checked in; `scripts/page.sh --check`, run by
/// CI, builds it again from the source and fails when a byte differs), each file plain and
/// gzipped, as `load` serves a directory of them.
pub static EMBEDDED: [File; 10] = [
    File::new(
        "/anyway_control_web.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../page/anyway_control_web.js"),
    ),
    File::gzip(
        "/anyway_control_web.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../page/anyway_control_web.js.gz"),
    ),
    File::wasm(
        "/anyway_control_web_bg.wasm",
        include_bytes!("../page/anyway_control_web_bg.wasm"),
    ),
    File::wasm_gzip(
        "/anyway_control_web_bg.wasm",
        include_bytes!("../page/anyway_control_web_bg.wasm.gz"),
    ),
    File::new(
        "/index.html",
        "text/html; charset=utf-8",
        include_bytes!("../page/index.html"),
    ),
    File::gzip(
        "/index.html",
        "text/html; charset=utf-8",
        include_bytes!("../page/index.html.gz"),
    ),
    File::new(
        "/page.css",
        "text/css; charset=utf-8",
        include_bytes!("../page/page.css"),
    ),
    File::gzip(
        "/page.css",
        "text/css; charset=utf-8",
        include_bytes!("../page/page.css.gz"),
    ),
    File::new(
        "/page.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../page/page.mjs"),
    ),
    File::gzip(
        "/page.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../page/page.mjs.gz"),
    ),
];

/// The page as read: its files, and what was left out, for the start lines.
#[derive(Debug)]
pub struct Loaded {
    pub files: &'static [File],
    pub left_out: Vec<String>,
}

/// The type a file is served with, by its extension; None for one that is not served.
fn content_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        "woff2" => "font/woff2",
        _ => return None,
    })
}

/// A name the listener can serve as it is asked for: letters, digits, `.`, `_` and `-`, not
/// starting with a dot (a request path is matched exactly, with no decoding).
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `bytes` start as gzip does.
fn is_gzip(bytes: &[u8]) -> bool {
    bytes.len() >= 18 && bytes[..2] == [0x1f, 0x8b]
}

/// Reads the page in `dir`: every file below it (at most `MAX_DEPTH` folders down) whose name
/// is plain and whose type is known, served at its path from `dir` (`app/page.mjs` at
/// `/app/page.mjs`); a `name.gz` holding gzip is served at `name`, gzipped, beside `name` when
/// that exists too. It must hold `index.html`. Others are left out, and said; so are symbolic
/// links, which are not followed (a page is the files in its directory, and nothing else).
pub fn load(dir: &Path) -> Result<Loaded, String> {
    let mut walked = Walked::default();
    walk(dir, dir, "", 0, &mut walked)?;
    let Walked {
        mut found,
        mut left_out,
        ..
    } = walked;
    found.sort();
    let mut files = Vec::new();
    let mut total = 0u64;
    for (served, path) in found {
        let shown = path.display();
        let meta =
            std::fs::symlink_metadata(&path).map_err(|e| format!("cannot read {shown}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{shown} changed while the page was read"));
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(format!("{shown} is larger than {MAX_FILE_BYTES} bytes"));
        }
        total += meta.len();
        if total > MAX_TOTAL_BYTES {
            return Err(format!(
                "{} holds more than {MAX_TOTAL_BYTES} bytes to serve",
                dir.display()
            ));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {shown}: {e}"))?;
        let (at, gzip) = match served.strip_suffix(".gz") {
            Some(plain) if is_gzip(&bytes) => (plain.to_string(), true),
            Some(_) => {
                left_out.push(format!("{served} (not gzip)"));
                continue;
            }
            None => (served, false),
        };
        let Some(ty) = content_type(&at) else {
            left_out.push(format!("{at} (a type not served)"));
            continue;
        };
        // Read once, served until the program ends.
        let at: &'static str = Box::leak(at.into_boxed_str());
        let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        files.push(if gzip {
            File::gzip(at, ty, bytes)
        } else {
            File::new(at, ty, bytes)
        });
    }
    if !files.iter().any(|f| f.path == "/index.html") {
        return Err(format!("{} holds no index.html", dir.display()));
    }
    Ok(Loaded {
        files: Box::leak(files.into_boxed_slice()),
        left_out,
    })
}

/// What the walk found: the files to serve, what it left out, and how many names it looked at.
#[derive(Default)]
struct Walked {
    found: Vec<(String, std::path::PathBuf)>,
    left_out: Vec<String>,
    entries: usize,
}

/// Collects the files below `dir`, served under `prefix`; `top` is the page's directory. It
/// stops, refused, as soon as more than `MAX_FILES` files or `MAX_ENTRIES` names are found.
fn walk(top: &Path, dir: &Path, prefix: &str, depth: usize, w: &mut Walked) -> Result<(), String> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        w.entries += 1;
        if w.entries > MAX_ENTRIES {
            return Err(format!(
                "{} holds more than {MAX_ENTRIES} names to look at",
                top.display()
            ));
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let served = format!("{prefix}/{name}");
        if !plain_name(&name) {
            w.left_out
                .push(format!("{served} (a name the page cannot ask for)"));
            continue;
        }
        let path = entry.path();
        // Not followed: a link could serve a file from anywhere, or loop.
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            w.left_out
                .push(format!("{served} (a symbolic link, not followed)"));
        } else if meta.is_dir() {
            if depth >= MAX_DEPTH {
                w.left_out.push(format!("{served}/ (too deep)"));
            } else {
                walk(top, &path, &served, depth + 1, w)?;
            }
        } else if meta.is_file() {
            w.found.push((served, path));
            if w.found.len() > MAX_FILES {
                return Err(format!(
                    "{} holds more than {MAX_FILES} files to serve",
                    top.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The workspace's root, from this crate's.
    fn root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    /// FNV-1a, 64 bits, of `bytes` with each carriage return left out (a checkout on Windows
    /// may end lines with CR LF): enough to see a change, not a guard against a forgery.
    fn fnv(bytes: &[u8]) -> u64 {
        bytes
            .iter()
            .filter(|&&b| b != b'\r')
            .fold(0xcbf2_9ce4_8422_2325, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            })
    }

    /// Each package reached from `from` in a Cargo.lock's text, as "name version", sorted. A
    /// dependency is written "name" (one version locked) or "name version [(source)]".
    fn lock_graph(lock: &str, from: &str) -> Vec<String> {
        // (name, version, dependencies) of each [[package]].
        let mut packages: Vec<(String, String, Vec<String>)> = Vec::new();
        let mut in_deps = false;
        for line in lock.lines().map(str::trim) {
            let quoted = |l: &str, key: &str| {
                l.strip_prefix(key)
                    .and_then(|r| r.trim().strip_prefix('='))
                    .map(|v| v.trim().trim_matches('"').to_string())
            };
            if line == "[[package]]" {
                packages.push(Default::default());
                in_deps = false;
            } else if let Some(p) = packages.last_mut() {
                if in_deps {
                    if line == "]" {
                        in_deps = false;
                    } else {
                        p.2.push(line.trim_end_matches(',').trim_matches('"').to_string());
                    }
                } else if let Some(n) = quoted(line, "name") {
                    p.0 = n;
                } else if let Some(v) = quoted(line, "version") {
                    p.1 = v;
                } else if line.starts_with("dependencies") {
                    in_deps = !line.ends_with(']');
                }
            }
        }
        let find = |dep: &str| {
            let mut words = dep.split(' ');
            let name = words.next().unwrap_or_default();
            let version = words.next();
            packages
                .iter()
                .position(|p| p.0 == name && version.is_none_or(|v| p.1 == v))
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut todo: Vec<usize> = find(from).into_iter().collect();
        while let Some(i) = todo.pop() {
            if seen.insert(i) {
                todo.extend(packages[i].2.iter().filter_map(|d| find(d)));
            }
        }
        let mut out: Vec<String> = seen
            .into_iter()
            .map(|i| format!("{} {}", packages[i].0, packages[i].1))
            .collect();
        out.sort();
        out
    }

    /// What `page-inputs.txt` holds for the workspace at `root` now.
    fn page_inputs(root: &std::path::Path) -> String {
        let read = |p: &str| std::fs::read(root.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
        let script = read("scripts/page.sh");
        let script_text = String::from_utf8_lossy(&script);
        let toolchain = script_text
            .lines()
            .find_map(|l| l.trim().strip_prefix("toolchain=\"${PAGE_TOOLCHAIN:-"))
            .and_then(|r| r.split('}').next())
            .unwrap_or("?");
        let mut out = String::from(
            "# What tools/anyway-route-cli/page was built from (written by scripts/page.sh --embed;\n\
             # checked by cargo test, page::tests::the_embedded_page_records_what_it_was_built_from).\n",
        );
        out.push_str(&format!("toolchain {toolchain}\n"));
        for file in [
            "scripts/page.sh",
            "tools/anyway-route-page/Cargo.toml",
            "tools/anyway-route-page/src/lib.rs",
        ] {
            out.push_str(&format!("fnv64 {:016x} {file}\n", fnv(&read(file))));
        }
        let lock = String::from_utf8(read("Cargo.lock")).unwrap();
        for package in lock_graph(&lock, "anyway-route-page") {
            // The page crate's own version moves with every release and is not built in.
            if !package.starts_with("anyway-route-page ") {
                out.push_str(&format!("lock {package}\n"));
            }
        }
        // And what was built from them, as built into this program.
        for file in &EMBEDDED {
            let name = format!("{}{}", &file.path[1..], if file.gzip { ".gz" } else { "" });
            out.push_str(&format!("built {:016x} {name}\n", fnv(file.bytes)));
        }
        out
    }

    /// The record of what the embedded WebAssembly module and its glue were built from, as
    /// scripts/page.sh --embed wrote it (`page-inputs.txt`): the toolchain page.sh names, a hash
    /// of page.sh and of the page crate's files, and each package of the page crate's graph
    /// in Cargo.lock, by name and version (wasm-bindgen among them, whose CLI writes the glue);
    /// and a hash of each file built into the program. A change to any input without --embed,
    /// or to a built file by hand, fails this test. That the bytes are the ones built from the
    /// inputs is what page.sh --check proves (CI's page job), by building them; the hash here
    /// only sees a change (it is not a guard against a forgery).
    #[test]
    fn the_embedded_page_records_what_it_was_built_from() {
        let now = page_inputs(&root());
        let path = root().join("tools/anyway-route-cli/page-inputs.txt");
        if std::env::var_os("ANYWAY_ROUTE_WRITE_PAGE_INPUTS").is_some() {
            std::fs::write(&path, &now).unwrap();
        }
        let recorded = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            recorded == now,
            "the page's build inputs changed since scripts/page.sh --embed: run it and commit \
             tools/anyway-route-cli/page and page-inputs.txt\n--- recorded\n{recorded}--- now\n{now}"
        );
    }

    #[test]
    fn the_page_crates_graph_is_read_from_the_lock_file() {
        let lock = r#"
[[package]]
name = "anyway-route-page"
version = "0.1.0"
dependencies = [
 "web 2.0.0",
]

[[package]]
name = "web"
version = "1.0.0"

[[package]]
name = "web"
version = "2.0.0"
dependencies = [
 "bindgen",
 "leaf 0.3.0 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "bindgen"
version = "0.2.0"

[[package]]
name = "leaf"
version = "0.3.0"

[[package]]
name = "unrelated"
version = "9.0.0"
"#;
        assert_eq!(
            lock_graph(lock, "anyway-route-page"),
            [
                "anyway-route-page 0.1.0",
                "bindgen 0.2.0",
                "leaf 0.3.0",
                "web 2.0.0"
            ]
        );
    }

    #[test]
    fn the_embedded_page_is_built_from_this_source() {
        // The page's own files, byte for byte; the WebAssembly module and its glue are checked by
        // scripts/page.sh --check, which builds them (CI).
        for (path, source) in [
            (
                "/index.html",
                &include_bytes!("../../../page/index.html")[..],
            ),
            ("/page.css", include_bytes!("../../../page/page.css")),
            ("/page.mjs", include_bytes!("../../../page/page.mjs")),
        ] {
            let plain = EMBEDDED
                .iter()
                .find(|f| f.path == path && !f.gzip)
                .unwrap_or_else(|| panic!("{path} is embedded"));
            assert!(
                plain.bytes == source,
                "{path} differs from page/: run scripts/page.sh --embed"
            );
        }
    }

    #[test]
    fn the_embedded_page_has_each_file_plain_and_gzipped() {
        let paths = [
            "/anyway_control_web.js",
            "/anyway_control_web_bg.wasm",
            "/index.html",
            "/page.css",
            "/page.mjs",
        ];
        assert_eq!(EMBEDDED.len(), 2 * paths.len());
        for path in paths {
            let plain = EMBEDDED.iter().find(|f| f.path == path && !f.gzip);
            let gzip = EMBEDDED.iter().find(|f| f.path == path && f.gzip);
            let (plain, gzip) = (plain.expect(path), gzip.expect(path));
            assert_eq!(Some(plain.content_type), content_type(path), "{path}");
            assert_eq!(plain.content_type, gzip.content_type, "{path}");
            assert!(is_gzip(gzip.bytes), "{path}.gz is gzip");
            assert!(gzip.bytes.len() < plain.bytes.len(), "{path}");
        }
    }

    #[test]
    fn the_embedded_page_loads_the_module_it_carries() {
        let page = EMBEDDED.iter().find(|f| f.path == "/page.mjs").unwrap();
        let text = std::str::from_utf8(page.bytes).unwrap();
        assert!(
            text.contains("\"./anyway_control_web.js\""),
            "page.mjs imports the glue"
        );
    }

    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir(tag: &str, files: &[(&str, &[u8])]) -> Dir {
        let d =
            std::env::temp_dir().join(format!("anyway-route-page-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for (name, bytes) in files {
            let path = d.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        Dir(d)
    }

    fn find(loaded: &Loaded, path: &str) -> Vec<File> {
        loaded
            .files
            .iter()
            .filter(|f| f.path == path)
            .copied()
            .collect()
    }

    /// A gzip member of an empty file: header, empty deflate block, CRC and size.
    const EMPTY_GZIP: &[u8] = &[
        0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    #[test]
    fn a_page_is_read_with_its_types_and_folders() {
        let d = dir(
            "types",
            &[
                ("index.html", b"<!doctype html>"),
                ("page.css", b"body{}"),
                ("page.mjs", b"export {}"),
                ("pkg/anyway_control_web_bg.wasm", b"\0asm"),
                ("pkg/anyway_control_web.js", b"export {}"),
            ],
        );
        let loaded = load(&d.0).unwrap();
        assert!(loaded.left_out.is_empty(), "{:?}", loaded.left_out);
        let paths: Vec<&str> = loaded.files.iter().map(|f| f.path).collect();
        assert_eq!(
            paths,
            [
                "/index.html",
                "/page.css",
                "/page.mjs",
                "/pkg/anyway_control_web.js",
                "/pkg/anyway_control_web_bg.wasm"
            ]
        );
        let wasm = find(&loaded, "/pkg/anyway_control_web_bg.wasm")[0];
        assert_eq!(wasm.content_type, "application/wasm");
        assert_eq!(wasm.bytes, b"\0asm");
        assert!(!wasm.gzip);
        assert_eq!(
            find(&loaded, "/page.mjs")[0].content_type,
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            find(&loaded, "/index.html")[0].content_type,
            "text/html; charset=utf-8"
        );
    }

    #[test]
    fn a_gzipped_file_is_served_at_its_plain_name_beside_the_plain_one() {
        let d = dir(
            "gzip",
            &[
                ("index.html", b"<!doctype html>"),
                ("app.wasm", b"\0asm"),
                ("app.wasm.gz", EMPTY_GZIP),
                ("broken.js.gz", b"not gzip at all, but long"),
            ],
        );
        let loaded = load(&d.0).unwrap();
        let both = find(&loaded, "/app.wasm");
        assert_eq!(both.len(), 2);
        assert!(both.iter().any(|f| f.gzip && f.bytes == EMPTY_GZIP));
        assert!(both.iter().any(|f| !f.gzip && f.bytes == b"\0asm"));
        assert!(both.iter().all(|f| f.content_type == "application/wasm"));
        assert!(find(&loaded, "/broken.js").is_empty());
        assert_eq!(loaded.left_out, ["/broken.js.gz (not gzip)"]);
    }

    #[test]
    fn hidden_odd_and_unknown_files_are_left_out() {
        let d = dir(
            "odd",
            &[
                ("index.html", b"<!doctype html>"),
                (".secret", b"x"),
                (".git/config", b"x"),
                ("with space.css", b"x"),
                ("notes.md", b"x"),
            ],
        );
        let loaded = load(&d.0).unwrap();
        let paths: Vec<&str> = loaded.files.iter().map(|f| f.path).collect();
        assert_eq!(paths, ["/index.html"]);
        let mut said = loaded.left_out.clone();
        said.sort();
        assert_eq!(
            said,
            [
                "/notes.md (a type not served)",
                "/with space.css (a name the page cannot ask for)"
            ]
        );
    }

    #[test]
    fn a_page_without_index_html_or_a_folder_that_is_not_there_is_refused() {
        let d = dir("noindex", &[("page.css", b"body{}")]);
        let e = load(&d.0).expect_err("refused");
        assert!(e.ends_with("holds no index.html"), "{e}");
        let gone = d.0.join("not-there");
        let e = load(&gone).expect_err("refused");
        assert!(e.starts_with("cannot read "), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_not_followed() {
        let outside = dir("outside", &[("secret.txt", b"not for the page")]);
        let d = dir("links", &[("index.html", b"<p>page</p>")]);
        std::os::unix::fs::symlink(outside.0.join("secret.txt"), d.0.join("secret.txt")).unwrap();
        std::os::unix::fs::symlink(&outside.0, d.0.join("elsewhere")).unwrap();
        // A folder that links to itself: never walked.
        std::os::unix::fs::symlink(&d.0, d.0.join("again")).unwrap();
        let loaded = load(&d.0).unwrap();
        let paths: Vec<&str> = loaded.files.iter().map(|f| f.path).collect();
        assert_eq!(paths, ["/index.html"]);
        let mut left_out = loaded.left_out.clone();
        left_out.sort();
        assert_eq!(
            left_out,
            [
                "/again (a symbolic link, not followed)",
                "/elsewhere (a symbolic link, not followed)",
                "/secret.txt (a symbolic link, not followed)",
            ]
        );
    }

    #[test]
    fn too_many_files_are_refused_as_they_are_found() {
        let names: Vec<String> = (0..=MAX_FILES).map(|i| format!("f{i}.txt")).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
        let d = dir("many", &files);
        let e = load(&d.0).expect_err("refused");
        assert!(
            e.ends_with(&format!("holds more than {MAX_FILES} files to serve")),
            "{e}"
        );
    }
}
