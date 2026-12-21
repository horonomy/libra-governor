# Reproducible build (macOS arm64)

`scripts/repro-build.sh [--print-flags] [target-dir]` builds `libra-governor` so the
binary does not depend on where it was built. HORO-2824.

## What was measured

Source revision `1c81204b` (the recipe commit only adds the script and this page, so its tree builds the same code), rustc 1.99.1, Apple `ld` ld-1267, macOS arm64, a fresh
target directory for every build.

| Varied | Result |
|---|---|
| Wall clock (two builds 2 to 4 minutes apart), object-file mtimes, source-tree mtimes, `-Wl,-reproducible` | No change: 14 builds identical |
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

- A second, independent session reproduced the hash on the same machine: a fresh worktree
  of `main` at `f324d839`, its own target directory at a different path, same user, same
  macOS arm64 host, rustc 1.99.1 and Apple `ld-1267`. It reported the same sha256 and UUID
  as above (reported by that session; this document's author did not observe the run). This
  is an independent same-machine match, not cross-machine reproducibility. Reproduction on
  another machine, another OS or another toolchain is **not** claimed and not shown.
- One `env -i` arm in the first confirmation batch failed to start because of a defect in
  the test harness (not the build). It was re-run and is not counted in the 11 builds.
- The 48-byte difference, the `-no_uuid` failure and the `-reproducible` arms were observed
  in the build logs and comparisons of the same session; the logs are kept in the HORO-2824
  evidence directory, not in this repository.
- Paths containing whitespace are refused, because cargo splits `RUSTFLAGS` on whitespace.

- Only macOS arm64 with the toolchain above. Other hosts, Linux and other rustc or `ld`
  versions are untested.
- The hash belongs to that source revision. A new revision, including the version bump to
  0.0.6, needs the check again.
- The recipe replaces `RUSTFLAGS`. A release build using different flags is a different
  binary.
- Hosted release builds are not covered by the measurements above. Whether and when the
  release workflow uses this recipe is a separate CI-definition change with its own review.
  Hosted `macos-latest` runners use a floating stable rustc and their own `ld`, so a hosted
  binary is not claimed to equal the local one until two hosted builds are compared.
