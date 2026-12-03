//! Embedded static asset table (ADR-0028 D3).
//!
//! One [`Asset`] per committed front-end file, bytes pulled in with
//! `include_bytes!` and a SHA-256 recorded next to it, in the generated
//! `assets_table.rs`. There is no `build.rs` that runs Node:
//! `scripts/local-ui-assets.py generate` rebuilds the Vite app and rewrites
//! the table, and `... check` rebuilds and fails on any digest difference (the
//! unit test below recomputes the digests too). Paths are relative to the site
//! root, exactly as served.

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

pub use crate::assets_table::ASSETS;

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
    fn page_loads_only_same_origin_assets() {
        let index = std::str::from_utf8(find(ASSETS, INDEX_PATH).unwrap().bytes).unwrap();
        assert!(!index.contains("://"), "index.html names a remote URL");
        for a in ASSETS.iter().filter(|a| a.path.ends_with(".css")) {
            let css = std::str::from_utf8(a.bytes).unwrap();
            assert!(
                !css.contains("@import") && !css.contains("url(http"),
                "{}",
                a.path
            );
        }
        // Every referenced file is in the table (nothing 404s on load).
        for part in index.split(['"', '\'']) {
            if let Some(rest) = part.strip_prefix("/assets/") {
                assert!(find(ASSETS, &format!("assets/{rest}")).is_some(), "{part}");
            }
        }
    }

    #[test]
    fn lookup_is_exact_so_traversal_finds_nothing() {
        assert!(find(ASSETS, "../Cargo.toml").is_none());
        assert!(find(ASSETS, "assets/../index.html").is_none());
        assert!(find(ASSETS, "/index.html").is_none());
    }
}
