//! Embedded static asset table (ADR-0028 D3).
//!
//! Generated shape: one [`Asset`] per committed front-end file, bytes pulled in
//! with `include_bytes!` and a SHA-256 recorded next to it. There is no
//! `build.rs` that runs Node; lane C regenerates this table from the Vite
//! output and CI-equivalent checks compare the digests (the unit test below
//! recomputes them). Paths are relative to the site root, exactly as served.

/// One embedded file.
#[derive(Debug, Clone, Copy)]
pub struct Asset {
    /// Path relative to the site root, without a leading slash.
    pub path: &'static str,
    pub content_type: &'static str,
    /// Lowercase hex SHA-256 of `bytes`.
    pub sha256: &'static str,
    pub bytes: &'static [u8],
}

/// The page served at `/` and `/index.html`.
pub const INDEX_PATH: &str = "index.html";

/// Placeholder bundle so the HTTP layer is testable before the real front end
/// (lane C) lands. Replace wholesale; keep `index.html` present.
pub const ASSETS: &[Asset] = &[
    Asset {
        path: "index.html",
        content_type: "text/html; charset=utf-8",
        sha256: "6c8567cb3205259547bb391240847b0c7b3c79bb87589342810306e973e6432c",
        bytes: include_bytes!("../assets/index.html"),
    },
    Asset {
        path: "assets/placeholder.css",
        content_type: "text/css; charset=utf-8",
        sha256: "2962b955b6555f16d7c88fb953cd750aa33acd50d57e528478970e3b531ad0cb",
        bytes: include_bytes!("../assets/assets/placeholder.css"),
    },
    Asset {
        path: "assets/placeholder.js",
        content_type: "text/javascript; charset=utf-8",
        sha256: "de90ccaae3d97cbd548c7e9ba2f96d711d79fe532adfe842c3b81dea9a351aee",
        bytes: include_bytes!("../assets/assets/placeholder.js"),
    },
];

/// Exact-match lookup; the table is the only thing that can be served, so
/// there is no filesystem path to traverse.
pub fn find<'a>(table: &'a [Asset], path: &str) -> Option<&'a Asset> {
    table.iter().find(|a| a.path == path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn recorded_digests_match_embedded_bytes() {
        for a in ASSETS {
            assert_eq!(hex(a.bytes), a.sha256, "{}", a.path);
        }
    }

    #[test]
    fn table_has_index_and_unique_paths() {
        assert!(find(ASSETS, INDEX_PATH).is_some());
        let mut paths: Vec<_> = ASSETS.iter().map(|a| a.path).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), ASSETS.len());
    }

    #[test]
    fn placeholder_loads_nothing_remote() {
        for a in ASSETS {
            let text = std::str::from_utf8(a.bytes).expect("utf8");
            assert!(!text.contains("http://") && !text.contains("https://"));
        }
    }

    #[test]
    fn lookup_is_exact_so_traversal_finds_nothing() {
        assert!(find(ASSETS, "../Cargo.toml").is_none());
        assert!(find(ASSETS, "assets/../index.html").is_none());
        assert!(find(ASSETS, "/index.html").is_none());
    }
}
