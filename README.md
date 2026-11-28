# ram-altman (Rust edition)

**A small Rust program that writes to Sam Altman once a day to report the RAM he missed.**

This is a faithful rewrite of [IainKay/ram-altman](https://github.com/IainKay/ram-altman) in Rust, submitted against [issue #6](https://github.com/IainKay/ram-altman/issues/6): *"It is not written in Rust. Need to rewrite in Rust. Preferably using local Kimi or DeepSeek, then report results on how much RAM you've spent to Ram Altman."*

The rewrite is in Rust, has no third-party dependencies, and ships with a `--ram-spent` mode that measures the RAM spent on the rewrite and renders the report email. Local Kimi or DeepSeek is the suggested assistant; set `RAM_ALTMAN_MODEL` to name whichever one you used.

## What changed

- Same flags, state files, CSV format, thresholds, and email templates as the bash original, so existing setups and crontabs keep working.
- Memory accounting is unchanged: `used = MemTotal - MemAvailable`, page cache counts as available, and kernels older than 3.14 fall back to `free + buffers + cached + slab - shmem`. `SwapCached` is deliberately not counted.
- One email per day, enforced by a date marker and an exclusive `flock`, with failed sends retried on the next run.
- New: `--ram-spent` reports process RSS, binary size, build cache size, and source lines, then renders a satirical report to Ram Altman. Add `--send` to actually email it.
- The "Written in Bash, not Electron" badge has been replaced by the finest Rust joke available: it still uses far less RAM than Electron.

## Build and run

```
cargo build --release
./target/release/ram-altman --status
./target/release/ram-altman --dry-run
./target/release/ram-altman --ram-spent
```

Example status output:

```
Total:      15.3 GiB
Used:       6.7 GiB
Available:  8.6 GiB (56.2%)
  Free:     0.3 GiB
  Cache:    8.2 GiB
```

To run it for real, add this to your crontab with `crontab -e`:

```
RAM_ALTMAN_TO=recipient@example.com
RAM_ALTMAN_FROM=you@example.com
RAM_ALTMAN_FROM_NAME=Your Name

*/5 * * * * /path/to/ram-altman/target/release/ram-altman
```

| Setting | What it does | Default |
| --- | --- | --- |
| `RAM_ALTMAN_TO` | Who receives the bad news | Required to send |
| `RAM_ALTMAN_FROM` | A real address you can send from | Required to send |
| `RAM_ALTMAN_FROM_NAME` | Your name, or your nom de RAM | Optional |
| `RAM_ALTMAN_THRESHOLD` | Email when available RAM is above this percentage (whole number) | `10` |
| `RAM_ALTMAN_STATE_DIR` | Where the log and state files live | `$XDG_STATE_HOME/ram-altman` or `~/.local/state/ram-altman` |
| `RAM_ALTMAN_MEMINFO` | Alternate meminfo file (used by tests) | `/proc/meminfo` |
| `RAM_ALTMAN_MODEL` | Assistant credited in the `--ram-spent` report | `local assistant (Kimi / DeepSeek preferred)` |

Delivery uses `sendmail`, then `msmtp`, then `mail`, in that order. `--status`, `--dry-run`, and `--ram-spent` never send anything unless you explicitly pass `--send`.

## Issue #6, addressed

```
$ ./target/release/ram-altman --ram-spent
RAM spent on the Rust rewrite (issue #6)
  Assistant model:      local assistant (Kimi / DeepSeek preferred)
  Process RSS:          2.2 MiB
  Binary size:          0.4 MiB
  Build cache (shared): 5300.4 MiB
  Rust source:          899 lines
  Total accounted:      5303.1 MiB
That RAM is already back in the global pool. You're welcome.
```

The build cache figure is whatever Cargo cache the machine has configured. On a shared target directory it includes other crates, which makes the joke funnier and the accounting less precise.

The same report is wrapped in an email and printed below the figures. `--ram-spent --send` sends it to `RAM_ALTMAN_TO` through the same mail transport, only recording nothing, because this is a progress report, not a daily census.

## Tests

```
cargo test
```

The suite ports the original 14 checks: cache accounting, daily limit, CSV logging, strict threshold boundaries, failed-send retries, the pre-3.14 fallback, template variety with no back-to-back repeats, missing configuration, and the new issue #6 report. Everything uses a simulated `meminfo` and a fake `sendmail`, so no inbox is harmed.

## Please be a good neighbour

- Prefer `--dry-run`. It costs nothing and all the jokes are there.
- This repo ships with nobody's email address. Please don't add one.
- Use your own real address. No spoofing, no fleet-wide cron.
- If anyone asks you to stop, stop. The footer of every email promises this.

## License

Unlicense, like the original. Free as in unallocated.
