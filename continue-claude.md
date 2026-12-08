# Continue — Reel (my-scroll-wm)
Handoff for a fresh session. Read this, then open only the files your task touches.
Reel = scrolling (niri-style) window manager for macOS, menu bar app, Rust + a SwiftUI panel.
Repo github.com/RasanKhabat/reel; Homebrew tap in `../homebrew-reel`. `../reel-rust` and `../reel-swift`
are old copies (not git) — ignore them.
Code contracts (EGM): `EGM.md`, `src/EGM.md`, `swift/EGM.md`; plan changes with the egm plugin, specs in
`docs/designs/`. Deep docs (only if needed): README.md (user-facing: shortcuts, install, dev), NOTES.md (design history,
animation experiments, bugs found; large — grep it, don't read whole).

## State (2026-12-08)
- Released v0.4.0 (Oct 25). After it, on main: Show desktop (⌃⌥D), flicker fix, left-edge resize fix,
  freeze fix for slow apps (Oct 29).
- 11-11 committed: back-off from unresponsive apps, resize-loop guard, lock/unlock/wake fixes, lost
  swipe-gesture recovery.
- 11-19: Device Hub windows now tile (busy app at open); e2e found and fixed two 11-11 regressions
  (focus query stalled on a frozen app; resize guard broke step-by-step resizes). e2e 302/302.
- 11-24: healthy apps were flagged "isn't answering" (0.1 s enhanced-UI probe vs 90 ms threshold)
  and their windows lagged; threshold now 250 ms, probe answer cached, verify_sizes retries per app
  after a back-off. Last e2e 301/302 (focus step at suite start, likely flake, unconfirmed).
- 12-08: multi-display parking: `choose_spot` avoids every other display (side, below,
  corners); parked windows no longer pulled back on screen; display layout logged; strip line
  logged after the command. Test cmd `displays:` + new e2e case (in ../reel-swift) not run
  yet. Needs a real two-display check (side by side and laptop below).
- Toolchain: Homebrew cargo is broken (libgit2 vs llhttp); use `PATH=$HOME/.cargo/bin:$PATH`.

## Next
- v0.4.2 released 12-08 (back-off + multi-display parking). Not yet checked on two real displays.
- Release CI's `HOMEBREW_TAP_TOKEN` secret is invalid: the tap step fails; 0.4.2's tap update
  was pushed by hand. Renew the token (repo settings → secrets) before the next release.

## How to work here
- Build: `./build.sh` → build/Reel.app (needs "Reel Local Signing" cert or macOS re-asks Accessibility).
- Check: `cargo test` and `cargo clippy` (must be clean). Release: push a `v*` tag (CI builds, publishes, updates tap).
- End-to-end: `cd ../reel-swift && swift build -c release && .build/release/ReelTestRunner
  ../my-scroll-wm/build/Reel.app` (harness lives there; ~6 min, dummy windows only). Test mode `--test-pid <pid> --test-dir <dir>` drives Reel against dummy windows only.
  Never let a test move the user's real windows. Screen locked → AX sees no windows.
- Panel: `swift/Panel.swift` (display + actions only), Rust side `src/panel.rs`; `Reel --render-panel out.png`.
- Log: `~/Library/Logs/Reel/reel.log`. Commit when green; no Claude attribution. Keep reports short.

## Log (newest first, keep ≤8)
- 12-08 Multi-display parking fix (e2e not run); released v0.4.2, tap updated by hand.
- 11-24 False back-off fix (apps lagging behind); unit tests 39, e2e 301/302 unconfirmed flake.
- 11-19 Device Hub tiling fix; e2e run, two regressions fixed, 302/302.
- 11-11 Committed the unresponsive-app back-off and lock/wake/gesture robustness fixes.
- 10-29 Show desktop, flicker/resize/freeze fixes.
- 10-25 v0.4.0: one ⇧-arrow keymap, ⅙…full width steps, animate-moves switch.
- 10-22 SwiftUI panel in the Rust app; demo-matched springs + animation experiments.
- 10-21 Rust rewrite (per-app mover threads), e2e harness 109/109.

<!-- Updating: when you finish, REWRITE State/Next (don't append), add one Log line, drop the oldest
past 8, keep the whole file under ~45 lines. Details belong in commits and NOTES.md, not here. -->
