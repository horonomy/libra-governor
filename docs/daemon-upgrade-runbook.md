# Local daemon upgrade and restart runbook

Scope: swap the running `libra-governor daemon run` on one machine onto a new
build, with a verified backup and a lossless rollback. Exercised for the
HORO-3169 fix (bounded estimation history, migrations 29 and 30) on
2026-12-31. Local only: no release, tag or publish is involved.

## Facts to establish first (do not assume a pid)

```bash
ST=~/.local/state/libra-governor
cat $ST/daemon.pid                      # pid, exe_path, exe_sha256 of the RUNNING daemon
ps -p <pid> -o pid,ppid,etime,%cpu,command
sqlite3 -readonly $ST/ledger.sqlite3 "select max(version) from schema_migrations; select count(*) from receipts;"
```

- The daemon is not supervised by launchd here (ppid 1, no LaunchAgent). It is
  started on demand by the first hook that finds no daemon, **from the hook's
  own binary**. Claude Code hooks call whatever path `install` wrote into the
  agent settings, so a hook can start a daemon from that path at any time.
- `daemon stop` is the only supported stop. It sends SIGTERM to exactly the
  recorded pid after three identity checks (pid alive, executable matches the
  record, socket answers the doctor request). Never `pkill`, never `kill -9`.

## 1. Build and install the new binary at a stable path

```bash
cargo build --release --bin libra-governor        # run through the admission queue
REL=~/.local/share/libra-governor/releases/<sha8>
mkdir -p $REL && cp <target>/release/libra-governor $REL/ && shasum -a 256 $REL/libra-governor
```

Do not run the daemon from a shared cargo target directory: another worktree's
build overwrites it. Keep the previous known-good binary in a sibling
`releases/<sha8>-previous/` as the rollback binary.

## 2. Rehearse on an isolated copy

```bash
UP=~/.local/share/libra-governor-upgrade/<date>; mkdir -p $UP/rs
sqlite3 -readonly $ST/ledger.sqlite3 ".timeout 60000" "VACUUM INTO '$UP/rehearsal.sqlite3'"
cp $UP/rehearsal.sqlite3 $UP/rs/ledger.sqlite3
# run this block in a subshell or a separate terminal: it changes $HOME
export LIBRA_GOVERNOR_STATE_DIR=$UP/rs HOME=$(mktemp -d)   # isolate state and hook install paths
```

Then, with the new binary (the load driver is `scripts/perf/hook_load.py`; it
refuses the live state directory):

1. Start the daemon on the copy, run a few hooks: expect schema at the new
   version, `PRAGMA integrity_check` = `ok`, receipt count unchanged.
2. Run the old binary against the migrated copy: the old daemon opened and
   served a v30 ledger (the migration runner only applies versions above the
   current one; old binaries do not refuse a newer schema). An old `doctor`
   reports the `schema_version` finding as an error ("ledger schema is ahead
   of this daemon build") and exits non-zero: expected and harmless after a
   binary-only rollback.
3. Restore: replace the copy with the pre-migration snapshot and re-check the
   schema version and receipt count.

## 3. Live swap

`VACUUM INTO` is a single read transaction, so the snapshot is consistent even
while a writer exists. The hook-driven auto-start can win the race between your
stop and your start (it did on 2026-12-31), so loop: stop, snapshot, confirm no
daemon is alive, then start.

```bash
$OLD_BINARY daemon stop                                   # exact recorded pid only
# wait for the pid to exit; if it does not, stop and investigate, do not force
sqlite3 -readonly $ST/ledger.sqlite3 ".timeout 60000" "VACUUM INTO '$UP/live-prebackup.sqlite3'"
sqlite3 -readonly $UP/live-prebackup.sqlite3 "PRAGMA integrity_check; select count(*) from receipts;"
# if a hook started another daemon in the meantime: daemon stop it and repeat the snapshot
nohup $REL/libra-governor daemon run >> $UP/new-daemon.out 2>&1 < /dev/null &
```

Start the new daemon immediately after a clean snapshot: hooks fail open while
no daemon answers, and any receipt written after the snapshot is not in the
backup.

## 4. Verify

- `daemon.pid` shows the new `exe_path` and `exe_sha256`.
- `$REL/libra-governor doctor`: `daemon_reachable` ok, `schema_version` matches.
- `PRAGMA integrity_check` = `ok`; every table's row count is at least its
  count in the snapshot (none lost); receipts keep growing from live hooks.
- Daemon CPU stays near idle (`ps -o %cpu,cputime -p <pid>` over a minute).
- `daemon.log` since the start: only the expected lines. `Broken pipe` is
  expected for fire-and-forget tool-call notifications.

## 5. Rollback (lossless up to the snapshot)

```bash
$REL/libra-governor daemon stop        # or the binary that is running
# wait for exit
mv $ST/ledger.sqlite3 $UP/ledger.failed.sqlite3
rm -f $ST/ledger.sqlite3-wal $ST/ledger.sqlite3-shm
cp $UP/live-prebackup.sqlite3 $ST/ledger.sqlite3
nohup $PREVIOUS/libra-governor daemon run >> $UP/old-daemon.out 2>&1 < /dev/null &
```

Receipts written after the snapshot stay in `ledger.failed.sqlite3`. For a
rollback that only needs the previous binary, restoring the ledger is not
required: the previous binary runs against the newer schema (its `doctor`
flags the schema as ahead, see step 2 of the rehearsal).

## Known limits

- The first open of a ledger pays for index creation once (about 0.4 s of write
  lock at 30k receipts).
- The agent hook commands point at the path chosen by `install`. If that path
  is a shared debug build, a daemon that dies is restarted from that build by
  the next hook. Pointing the hooks at the stable `releases/<sha8>` binary is a
  separate change to the agent settings (`libra-governor install`).
- Live hook p50 and p99 are not measured by this procedure; use the
  `scripts/perf/hook_load.py` rehearsal numbers.
