# Reproducible build (macOS arm64)

`scripts/repro-build.sh [--print-flags] [target-dir]` builds `libra-governor` so the
binary does not depend on where it was built. HORO-2824.

## What was measured

Same source (`1c81204b`), rustc 1.99.1, Apple `ld` ld-1267, macOS arm64, a fresh
target directory for every build.

| Varied | Result |
|---|---|
| Wall clock (150 s apart), object-file mtimes, source-tree mtimes, `-Wl,-reproducible` | No change: 14 builds identical |
| Source path (main checkout, worktree, fresh clone) | No change |
| Cargo target directory path **length** | Changes the Mach-O `LC_UUID` and the ad-hoc signature hash. Equal-length paths match; other lengths give other hashes |
| `-Wl,-no_uuid` | Not usable: dyld refuses build scripts without `LC_UUID` |
| `-Wl,-oso_prefix,<target dir>` | Removes the dependence: one hash across target-path lengths |

Only 48 of about 27.4 million bytes differed without the prefix: the 16-byte UUID and
32 bytes of the signature hash that covers it. Code and data were identical.

## Verified with the recipe

Builds with the same flags as the recipe, in four separate batches: target paths of very
different length, a fresh clone at another source path, a minimal `env -i` environment, a
short path in the main checkout and repeats. In the last batch the committed
`repro-build.sh` itself was run at two target paths. All 11 builds give one sha256,
`af3bc3b979446d68ff913012ed7df7b0cd3b8ff4630faaa96f64041088f1f255`, UUID
`61F13038-546B-379F-974E-4182E0110837`. Every build passes `codesign --verify --strict`
and runs `--version`.

## What this does not show

- Only macOS arm64 with the toolchain above. Other hosts, Linux and other rustc or `ld`
  versions are untested.
- The hash belongs to that source revision. A new revision, including the version bump to
  0.0.6, needs the check again.
- The recipe replaces `RUSTFLAGS`. A release build using different flags is a different
  binary.
- The hosted release workflow does not use this recipe yet. Changing it is a CI-definition
  change and needs its own review.
